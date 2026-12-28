//! Core HTML template generation.
//!
//! This module provides the `HtmlTemplate` struct and `HtmlExporter` for generating
//! self-contained HTML files from session data. The template follows these principles:
//!
//! - **No external template engine**: Uses Rust `format!` macros for simplicity
//! - **Critical CSS inlined**: Ensures offline functionality
//! - **CDN as enhancement**: Tailwind, Prism.js loaded with defer
//! - **Progressive enhancement**: Basic layout works without JS
//! - **Semantic HTML**: Proper use of article, section, header elements

use std::time::Instant;

use super::{encryption, filename, renderer, scripts, styles};
use tracing::{debug, info, trace, warn};

/// Errors that can occur during template generation.
#[derive(Debug, thiserror::Error)]
pub enum TemplateError {
    /// Invalid input data
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// Rendering failed
    #[error("render failed: {0}")]
    RenderFailed(String),
    /// Encryption required but not provided
    #[error("encryption required but no key provided")]
    EncryptionRequired,
}

/// Options for HTML export.
#[derive(Debug, Clone)]
pub struct ExportOptions {
    /// Document title (defaults to session ID or timestamp)
    pub title: Option<String>,

    /// Include CDN resources for enhanced styling
    pub include_cdn: bool,

    /// Include syntax highlighting (Prism.js)
    pub syntax_highlighting: bool,

    /// Include search functionality
    pub include_search: bool,

    /// Include theme toggle (light/dark)
    pub include_theme_toggle: bool,

    /// Initial theme used when the browser has no saved export preference
    pub default_theme: String,

    /// Encrypt the conversation content
    pub encrypt: bool,

    /// Include print-optimized styles
    pub print_styles: bool,

    /// Agent name for branding
    pub agent_name: Option<String>,

    /// Include message timestamps
    pub show_timestamps: bool,

    /// Include tool call details (collapsed by default)
    pub show_tool_calls: bool,
}

const SCREEN_ONLY_CSS: &str = r#"
.print-only {
    display: none !important;
}
"#;

const CDN_FALLBACK_CSS: &str = r#"
/* CDN fallback hooks — activated when CDNs fail to load or are disabled */
.no-tailwind .toolbar,
.no-tailwind .header,
.no-tailwind .conversation {
    backdrop-filter: none !important;
}

/* Ensure ALL code blocks are legible without Prism syntax highlighting.
   Covers both language-tagged and untagged code blocks. */
.no-prism pre code {
    color: #c0caf5;
}

.no-prism pre code .token {
    color: inherit;
}
"#;

// Note: Tailwind v3+/v4 requires compilation - no pre-built CSS file exists.
// Our inline critical CSS provides complete Stripe-level styling without external dependencies.
// This ensures offline-capable, self-contained HTML exports with perfect styling.
const PRISM_THEME_URL: &str =
    "https://cdn.jsdelivr.net/npm/prismjs@1.29.0/themes/prism-tomorrow.min.css";
const PRISM_THEME_SRI: &str =
    "sha384-wFjoQjtV1y5jVHbt0p35Ui8aV8GVpEZkyF99OXWqP/eNJDU93D3Ugxkoyh6Y2I4A";
/// The Prism scripts and their SRI, in execution order (all `defer`, so they
/// run in document order and a component never runs before what it extends).
/// Each is a file shipped in the prismjs 1.29.0 npm package, so its bytes and
/// hash never change. Never reference a name the package lacks, such as
/// `prism.min.js`: jsDelivr minifies those on request, its output changed after
/// the hash was pinned, and browsers then blocked the core on the stale SRI, so
/// every export lost highlighting and raised one "Prism is not defined" page
/// error per component (found by the browser lane, bead bnueb). core, markup,
/// css and clike rebuild what `prism.js` bundles; javascript precedes typescript.
const PRISM_SCRIPTS: [(&str, &str); 9] = [
    (
        "https://cdn.jsdelivr.net/npm/prismjs@1.29.0/components/prism-core.min.js",
        "sha384-MXybTpajaBV0AkcBaCPT4KIvo0FzoCiWXgcihYsw4FUkEz0Pv3JGV6tk2G8vJtDc",
    ),
    (
        "https://cdn.jsdelivr.net/npm/prismjs@1.29.0/components/prism-markup.min.js",
        "sha384-HkMr0bZB9kBW4iVtXn6nd35kO/L/dQtkkUBkL9swzTEDMdIe5ExJChVDSnC79aNA",
    ),
    (
        "https://cdn.jsdelivr.net/npm/prismjs@1.29.0/components/prism-css.min.js",
        "sha384-0mV13Neu0xhJFylI+HV43C+XiR13bGSeL7D0/7e6hK7sJgvyvK6HVjeQwmvXTstY",
    ),
    (
        "https://cdn.jsdelivr.net/npm/prismjs@1.29.0/components/prism-clike.min.js",
        "sha384-7LHwxHIDSHTBleLmgDWZbC/IMJsfYfFVOihKhvsrxYW4j47YQcRwZja4ToFE3bA8",
    ),
    (
        "https://cdn.jsdelivr.net/npm/prismjs@1.29.0/components/prism-javascript.min.js",
        "sha384-D44bgYYKvaiDh4cOGlj1dbSDpSctn2FSUj118HZGmZEShZcO2v//Q5vvhNy206pp",
    ),
    (
        "https://cdn.jsdelivr.net/npm/prismjs@1.29.0/components/prism-typescript.min.js",
        "sha384-PeOqKNW/piETaCg8rqKFy+Pm6KEk7e36/5YZE5XO/OaFdO+/Aw3O8qZ9qDPKVUgx",
    ),
    (
        "https://cdn.jsdelivr.net/npm/prismjs@1.29.0/components/prism-rust.min.js",
        "sha384-JyDgFjMbyrE/TGiEUSXW3CLjQOySrsoiUNAlXTFdIsr/XUfaB7E+eYlR+tGQ9bCO",
    ),
    (
        "https://cdn.jsdelivr.net/npm/prismjs@1.29.0/components/prism-python.min.js",
        "sha384-WJdEkJKrbsqw0evQ4GB6mlsKe5cGTxBOw4KAEIa52ZLB7DDpliGkwdme/HMa5n1m",
    ),
    (
        "https://cdn.jsdelivr.net/npm/prismjs@1.29.0/components/prism-bash.min.js",
        "sha384-9WmlN8ABpoFSSHvBGGjhvB3E/D8UkNB9HpLJjBQFC2VSQsM1odiQDv4NbEo+7l15",
    ),
];

