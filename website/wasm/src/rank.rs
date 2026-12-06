//! The TUI's ranking modes (`src/ui/ranking.rs`, F12 / Alt+R) over a caller's list of hits.
//!
//! The order is `rank_hits`'s. Next to each hit the reply shows the terms the order came from:
//! `recency_factor` and `blend_weights` are cass's functions, and the min-max relevance is restated
//! from `rank_hits` (ranking.rs:66-80) because cass computes it inline.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::search::query::{MatchType, SearchHit};
use crate::ui::app::RankingMode;
use crate::ui::ranking::{RECENCY_HALF_LIFE_DAYS, blend_weights, rank_hits, recency_factor};

#[derive(Deserialize)]
struct Input {
    #[serde(default)]
    mode: Option<String>,
    /// Unix seconds; defaults to the clock.
    #[serde(default)]
    now: Option<i64>,
    hits: Vec<HitIn>,
}

#[derive(Deserialize)]
struct HitIn {
    #[serde(default)]
    id: Option<Value>,
    score: f32,
    #[serde(default)]
    created_at: Option<i64>,
    #[serde(default)]
    match_type: Option<String>,
}

const MODES: [(&str, RankingMode); 6] = [
    ("recent_heavy", RankingMode::RecentHeavy),
    ("balanced", RankingMode::Balanced),
    ("relevance_heavy", RankingMode::RelevanceHeavy),
    ("match_quality_heavy", RankingMode::MatchQualityHeavy),
    ("date_newest", RankingMode::DateNewest),
    ("date_oldest", RankingMode::DateOldest),
];

fn mode_named(name: &str) -> Result<(&'static str, RankingMode), String> {
    let key = name.trim().to_ascii_lowercase().replace(['-', ' '], "_");
    MODES
        .into_iter()
        .find(|(n, _)| *n == key)
        .ok_or_else(|| format!("unknown ranking mode {name:?}; expected one of {}", MODES.map(|(n, _)| n).join(", ")))
}

pub fn rank(input: &str) -> Result<Value, String> {
    let request: Input = serde_json::from_str(input).map_err(|e| e.to_string())?;
    let (mode_name, mode) = match request.mode.as_deref() {
        Some(name) => mode_named(name)?,
        None => ("balanced", RankingMode::default()),
    };
    let now = request.now.unwrap_or_else(|| {
        SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
    });

    let mut hits = Vec::with_capacity(request.hits.len());
    for (position, hit) in request.hits.iter().enumerate() {
        let match_type = match hit.match_type.as_deref() {
            None => MatchType::Exact,
            Some(name) => MatchType::from_name(name).ok_or_else(|| format!("unknown match_type {name:?}"))?,
        };
        hits.push(SearchHit { score: hit.score, created_at: hit.created_at, match_type, position });
    }

    // rank_hits's relevance term: min-max over the finite scores, 1.0 when they all tie.
    let (min, max) = hits
        .iter()
        .map(|h| f64::from(h.score))
        .filter(|s| s.is_finite())
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), s| (lo.min(s), hi.max(s)));
    let relevance = |score: f32| {
        let score = f64::from(score);
        if !score.is_finite() {
            0.0
        } else if max > min {
            (score - min) / (max - min)
        } else {
            1.0
        }
    };

    let weights = blend_weights(mode);
    rank_hits(&mut hits, mode, now);

    let ranked: Vec<Value> = hits
        .iter()
        .map(|hit| {
            let relevance = relevance(hit.score);
            let recency = recency_factor(hit.created_at, now);
            json!({
                "position": hit.position,
                "id": request.hits[hit.position].id,
                "score": hit.score,
                "created_at": hit.created_at,
                "match_type": hit.match_type.name(),
                "quality": hit.match_type.quality_factor(),
                "relevance": relevance,
                "recency": recency,
                "blend": weights.map(|(rw, cw)| rw * relevance + cw * recency),
            })
        })
        .collect();

    Ok(json!({
        "mode": mode_name,
        "now": now,
        "half_life_days": RECENCY_HALF_LIFE_DAYS,
        "weights": weights.map(|(relevance, recency)| json!({ "relevance": relevance, "recency": recency })),
        "order": hits.iter().map(|h| h.position).collect::<Vec<_>>(),
        "hits": ranked,
    }))
}
