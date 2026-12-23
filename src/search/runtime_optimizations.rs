//! Environment switches for the exact vector search.
//!
//! `CASS_PARALLEL_SEARCH` decides whether a scan may use several threads. It is
//! read once per process, so a change takes effect at the next start. Without it
//! the search engine's own `FRANKENSEARCH_PARALLEL_SEARCH` applies.
//!
//! Recognized values, in any case: `1`, `true`, `on`, `yes` and `0`, `false`,
//! `off`, `no`. An empty value counts as unset. Anything else is ignored and
//! named in the warnings of `cass health`.
//!
//! `CASS_SIMD_DOT` and `CASS_F16_PRECONVERT` belonged to an earlier vector index.
//! The engine has no such choice: it always scores with its SIMD kernel and reads
//! half-precision vectors as they are stored. `cass health --json` therefore
//! reports `simd_dot` and `preconvert_f16` as constants, and warns whoever asks
//! for something else.

use std::sync::OnceLock;

use frankensearch::index::SearchParams;
use serde::Serialize;

const PARALLEL_SEARCH_VAR: &str = "CASS_PARALLEL_SEARCH";
const SIMD_DOT_VAR: &str = "CASS_SIMD_DOT";
const F16_PRECONVERT_VAR: &str = "CASS_F16_PRECONVERT";

/// What the engine does, whatever the environment asks for.
const SIMD_DOT: bool = true;
const PRECONVERT_F16: bool = false;

/// Source of `parallel_search` as shown by `cass health --json` under
/// `runtime_optimizations.config_source`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ConfigSource {
    /// An environment variable decided it.
    Env,
    /// Nothing was set.
    Default,
}

impl ConfigSource {
    pub fn as_str(self) -> &'static str {
        match self {
            ConfigSource::Env => "env",
            ConfigSource::Default => "default",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Resolved {
    parallel_search: bool,
    config_source: ConfigSource,
    warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Requested {
    Nothing,
    Unknown,
    Is(bool),
}

fn requested(raw: Option<String>) -> Requested {
    let raw = raw.unwrap_or_default();
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => Requested::Nothing,
        "1" | "true" | "on" | "yes" => Requested::Is(true),
        "0" | "false" | "off" | "no" => Requested::Is(false),
        _ => Requested::Unknown,
    }
}

fn resolve(read: impl Fn(&str) -> Option<String>, engine_parallel: bool) -> Resolved {
    let mut warnings = Vec::new();
    let choice = match requested(read(PARALLEL_SEARCH_VAR)) {
        Requested::Is(choice) => Some(choice),
        Requested::Nothing => None,
        Requested::Unknown => {
            warnings.push(format!(
                "{PARALLEL_SEARCH_VAR} has an unknown value and is ignored; use 1 or 0"
            ));
            None
        }
    };
    if requested(read(SIMD_DOT_VAR)) == Requested::Is(!SIMD_DOT) {
        warnings.push(format!(
            "{SIMD_DOT_VAR} has no effect: vector search always uses its SIMD kernel"
        ));
    }
    if requested(read(F16_PRECONVERT_VAR)) == Requested::Is(!PRECONVERT_F16) {
        warnings.push(format!(
            "{F16_PRECONVERT_VAR} has no effect: half-precision vectors are searched as they are stored"
        ));
    }
    Resolved {
        parallel_search: choice.unwrap_or(engine_parallel),
        // The engine searches in parallel unless its own variable says no.
        config_source: if choice.is_some() || !engine_parallel {
            ConfigSource::Env
        } else {
            ConfigSource::Default
        },
        warnings,
    }
}

fn resolved() -> &'static Resolved {
    static RESOLVED: OnceLock<Resolved> = OnceLock::new();
    RESOLVED.get_or_init(|| {
        let resolved = resolve(
            |name| dotenvy::var(name).ok(),
            SearchParams::default().parallel_enabled,
        );
        for warning in &resolved.warnings {
            tracing::warn!(target: "cass::runtime_optimizations", "{warning}");
        }
        resolved
    })
}

/// Whether an exact vector scan may use several threads.
#[must_use]
pub fn parallel_search_enabled() -> bool {
    resolved().parallel_search
}

/// Parameters for every exact vector scan.
#[must_use]
pub fn vector_search_params() -> SearchParams {
    SearchParams {
        parallel_enabled: parallel_search_enabled(),
        ..SearchParams::default()
    }
}

/// Switches in the environment that do not do what they ask for.
#[must_use]
pub fn switch_warnings() -> &'static [String] {
    &resolved().warnings
}

/// What the vector search does in this process, as shown by
/// `cass health --json` under `runtime_optimizations`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RuntimeOptimizationsSnapshot {
    pub simd_dot: bool,
    pub parallel_search: bool,
    pub preconvert_f16: bool,
    pub config_source: ConfigSource,
}