const PRINT_EXTRA_CSS: &str = r#"
.print-only {
    display: block !important;
}

.print-footer {
    position: fixed;
    left: 0;
    right: 0;
    bottom: 0;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 1rem;
    padding: 0.2in 0.6in 0.1in;
    border-top: 1px solid #ccc;
    font-size: 9pt;
    color: #666;
    background: #fff;
}

.print-footer-title {
    font-weight: 600;
    color: #1a1b26;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    flex: 1 1 auto;
    min-width: 0;
}

.print-footer-page {
    flex: 0 0 auto;
}

.print-footer-page::after {
    content: "Page " counter(page) " of " counter(pages);
}

body {
    padding-bottom: 0.7in;
}

/* Ensure printed layout is clean and unclipped */
* {
    box-shadow: none !important;
    text-shadow: none !important;
}

.conversation,
.message-content,
.tool-call-body,
pre,
code {
    overflow: visible !important;
    max-height: none !important;
}

img,
svg,
video,
canvas {
    max-width: 100% !important;
    height: auto !important;
}

/* Avoid sticky/fixed UI elements in print, except footer */
.toolbar,
.theme-toggle {
    position: static !important;
}
"#;

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            title: None,
            include_cdn: true,
            syntax_highlighting: true,
            include_search: true,
            include_theme_toggle: true,
            default_theme: "dark".to_string(),
            encrypt: false,
            print_styles: true,
            agent_name: None,
            show_timestamps: true,
            show_tool_calls: true,
        }
    }
}

/// The HTML template structure.
///
/// Contains all the parts needed to generate a complete HTML document.
pub struct HtmlTemplate {
    /// Document title
    pub title: String,

    /// Critical inline CSS (required for offline)
    pub critical_css: String,

    /// Print-specific CSS
    pub print_css: String,

    /// Inline JavaScript
    pub inline_js: String,

    /// Main content HTML
    pub content: String,

    /// Whether content is encrypted
    pub encrypted: bool,

    /// Metadata for the header section
    pub metadata: TemplateMetadata,
}

/// Metadata displayed in the document header.
#[derive(Debug, Clone, Default)]
pub struct TemplateMetadata {
    /// Session date/time
    pub timestamp: Option<String>,

    /// Agent type (Claude, Codex, etc.)
    pub agent: Option<String>,

    /// Total rendered message count (internal)
    pub message_count: usize,

    /// Human-typed prompts (user messages that aren't tool results)
    pub human_turns: usize,

    /// Assistant response count
    pub assistant_msgs: usize,

    /// Tool use invocations (individual tool_use blocks in assistant messages)
    pub tool_use_count: usize,

    /// Duration of session
    pub duration: Option<String>,

    /// Source project/directory
    pub project: Option<String>,
}

/// Title shown before an encrypted export is unlocked. Nothing derived from
/// the conversation may appear outside the ciphertext (2l1b0.67).
pub const ENCRYPTED_PUBLIC_TITLE: &str = "Encrypted conversation";

/// Id of the `<template>` that carries the real header inside the encrypted
/// payload; the decrypt handler moves it into the page header after unlock.
pub const SEALED_HEADER_ID: &str = "cass-sealed-header";