impl RuntimeOptimizationsSnapshot {
    #[must_use]
    pub fn current() -> Self {
        let resolved = resolved();
        RuntimeOptimizationsSnapshot {
            simd_dot: SIMD_DOT,
            parallel_search: resolved.parallel_search,
            preconvert_f16: PRECONVERT_F16,
            config_source: resolved.config_source,
        }
    }

    /// JSON shape used by the health surface.
    #[must_use]
    pub fn to_json_value(&self) -> serde_json::Value {
        serde_json::json!({
            "simd_dot": self.simd_dot,
            "parallel_search": self.parallel_search,
            "preconvert_f16": self.preconvert_f16,
            "config_source": self.config_source.as_str(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Resolve against a made-up environment. The process environment and the
    /// cached value shared by other test threads stay untouched.
    fn with(vars: &[(&str, &str)], engine_parallel: bool) -> Resolved {
        resolve(
            |name| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            },
            engine_parallel,
        )
    }

    #[test]
    fn cass_parallel_search_wins_over_the_engine_setting() {
        for engine in [false, true] {
            for raw in ["1", "true", "ON", "yes", " TrUe\t"] {
                let resolved = with(&[(PARALLEL_SEARCH_VAR, raw)], engine);
                assert!(resolved.parallel_search, "raw={raw:?}");
                assert_eq!(resolved.config_source, ConfigSource::Env);
                assert!(resolved.warnings.is_empty());
            }
            for raw in ["0", "false", "OFF", "no", "\nFaLsE "] {
                let resolved = with(&[(PARALLEL_SEARCH_VAR, raw)], engine);
                assert!(!resolved.parallel_search, "raw={raw:?}");
                assert_eq!(resolved.config_source, ConfigSource::Env);
                assert!(resolved.warnings.is_empty());
            }
        }
    }

    #[test]
    fn without_a_usable_value_the_engine_setting_applies() {
        for vars in [
            vec![],
            vec![(PARALLEL_SEARCH_VAR, "")],
            vec![(PARALLEL_SEARCH_VAR, " \t")],
        ] {
            let on = with(&vars, true);
            assert!(on.parallel_search);
            assert_eq!(on.config_source, ConfigSource::Default);
            // Only the engine's own variable can have turned it off.
            let off = with(&vars, false);
            assert!(!off.parallel_search);
            assert_eq!(off.config_source, ConfigSource::Env);
            assert!(on.warnings.is_empty() && off.warnings.is_empty());
        }
        for raw in ["banana", "2", "true false", "真"] {
            for engine in [false, true] {
                let resolved = with(&[(PARALLEL_SEARCH_VAR, raw)], engine);
                assert_eq!(resolved.parallel_search, engine, "raw={raw:?}");
                assert_eq!(resolved.warnings.len(), 1);
                assert!(resolved.warnings[0].starts_with(PARALLEL_SEARCH_VAR));
                assert!(
                    !resolved.warnings[0].contains(raw),
                    "a warning must not repeat what the environment holds"
                );
            }
        }
    }

    #[test]
    fn a_switch_without_effect_is_named_only_when_it_asks_for_a_change() {
        let changed = with(&[(SIMD_DOT_VAR, "0"), (F16_PRECONVERT_VAR, "yes")], true);
        assert_eq!(changed.warnings.len(), 2);
        assert!(changed.warnings[0].starts_with("CASS_SIMD_DOT has no effect"));
        assert!(changed.warnings[1].starts_with("CASS_F16_PRECONVERT has no effect"));
        assert!(changed.parallel_search);
        assert_eq!(changed.config_source, ConfigSource::Default);

        let as_it_is = with(&[(SIMD_DOT_VAR, "1"), (F16_PRECONVERT_VAR, "off")], true);
        assert!(as_it_is.warnings.is_empty());
    }

    #[test]
    fn search_parameters_carry_the_switch_and_keep_the_engine_limits() {
        let params = vector_search_params();
        let engine = SearchParams::default();
        assert_eq!(params.parallel_enabled, parallel_search_enabled());
        assert_eq!(params.parallel_threshold, engine.parallel_threshold);
        assert_eq!(params.parallel_chunk_size, engine.parallel_chunk_size);
    }

    #[test]
    fn snapshot_to_json_has_documented_shape() {
        let value = RuntimeOptimizationsSnapshot {
            parallel_search: false,
            config_source: ConfigSource::Env,
            ..RuntimeOptimizationsSnapshot::current()
        }
        .to_json_value();
        assert_eq!(
            value,
            serde_json::json!({
                "simd_dot": true,
                "parallel_search": false,
                "preconvert_f16": false,
                "config_source": "env",
            })
        );
    }
}