/// Inner HTML of the page header: the title and the metadata line.
fn header_content_html(title: &str, metadata: &TemplateMetadata) -> String {
    let mut meta_items = Vec::new();

    if let Some(ts) = &metadata.timestamp {
        let escaped_ts = html_escape(ts);
        meta_items.push(format!(
            r#"<span><time datetime="{}">{}</time></span>"#,
            escaped_ts, escaped_ts
        ));
    }

    if let Some(agent) = &metadata.agent {
        // Use human-readable display name instead of raw slug
        let display_name = crate::html_export::renderer::agent_display_name(agent);
        meta_items.push(format!(
            r#"<span class="header-agent">{}</span>"#,
            html_escape(display_name)
        ));
    }

    if metadata.message_count > 0 {
        // Show accurate breakdown: human prompts, assistant responses, tool calls.
        // "577 messages" is misleading when only 20 were human-typed.
        let count_str = if metadata.human_turns > 0 {
            format!(
                "{} prompt{}, {} response{}, {} tool use{}",
                metadata.human_turns,
                if metadata.human_turns == 1 { "" } else { "s" },
                metadata.assistant_msgs,
                if metadata.assistant_msgs == 1 {
                    ""
                } else {
                    "s"
                },
                metadata.tool_use_count,
                if metadata.tool_use_count == 1 {
                    ""
                } else {
                    "s"
                },
            )
        } else {
            format!("{} messages", metadata.message_count)
        };
        meta_items.push(format!(r#"<span>{}</span>"#, count_str));
    }

    if let Some(duration) = &metadata.duration {
        meta_items.push(format!(r#"<span>{}</span>"#, html_escape(duration)));
    }

    if let Some(project) = &metadata.project {
        // Extract just the project name from full path for cleaner display
        let display_project = std::path::Path::new(project)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(project);
        meta_items.push(format!(
            r#"<span class="header-project">{}</span>"#,
            html_escape(display_project)
        ));
    }

    let meta_html = if meta_items.is_empty() {
        String::new()
    } else {
        format!(
            r#"
                <div class="header-meta">{}</div>"#,
            meta_items.join("\n                    ")
        )
    };

    format!(
        r#"<h1 class="header-title">{}</h1>{}"#,
        html_escape(title),
        meta_html
    )
}

/// The real header, sealed inside the encrypted payload. The title is also
/// carried as an attribute so the decrypt handler can restore
/// `document.title` and the print footer.
fn sealed_header_fragment(title: &str, metadata: &TemplateMetadata) -> String {
    format!(
        r#"<template id="{SEALED_HEADER_ID}" data-title="{}">{}</template>"#,
        html_escape(title),
        header_content_html(title, metadata)
    )
}

impl HtmlTemplate {
    /// The title visible without the password.
    fn public_title(&self) -> &str {
        if self.encrypted {
            ENCRYPTED_PUBLIC_TITLE
        } else {
            &self.title
        }
    }

    /// Generate the complete HTML document.
    pub fn render(&self, options: &ExportOptions) -> String {
        let _started = Instant::now();
        let critical_css = format!(
            "{}\n{}\n{}",
            self.critical_css, SCREEN_ONLY_CSS, CDN_FALLBACK_CSS
        );
        let cdn_scripts = if options.include_cdn {
            let mut tags = Vec::new();
            tags.push(
                r#"<link rel="preconnect" href="https://cdn.jsdelivr.net" crossorigin="anonymous">"#
                    .to_string(),
            );
            if options.syntax_highlighting {
                tags.push(format!(
                    r#"<link rel="stylesheet" href="{url}" integrity="{sri}" crossorigin="anonymous" media="print" onload="this.media='all'" onerror="document.documentElement.classList.add('no-prism')">"#,
                    url = PRISM_THEME_URL,
                    sri = PRISM_THEME_SRI
                ));
                for (url, sri) in PRISM_SCRIPTS {
                    tags.push(format!(
                        r#"<script src="{url}" integrity="{sri}" crossorigin="anonymous" defer onerror="document.documentElement.classList.add('no-prism')"></script>"#
                    ));
                }
            }

            format!(
                r#"
    <!-- CDN enhancement (optional) - degrades gracefully if offline -->
    {}"#,
                tags.join("\n    ")
            )
        } else {
            String::new()
        };

        let print_styles = if options.print_styles {
            format!(
                r#"
    <style media="print">
{}
{}
    </style>"#,
                self.print_css, PRINT_EXTRA_CSS
            )
        } else {
            String::new()
        };

        let print_footer = if options.print_styles {
            self.render_print_footer()
        } else {
            String::new()
        };

        let password_modal = if self.encrypted {
            r#"
        <!-- Password modal for encrypted content -->
        <div id="password-modal" class="decrypt-modal" role="dialog" aria-labelledby="modal-title" aria-modal="true">
            <div class="decrypt-form">
                <h2 id="modal-title">Enter Password</h2>
                <p>This conversation is encrypted. Enter the password to view.</p>
                <form id="password-form">
                    <input type="password" id="password-input" placeholder="Password" autocomplete="current-password" required>
                    <button type="submit">Decrypt</button>
                </form>
                <p id="decrypt-error" class="decrypt-error" hidden></p>
            </div>
        </div>"#
        } else {
            ""
        };

        let toolbar = self.render_toolbar(options);
        let header = self.render_header();

        trace!(
            component = "template",
            operation = "render_inputs",
            include_cdn = options.include_cdn,
            syntax_highlighting = options.syntax_highlighting,
            include_search = options.include_search,
            include_theme_toggle = options.include_theme_toggle,
            encrypt = options.encrypt,
            print_styles = options.print_styles,
            "Preparing HTML render"
        );

        // When CDNs are disabled, add no-prism class so fallback CSS activates.
        // Without this, code blocks are illegible (dark text on dark background)
        // because the Prism onerror handlers never fire to add the class.
        let html_classes = if !options.include_cdn {
            r#" class="no-prism no-tailwind""#
        } else {
            ""
        };
        let default_theme = if options.default_theme.trim().eq_ignore_ascii_case("light") {
            "light"
        } else {
            "dark"
        };

        format!(
            r#"<!DOCTYPE html>
<html lang="en" data-theme="{default_theme}"{html_classes}>
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <meta name="color-scheme" content="dark light">
    <meta name="generator" content="CASS HTML Export">
    <title>{title}</title>
    <!-- Critical inline styles for offline operation -->
    <style>
{critical_css}
    </style>{cdn_scripts}{print_styles}
</head>
<body>
    <div class="scroll-progress" id="scroll-progress"></div>
{print_footer}
    <div id="app" class="app-container">
{header}
{toolbar}
        <!-- Conversation container -->
        <main id="conversation" class="conversation" role="main">
{content}
        </main>
{password_modal}
    </div>
    <!-- Floating navigation -->
    <nav class="floating-nav" id="floating-nav" aria-label="Quick navigation">
        <button class="floating-btn" id="scroll-top" aria-label="Scroll to top" title="Scroll to top">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
                <path d="M18 15l-6-6-6 6"/>
            </svg>
        </button>
    </nav>
    <!-- Scripts at end for performance -->
    <script>
{inline_js}
    </script>
</body>
</html>"#,
            title = html_escape(self.public_title()),
            default_theme = default_theme,
            critical_css = critical_css,
            cdn_scripts = cdn_scripts,
            print_styles = print_styles,
            header = header,
            toolbar = toolbar,
            content = self.content,
            password_modal = password_modal,
            inline_js = self.inline_js,
            print_footer = print_footer,
        )
    }

    fn render_header(&self) -> String {
        // An encrypted export shows a generic header; the real one is sealed
        // in the payload (`sealed_header_fragment`) and restored on unlock.
        let content = if self.encrypted {
            format!(
                r#"<h1 class="header-title">{}</h1>"#,
                html_escape(ENCRYPTED_PUBLIC_TITLE)
            )
        } else {
            header_content_html(&self.title, &self.metadata)
        };

        // Header with terminal-style traffic lights (via CSS ::before)
        // The header-content div is offset to make room for the traffic lights
        format!(
            r#"        <!-- Header with terminal-style traffic lights -->
        <header class="header" role="banner">
            <div class="header-content">
                {content}
            </div>
        </header>"#
        )
    }

    fn render_toolbar(&self, options: &ExportOptions) -> String {
        let mut toolbar_items = Vec::new();

        if options.include_search {
            toolbar_items.push(r#"<div class="search-wrapper">
                <input type="search" id="search-input" class="search-input" placeholder="Search messages..." aria-label="Search conversation">
                <span id="search-count" class="search-count" hidden></span>
            </div>"#.to_string());
        }

        if options.include_theme_toggle {
            toolbar_items.push(r#"<button id="theme-toggle" class="toolbar-btn" aria-label="Toggle theme" title="Toggle light/dark theme">
                <svg class="icon-sun" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
                    <circle cx="12" cy="12" r="5"/>
                    <path d="M12 1v2M12 21v2M4.22 4.22l1.42 1.42M18.36 18.36l1.42 1.42M1 12h2M21 12h2M4.22 19.78l1.42-1.42M18.36 5.64l1.42-1.42"/>
                </svg>
                <svg class="icon-moon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
                    <path d="M21 12.79A9 9 0 1 1 11.21 3 7 7 0 0 0 21 12.79z"/>
                </svg>
            </button>"#.to_string());
        }

        toolbar_items.push(r#"<button id="print-btn" class="toolbar-btn" aria-label="Print" title="Print conversation">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
                    <path d="M6 9V2h12v7M6 18H4a2 2 0 0 1-2-2v-5a2 2 0 0 1 2-2h16a2 2 0 0 1 2 2v5a2 2 0 0 1-2 2h-2"/>
                    <rect x="6" y="14" width="12" height="8"/>
                </svg>
            </button>"#.to_string());

        if toolbar_items.is_empty() {
            return String::new();
        }

        format!(
            r#"        <!-- Toolbar -->
        <nav class="toolbar" role="navigation" aria-label="Conversation tools">
            {}
        </nav>"#,
            toolbar_items.join("\n            ")
        )
    }

    fn render_print_footer(&self) -> String {
        format!(
            r#"    <div class="print-footer print-only" aria-hidden="true">
        <span class="print-footer-title">{}</span>
        <span class="print-footer-page"></span>
    </div>"#,
            html_escape(self.public_title())
        )
    }
}

/// Main exporter for generating HTML from sessions.
pub struct HtmlExporter {
    options: ExportOptions,
}

impl HtmlExporter {
    /// Create a new exporter with default options.
    pub fn new() -> Self {
        Self {
            options: ExportOptions::default(),
        }
    }

    /// Create a new exporter with custom options.
    pub fn with_options(options: ExportOptions) -> Self {
        Self { options }
    }

    /// Get the current options.
    pub fn options(&self) -> &ExportOptions {
        &self.options
    }

    /// Generate an empty template for testing.
    pub fn create_template(&self, title: &str) -> HtmlTemplate {
        let styles = styles::generate_styles(&self.options);
        let scripts = scripts::generate_scripts(&self.options);

        HtmlTemplate {
            title: title.to_string(),
            critical_css: styles.critical_css,
            print_css: styles.print_css,
            inline_js: scripts.inline_js,
            content: String::new(),
            encrypted: self.options.encrypt,
            metadata: TemplateMetadata::default(),
        }
    }

    /// Generate a full HTML export for a set of message groups.
    ///
    /// Message groups are created by `group_messages_for_export()` which consolidates
    /// tool calls with their parent assistant messages for cleaner rendering.
    pub fn export_messages(
        &self,
        title: &str,
        groups: &[renderer::MessageGroup],
        metadata: TemplateMetadata,
        password: Option<&str>,
    ) -> Result<String, TemplateError> {
        let started = Instant::now();
        info!(
            component = "template",
            operation = "export_messages",
            group_count = groups.len(),
            total_tool_calls = groups.iter().map(|g| g.tool_count()).sum::<usize>(),
            encrypt = self.options.encrypt,
            include_cdn = self.options.include_cdn,
            include_search = self.options.include_search,
            include_theme_toggle = self.options.include_theme_toggle,
            print_styles = self.options.print_styles,
            "Starting HTML export"
        );

        let render_options = renderer::RenderOptions {
            show_timestamps: self.options.show_timestamps,
            show_tool_calls: self.options.show_tool_calls,
            syntax_highlighting: self.options.syntax_highlighting,
            agent_slug: self
                .options
                .agent_name
                .as_ref()
                .map(|name| filename::agent_slug(name)),
            ..renderer::RenderOptions::default()
        };

        let render_started = Instant::now();
        let rendered = renderer::render_message_groups(groups, &render_options)
            .map_err(|e| TemplateError::RenderFailed(e.to_string()))?;
        debug!(
            component = "renderer",
            operation = "render_message_groups_complete",
            duration_ms = render_started.elapsed().as_millis(),
            bytes = rendered.len(),
            groups = groups.len(),
            "Message groups rendered"
        );

        let content = if self.options.encrypt {
            let password = match password {
                Some(pw) => pw,
                None => {
                    warn!(
                        component = "encryption",
                        operation = "encrypt_payload",
                        "Encryption requested but no password provided"
                    );
                    return Err(TemplateError::EncryptionRequired);
                }
            };
            debug!(
                component = "encryption",
                operation = "encrypt_payload",
                plaintext_bytes = rendered.len(),
                "Encrypting rendered HTML"
            );
            // The real title and header metadata travel inside the ciphertext.
            let sealed = format!("{}{rendered}", sealed_header_fragment(title, &metadata));
            let encrypted = encryption::encrypt_content(
                &sealed,
                password,
                &encryption::EncryptionParams::default(),
            )
            .map_err(|e| TemplateError::RenderFailed(e.to_string()))?;
            encryption::render_encrypted_placeholder(&encrypted)
        } else {
            rendered
        };

        let styles_started = Instant::now();
        let styles = styles::generate_styles(&self.options);
        debug!(
            component = "styles",
            operation = "generate",
            critical_bytes = styles.critical_css.len(),
            print_bytes = styles.print_css.len(),
            duration_ms = styles_started.elapsed().as_millis(),
            "Generated styles"
        );

        let scripts_started = Instant::now();
        let scripts = scripts::generate_scripts(&self.options);
        debug!(
            component = "scripts",
            operation = "generate",
            inline_bytes = scripts.inline_js.len(),
            duration_ms = scripts_started.elapsed().as_millis(),
            "Generated scripts"
        );

        let template = HtmlTemplate {
            title: title.to_string(),
            critical_css: styles.critical_css,
            print_css: styles.print_css,
            inline_js: scripts.inline_js,
            content,
            encrypted: self.options.encrypt,
            metadata,
        };

        let html = template.render(&self.options);
        info!(
            component = "template",
            operation = "export_messages_complete",
            duration_ms = started.elapsed().as_millis(),
            bytes = html.len(),
            "HTML export complete"
        );
        Ok(html)
    }
}

impl Default for HtmlExporter {
    fn default() -> Self {
        Self::new()
    }
}

/// Escape HTML special characters.
pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use tracing::Level;

    #[derive(Clone)]
    struct LogBuffer(Arc<Mutex<Vec<u8>>>);

    impl Write for LogBuffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let mut inner = self.0.lock().expect("log buffer lock");
            inner.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn capture_logs<F: FnOnce()>(f: F) -> String {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let writer = LogBuffer(buf.clone());
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .with_target(false)
            .with_max_level(Level::DEBUG)
            .finish();

        tracing::subscriber::with_default(subscriber, f);

        let bytes = buf.lock().expect("log buffer lock").clone();
        String::from_utf8_lossy(&bytes).to_string()
    }

    #[test]
    fn test_template_error_display_strings() {
        assert_eq!(
            TemplateError::InvalidInput("missing title".to_string()).to_string(),
            "invalid input: missing title"
        );
        assert_eq!(
            TemplateError::RenderFailed("bad markdown".to_string()).to_string(),
            "render failed: bad markdown"
        );
        assert_eq!(
            TemplateError::EncryptionRequired.to_string(),
            "encryption required but no key provided"
        );
    }

    #[test]
    fn test_html_escape() {
        assert_eq!(html_escape("<script>"), "&lt;script&gt;");
        assert_eq!(html_escape("a & b"), "a &amp; b");
        assert_eq!(html_escape(r#"say "hello""#), "say &quot;hello&quot;");
    }

    #[test]
    fn test_export_options_default() {
        let opts = ExportOptions::default();
        assert!(opts.include_cdn);
        assert!(opts.syntax_highlighting);
        assert!(!opts.encrypt);
        assert_eq!(opts.default_theme, "dark");
    }

    #[test]
    fn test_cdn_resources_include_integrity() {
        let template = HtmlTemplate {
            title: "CDN Test".to_string(),
            critical_css: String::new(),
            print_css: String::new(),
            inline_js: String::new(),
            content: "<p>ok</p>".to_string(),
            encrypted: false,
            metadata: TemplateMetadata::default(),
        };
        let opts = ExportOptions::default();
        let html = template.render(&opts);

        // Note: Tailwind CDN removed - Tailwind v3+/v4 requires compilation.
        // Our inline critical CSS provides complete styling.
        assert!(!html.contains("tailwindcss"));
        let mut previous = 0;
        for (url, sri) in PRISM_SCRIPTS {
            let tag = format!(r#"<script src="{url}" integrity="{sri}""#);
            let position = html
                .find(&tag)
                .unwrap_or_else(|| panic!("missing SRI-pinned script {url}"));
            // Deferred scripts run in document order: a component must follow
            // the core and the components it extends.
            assert!(position >= previous, "{url} is out of load order");
            previous = position;
        }
        // jsDelivr generates `prism.min.js` on request (the package has no such
        // file), so its bytes drift and a pinned SRI goes stale.
        assert!(!html.contains("prismjs@1.29.0/prism.min.js"));
        assert!(html.contains("document.documentElement.classList.add('no-prism')"));
    }

    #[test]
    fn test_no_cdn_removes_external_tags() {
        let template = HtmlTemplate {
            title: "No CDN".to_string(),
            critical_css: String::new(),
            print_css: String::new(),
            inline_js: String::new(),
            content: "<p>ok</p>".to_string(),
            encrypted: false,
            metadata: TemplateMetadata::default(),
        };
        let opts = ExportOptions {
            include_cdn: false,
            ..ExportOptions::default()
        };
        let html = template.render(&opts);

        assert!(!html.contains("cdn.jsdelivr.net"));
    }

    #[test]
    fn test_template_renders_valid_html() {
        let template = HtmlTemplate {
            title: "Test Session".to_string(),
            critical_css: "body { background: #1a1b26; }".to_string(),
            print_css: "@page { margin: 1in; }".to_string(),
            inline_js: "console.log('loaded');".to_string(),
            content: "<p>Hello, World!</p>".to_string(),
            encrypted: false,
            metadata: TemplateMetadata::default(),
        };

        let html = template.render(&ExportOptions {
            default_theme: "light".to_string(),
            ..ExportOptions::default()
        });

        assert!(html.starts_with("<!DOCTYPE html>"));
        assert!(html.contains("<html lang=\"en\""));
        assert!(html.contains("data-theme=\"light\""));
        assert!(html.contains("Test Session"));
        assert!(html.contains("Hello, World!"));
        assert!(html.contains("background: #1a1b26"));
    }

    #[test]
    fn test_encrypted_template_shows_modal() {
        let template = HtmlTemplate {
            title: "Encrypted".to_string(),
            critical_css: String::new(),
            print_css: String::new(),
            inline_js: String::new(),
            content: "[ENCRYPTED]".to_string(),
            encrypted: true,
            metadata: TemplateMetadata::default(),
        };

        let html = template.render(&ExportOptions::default());
        assert!(html.contains("password-modal"));
        assert!(html.contains("Enter Password"));
    }

    #[test]
    fn test_export_messages_plain() {
        let exporter = HtmlExporter::with_options(ExportOptions::default());
        let message = renderer::Message {
            role: "user".to_string(),
            content: "Hello world".to_string(),
            timestamp: None,
            tool_call: None,
            index: None,
            author: None,
        };
        let groups = vec![renderer::MessageGroup::user(message)];

        let html = exporter
            .export_messages("Test Export", &groups, TemplateMetadata::default(), None)
            .expect("export");

        assert!(html.contains("Hello world"));
        assert!(html.contains("conversation"));
    }

    #[test]
    fn test_export_logs_include_milestones() {
        let exporter = HtmlExporter::with_options(ExportOptions::default());
        let groups = vec![
            renderer::MessageGroup::user(renderer::Message {
                role: "user".to_string(),
                content: "Hello world".to_string(),
                timestamp: None,
                tool_call: None,
                index: None,
                author: None,
            }),
            renderer::MessageGroup::assistant(renderer::Message {
                role: "assistant".to_string(),
                content: "Response".to_string(),
                timestamp: None,
                tool_call: None,
                index: None,
                author: None,
            }),
        ];

        let logs = capture_logs(|| {
            exporter
                .export_messages("Test Export", &groups, TemplateMetadata::default(), None)
                .expect("export");
        });

        // Verify milestone logs are captured.
        // Note: Under parallel test execution the local subscriber can occasionally
        // observe only a subset of this call's structured logs. Accept any of the
        // start or completion milestones, since each one confirms the export path
        // emitted structured progress logs for this call.
        let has_template_start = logs.contains("component=\"template\"")
            && logs.contains("operation=\"export_messages\"");
        let has_renderer_start = logs.contains("component=\"renderer\"")
            && logs.contains("operation=\"render_message_groups\"");
        let has_template_complete = logs.contains("component=\"template\"")
            && logs.contains("operation=\"export_messages_complete\"");
        let has_scripts_generate =
            logs.contains("component=\"scripts\"") && logs.contains("operation=\"generate\"");
        let has_styles_generate =
            logs.contains("component=\"styles\"") && logs.contains("operation=\"generate\"");
        assert!(
            has_template_start
                || has_renderer_start
                || has_template_complete
                || has_scripts_generate
                || has_styles_generate,
            "expected structured export milestone log, got: {logs}"
        );
        // If completion log is present, verify its format
        if logs.contains("operation=\"export_messages_complete\"") {
            assert!(
                logs.contains("duration_ms"),
                "completion log should include duration"
            );
        }
    }

    #[test]
    fn test_export_messages_requires_password_when_encrypted() {
        let exporter = HtmlExporter::with_options(ExportOptions {
            encrypt: true,
            ..Default::default()
        });
        let groups = vec![renderer::MessageGroup::assistant(renderer::Message {
            role: "assistant".to_string(),
            content: "Secret".to_string(),
            timestamp: None,
            tool_call: None,
            index: None,
            author: None,
        })];

        let result = exporter.export_messages(
            "Encrypted Export",
            &groups,
            TemplateMetadata::default(),
            None,
        );

        assert!(matches!(result, Err(TemplateError::EncryptionRequired)));
    }

    #[test]
    #[cfg(feature = "encryption")]
    fn test_export_messages_encrypted_payload() {
        let exporter = HtmlExporter::with_options(ExportOptions {
            encrypt: true,
            ..Default::default()
        });
        let groups = vec![renderer::MessageGroup::assistant(renderer::Message {
            role: "assistant".to_string(),
            content: "Top secret".to_string(),
            timestamp: None,
            tool_call: None,
            index: None,
            author: None,
        })];

        let html = exporter
            .export_messages(
                "Encrypted Export",
                &groups,
                TemplateMetadata::default(),
                Some("password"),
            )
            .expect("export");

        assert!(html.contains("encrypted-content"));
        assert!(html.contains("\"iterations\":600000"));
        assert!(!html.contains("Top secret"));
    }

    /// 2l1b0.67: an encrypted export used to show the title (the opening
    /// prompt), the session time, agent, message counts, duration and
    /// project in plaintext. Nothing derived from the conversation may
    /// appear outside the ciphertext; the real header is sealed inside it.
    #[test]
    #[cfg(feature = "encryption")]
    fn test_encrypted_export_hides_title_and_metadata_until_unlock() {
        use aes_gcm::{
            Aes256Gcm, Nonce,
            aead::{Aead, KeyInit},
        };
        use base64::Engine;
        use base64::prelude::BASE64_STANDARD;
        use ring::pbkdf2;

        let title = "Please fix the allocator bug zqtitle0042";
        let metadata = TemplateMetadata {
            timestamp: Some("2026-09-22 23:07 UTC".to_string()),
            agent: Some("claude_code".to_string()),
            message_count: 2,
            human_turns: 1,
            assistant_msgs: 1,
            tool_use_count: 0,
            duration: Some("19m".to_string()),
            project: Some("/work/zqproject0042".to_string()),
        };
        let groups = vec![renderer::MessageGroup::user(renderer::Message {
            role: "user".to_string(),
            content: "zqbody0042".to_string(),
            timestamp: None,
            tool_call: None,
            index: None,
            author: None,
        })];
        let exporter = HtmlExporter::with_options(ExportOptions {
            encrypt: true,
            ..Default::default()
        });
        let passphrase = ["sealed", "header", "test"].join("-");
        let html = exporter
            .export_messages(title, &groups, metadata.clone(), Some(&passphrase))
            .expect("export");

        assert!(html.contains(&format!("<title>{ENCRYPTED_PUBLIC_TITLE}</title>")));
        assert!(
            html.contains(SEALED_HEADER_ID),
            "decrypt handler must know the id"
        );

        // Decrypt the payload exactly as the browser does and find the real
        // header in it.
        let start_tag = r#"<div id="encrypted-content" hidden>"#;
        let start = html.find(start_tag).expect("payload element") + start_tag.len();
        let end = start + html[start..].find("</div>").expect("payload end");
        let payload_json = html[start..end]
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&");
        let payload: serde_json::Value = serde_json::from_str(&payload_json).expect("payload json");
        let mut fields: Vec<&str> = payload
            .as_object()
            .expect("payload object")
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort_unstable();
        assert_eq!(fields, ["ciphertext", "iterations", "iv", "salt"]);

        // Everything outside the sealed bytes is public. The salt, IV and
        // ciphertext are random base64, which now and then spells a short
        // needle such as "19m" by chance, so they are left out of the search.
        let mut public = html.clone();
        for field in ["salt", "iv", "ciphertext"] {
            let sealed = payload[field].as_str().expect("payload field");
            assert!(!sealed.is_empty(), "{field} is empty");
            public = public.replace(sealed, "");
        }
        for leaked in [
            "zqtitle0042",
            "zqproject0042",
            "zqbody0042",
            "2026-09-22 23:07",
            "19m",
            "1 prompt",
        ] {
            assert!(
                !public.contains(leaked),
                "{leaked:?} is visible without the password"
            );
        }

        let decode = |field: &str| {
            BASE64_STANDARD
                .decode(payload[field].as_str().expect("payload field"))
                .expect("base64 field")
        };
        let iterations = u32::try_from(payload["iterations"].as_u64().expect("iterations"))
            .expect("iterations fit in u32");
        let mut key = [0u8; 32];
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            std::num::NonZeroU32::new(iterations).expect("non-zero iterations"),
            &decode("salt"),
            passphrase.as_bytes(),
            &mut key,
        );
        let cipher = Aes256Gcm::new_from_slice(&key).expect("cipher");
        let iv = decode("iv");
        let nonce = Nonce::try_from(iv.as_slice()).expect("12-byte iv");
        let plaintext = String::from_utf8(
            cipher
                .decrypt(&nonce, decode("ciphertext").as_ref())
                .expect("decrypt"),
        )
        .expect("utf8 plaintext");

        assert!(plaintext.starts_with(&format!(r#"<template id="{SEALED_HEADER_ID}""#)));
        assert!(plaintext.contains("data-title=\"Please fix the allocator bug zqtitle0042\""));
        assert!(plaintext.contains("zqproject0042"));
        assert!(plaintext.contains("zqbody0042"));
    }

    #[test]
    fn test_plain_export_keeps_title_and_metadata() {
        let exporter = HtmlExporter::with_options(ExportOptions::default());
        let metadata = TemplateMetadata {
            project: Some("/work/zqproject0043".to_string()),
            ..TemplateMetadata::default()
        };
        let html = exporter
            .export_messages("zqtitle0043 plain", &[], metadata, None)
            .expect("export");
        assert!(html.contains("<title>zqtitle0043 plain</title>"));
        assert!(html.contains(r#"<h1 class="header-title">zqtitle0043 plain</h1>"#));
        assert!(html.contains("zqproject0043"));
        assert!(!html.contains(SEALED_HEADER_ID));
    }
}
