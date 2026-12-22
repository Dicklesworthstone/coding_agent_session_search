//! Credential masking for text whose JSON cannot be read as JSON.
//!
//! Tool output is often cut off, numbered line by line, coloured, or mixed with
//! prose, so there is no tree for the structured policy to walk (GH #622). This
//! pass reads the characters instead. It looks for a credential field's name
//! wherever a name can stand, hides the value behind it, and keeps every other
//! byte. Where a damaged value ends is a guess, so it errs towards hiding more.
//!
//! A credential whose field name was itself cut away cannot be recognised. If
//! the name's rest follows the note of a cut ("…", "[12 lines omitted]"), the
//! value is hidden anyway.

use std::ops::Range;

use super::{
    MAX_EMBEDDED_JSON_LAYERS, REDACTED, SECRET_REGEX_SET, is_sensitive_json_field,
    visit_match_spans, yaml_secret_blocks,
};

/// Containers nested deeper than this inside one value hide the rest of the text.
const MAX_VALUE_DEPTH: usize = 128;
/// The longest unquoted or single-quoted field name looked for before a `:` or `=`.
const MAX_BARE_NAME_BYTES: usize = 128;

struct Span {
    range: Range<usize>,
    /// The marker replaces a value together with its quotes, so it needs its own.
    quoted: bool,
    layer: usize,
}

/// `text` with every credential replaced by the marker and nothing else changed.
pub(super) fn mask(text: &str) -> String {
    let mut spans = credential_spans(text, &mut |_| {});
    spans.sort_by_key(|span| (span.range.start, std::cmp::Reverse(span.range.end)));
    let mut output = String::with_capacity(text.len());
    let mut copied_until = 0;
    let mut spans = spans.into_iter().peekable();
    while let Some(mut span) = spans.next() {
        while let Some(next) = spans.next_if(|next| next.range.start < span.range.end) {
            span.range.end = span.range.end.max(next.range.end);
        }
        output.push_str(&text[copied_until..span.range.start]);
        // Inside an encoded string, a quote carries that string's escapes.
        let escapes = (1_usize << span.layer) - 1;
        for part in [REDACTED, ""] {
            if span.quoted {
                output.extend(std::iter::repeat_n('\\', escapes));
                output.push('"');
            }
            output.push_str(part);
        }
        copied_until = span.range.end;
    }
    output.push_str(&text[copied_until..]);
    output
}

/// Whether [`mask`] would hide anything. `decoded` also receives every escaped
/// part of the text with its escapes resolved, layer by layer, for callers that
/// look for more than credentials.
pub(super) fn holds_credential(text: &str, decoded: &mut dyn FnMut(&str)) -> bool {
    !credential_spans(text, decoded).is_empty()
}

/// Whether the string in `text[start..end]` is the name of a field that needs
/// [`mask`]. Outside of readable JSON, as in a file shown with line numbers or
/// in search output, no structure would hide the field's value.
pub(super) fn names_a_credential(text: &str, start: usize, end: usize) -> bool {
    if !text[skip_blank(text, end)..].starts_with(':') || is_operand(text, start) {
        return false;
    }
    let name = plain_name(&text[start + 1..end - 1]);
    name == "value"
        || name.eq_ignore_ascii_case("cookies")
        || is_sensitive_json_field(&name)
        || has_gap(&name)
}

/// Whether `text` begins inside of a field's name, which is unknown then.
pub(super) fn begins_inside_a_name(text: &str) -> bool {
    text.find('"').is_some_and(|quote| {
        text[skip_blank(text, quote + 1)..].starts_with(':') && lost_its_start(&text[..quote])
    })
}

fn credential_spans(text: &str, decoded: &mut dyn FnMut(&str)) -> Vec<Span> {
    let mut spans = Vec::new();
    collect(text, 0, decoded, &mut spans);
    spans
}

fn collect(text: &str, layer: usize, decoded: &mut dyn FnMut(&str), spans: &mut Vec<Span>) {
    let mut fields = Fields::new(text, layer);
    pattern_spans(text, 0, layer, spans);

    // Try the text between every two quotes: damage can turn openers into
    // closers, so no pairing of the quotes can be trusted.
    let mut start = 0;
    let mut quotes = unescaped_quotes(text);
    loop {
        let quote = quotes.next();
        let end = quote.unwrap_or(text.len());
        let part = &text[start..end];
        if part.len() < text.len() {
            pattern_spans(part, start, layer, spans);
        }
        if part.contains('\\') {
            if layer == MAX_EMBEDDED_JSON_LAYERS {
                spans.push(Span {
                    range: start..end,
                    quoted: false,
                    layer,
                });
            } else {
                let plain = Unescaped::new(part);
                decoded(&plain.text);
                let mut inner = Vec::new();
                collect(&plain.text, layer + 1, decoded, &mut inner);
                spans.extend(inner.into_iter().map(|span| Span {
                    range: start + plain.source_offset(span.range.start)
                        ..start + plain.source_offset(span.range.end),
                    ..span
                }));
            }
        }
        let Some(quote) = quote else { break };
        if let Some(value) = after_separator(text, quote + 1)
            && (start == 0 || !is_operand(text, start - 1))
        {
            let beheaded = start == 0 && lost_its_start(part);
            // Only JSON's own `:` hides whatever follows. `"token" => ...` can
            // be code, so it follows the rules for names without quotes.
            let bare = !text[skip_blank(text, quote + 1)..].starts_with(':');
            fields.add(part, beheaded, value, bare);
        }
        start = quote + 1;
    }

    // JavaScript, TOML and shell text also names fields without double quotes.
    for (at, _) in text.match_indices([':', '=']) {
        if let Some(name) = bare_name_before(text, at)
            && let Some(value) = after_separator(text, at)
            && !text[at..value].contains('\n')
        {
            fields.add(name, false, value, true);
        }
    }
    fields.finish(spans);
}

fn pattern_spans(text: &str, offset: usize, layer: usize, spans: &mut Vec<Span>) {
    let matches = SECRET_REGEX_SET.matches(text);
    if !matches.matched_any() && !(text.contains('\n') && text.contains(['|', '>'])) {
        return;
    }
    visit_match_spans(
        text,
        &matches,
        std::iter::empty(),
        yaml_secret_blocks(text),
        true,
        &mut |mut range| {
            // An unquoted assignment also matches the quote that closes the
            // string around it. That quote belongs to the text.
            if text[range.clone()].matches('"').count() % 2 == 1 {
                range.end -= closing_quote_len(&text[range.clone()]);
            }
            spans.push(Span {
                range: offset + range.start..offset + range.end,
                quoted: false,
                layer,
            });
        },
    );
}

/// Bytes of the quote `text` ends with, including the escapes it needs at its
/// own layer: 2^n - 1 backslashes. Any others in front of it are content.
fn closing_quote_len(text: &str) -> usize {
    let Some(before) = text.strip_suffix('"') else {
        return 0;
    };
    let backslashes = before.len() - before.trim_end_matches('\\').len();
    1 << (backslashes + 1).trailing_zeros()
}

fn unescaped_quotes(text: &str) -> impl Iterator<Item = usize> + '_ {
    let mut escaped = false;
    text.bytes().enumerate().filter_map(move |(at, byte)| {
        let quote = byte == b'"' && !escaped;
        escaped = byte == b'\\' && !escaped;
        quote.then_some(at)
    })
}

/// The fields of one text layer that hold, or may hold, a credential.
struct Fields<'a> {
    text: &'a str,
    layer: usize,
    sensitive: Vec<Field>,
    /// `value` members. They are credentials if a `name` or `key` says so.
    values: Vec<Field>,
    values_are_sensitive: bool,
}

struct Field {
    value: usize,
    /// Not a JSON field, so that what follows can be code.
    bare: bool,
}

impl<'a> Fields<'a> {
    fn new(text: &'a str, layer: usize) -> Self {
        Self {
            text,
            layer,
            sensitive: Vec::new(),
            values: Vec::new(),
            values_are_sensitive: false,
        }
    }

    fn add(&mut self, name: &str, beheaded: bool, value: usize, bare: bool) {
        let name = plain_name(name);
        let field = Field { value, bare };
        match name.as_str() {
            // A record's label and value can be damaged in any order, so one
            // sensitive label covers every `value` around it.
            "name" | "key" => self.values_are_sensitive |= sensitive_label(self.text, value),
            "value" => self.values.push(field),
            _ if name.eq_ignore_ascii_case("cookies") => self.values_are_sensitive = true,
            _ if beheaded || is_sensitive_json_field(&name) || (!bare && has_gap(&name)) => {
                self.sensitive.push(field);
            }
            _ => {}
        }
    }

    fn finish(mut self, spans: &mut Vec<Span>) {
        if self.values_are_sensitive {
            self.sensitive.append(&mut self.values);
        }
        self.sensitive
            .sort_by_key(|field| (field.value, field.bare));
        let mut hidden_until = 0;
        for field in &self.sensitive {
            if field.value < hidden_until {
                continue;
            }
            if let Some((range, quoted)) = value_span(self.text, field) {
                hidden_until = range.end;
                spans.push(Span {
                    range,
                    quoted,
                    layer: self.layer,
                });
            }
        }
    }
}

/// The part of a field's value to hide, and whether it includes the quotes.
fn value_span(text: &str, field: &Field) -> Option<(Range<usize>, bool)> {
    let start = field.value;
    let bytes = text.as_bytes();
    let end = if field.bare {
        match bytes.get(start)? {
            // A quote in front of a comma, a closer or the line's end closes
            // the string that holds this text: `"prompt": "Password: ", ...`.
            b'"' | b'\'' | b'`' => {
                let next = skip_blank(text, start + 1);
                if text[start + 1..next].contains('\n')
                    || matches!(bytes.get(next), None | Some(b',' | b'}' | b']' | b':'))
                {
                    return None;
                }
                string_end(text, start).0
            }
            // A block of code: `token => {`.
            b'{' if text[..start].trim_end().ends_with("=>") => return None,
            b'{' | b'[' => value_end(text, start, true),
            b'0'..=b'9' => text[start..]
                .find(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '}' | ']' | ')' | '"'))
                .map_or(text.len(), |len| start + len),
            // An unquoted word follows the plain-text assignment rule.
            _ => return None,
        }
    } else {
        value_end(text, start, false)
    };
    let end = start + text[start..end].trim_end().len();
    let value = &text[start..end];
    if value.is_empty() || value == "null" || value == REDACTED {
        return None;
    }
    if value.starts_with(['"', '\'', '`']) {
        let (closed_at, closed) = string_end(text, start);
        if closed_at >= end {
            let content = start + 1..if closed { end - 1 } else { end };
            let hidden = content.is_empty() || &text[content.clone()] == REDACTED;
            return (!hidden).then_some((content, false));
        }
    }
    Some((start..end, true))
}

/// Where the value that starts at `start` ends: at the next comma, closer or
/// line end outside its own strings and containers. A container that is closed
/// wrongly or not at all hides the rest of the text. Behind a comma, a string
/// that is no field name still belongs to the value: its list lost its start.
fn value_end(text: &str, start: usize, first_only: bool) -> usize {
    let bytes = text.as_bytes();
    let mut closers = Vec::new();
    let mut seen = false;
    let mut may_open = true;
    let mut at = start;
    while let Some(&byte) = bytes.get(at) {
        let color = color_len(&bytes[at..]);
        if color > 0 {
            at += color;
            continue;
        }
        if byte == b'"' || (may_open && matches!(byte, b'\'' | b'`')) {
            at = string_end(text, at).0;
            seen = true;
            may_open = false;
            continue;
        }
        match byte {
            b'{' | b'[' => {
                if closers.len() == MAX_VALUE_DEPTH {
                    return text.len();
                }
                closers.push(if byte == b'{' { b'}' } else { b']' });
            }
            b'}' | b']' => match closers.pop() {
                None => return at,
                Some(closer) if closer != byte => return text.len(),
                Some(_) if first_only && closers.is_empty() => return at + 1,
                Some(_) => seen = true,
            },
            b',' if closers.is_empty() => {
                let next = skip_blank(text, at + 1);
                if bytes.get(next) != Some(&b'"')
                    || after_separator(text, string_end(text, next).0).is_some()
                {
                    return at;
                }
                at = next;
                continue;
            }
            b'\n' if closers.is_empty() && seen => return at,
            _ if !byte.is_ascii_whitespace() => seen = true,
            _ => {}
        }
        if !byte.is_ascii_whitespace() {
            may_open = matches!(byte, b'{' | b'[' | b',' | b':' | b'=');
        }
        at += 1;
    }
    text.len()
}

/// The end of the string whose quote is at `start`, and whether it was closed.
fn string_end(text: &str, start: usize) -> (usize, bool) {
    let bytes = text.as_bytes();
    let mut at = start + 1;
    while let Some(&byte) = bytes.get(at) {
        if byte == bytes[start] {
            return (at + 1, true);
        }
        at += if byte == b'\\' { 2 } else { 1 };
    }
    (text.len(), false)
}

/// Whether a record's `name` or `key` names a credential, or was cut and may.
fn sensitive_label(text: &str, value: usize) -> bool {
    if !text[value..].starts_with(['"', '\'', '`']) {
        return false;
    }
    let (end, closed) = string_end(text, value);
    if !closed {
        return true;
    }
    let label = plain_name(&text[value + 1..end - 1]);
    is_sensitive_json_field(&label) || has_gap(&label)
}

/// Where the value starts, if a `:` or `=` (or `=>`, `:=`) comes next. `==`
/// compares, and a `=` on a later line belongs to something else.
fn after_separator(text: &str, at: usize) -> Option<usize> {
    let separator = skip_blank(text, at);
    let after = text[separator..].strip_prefix([':', '='])?;
    if text[separator..].starts_with('=')
        && (after.starts_with('=') || text[at..separator].contains('\n'))
    {
        return None;
    }
    let value = after.trim_start_matches([':', '=', '>']);
    Some(skip_blank(text, text.len() - value.len()))
}

/// Whether code compares or selects the string at `quote`, as in `== "token":`,
/// `? "password" : "text"` or `case "token":`. It is no field's name then.
fn is_operand(text: &str, quote: usize) -> bool {
    let before = text[..quote].trim_end_matches([' ', '\t']);
    before.ends_with(['=', '?'])
        || (before.len() < quote
            && before
                .strip_suffix("case")
                .is_some_and(|before| !before.ends_with(is_name_char)))
}

fn bare_name_before(text: &str, separator: usize) -> Option<&str> {
    let before = text[..separator].trim_end_matches([' ', '\t']);
    let name = if let Some(quoted) = before.strip_suffix(['\'', '`']) {
        let quote = char::from(before.as_bytes()[quoted.len()]);
        &quoted[quoted.rfind(quote)? + 1..]
    } else {
        let start = before
            .bytes()
            .rev()
            .take(MAX_BARE_NAME_BYTES + 1)
            .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'$'))
            .count();
        &before[before.len() - start..]
    };
    (!name.is_empty() && name.len() <= MAX_BARE_NAME_BYTES).then_some(name)
}

/// The first position from `at` on that is neither blank nor a colour code.
fn skip_blank(text: &str, mut at: usize) -> usize {
    let bytes = text.as_bytes();
    while let Some(byte) = bytes.get(at) {
        let step = if byte.is_ascii_whitespace() {
            1
        } else {
            color_len(&bytes[at..])
        };
        if step == 0 {
            break;
        }
        at += step;
    }
    at
}

/// Length of the terminal colour code `bytes` starts with, or 0. Logs often
/// keep the code and lose the escape byte in front of it.
fn color_len(bytes: &[u8]) -> usize {
    let escape = usize::from(bytes.first() == Some(&0x1b));
    if bytes.get(escape) != Some(&b'[') {
        return 0;
    }
    let digits = bytes[escape + 1..]
        .iter()
        .take_while(|byte| byte.is_ascii_digit() || **byte == b';')
        .count();
    match bytes.get(escape + 1 + digits) {
        Some(b'm' | b'K') => escape + digits + 2,
        _ => 0,
    }
}

/// A field name without its escapes and colour codes.
fn plain_name(name: &str) -> String {
    let name = Unescaped::new(name).text;
    let mut output = String::with_capacity(name.len());
    let mut rest = name.as_str();
    while let Some(next) = rest.chars().next() {
        let color = color_len(rest.as_bytes());
        if color == 0 {
            output.push(next);
        }
        rest = &rest[color.max(next.len_utf8())..];
    }
    output
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '$' | '\\')
}

/// Line numbers and what stands around them.
fn numbers_a_line(c: char) -> bool {
    c.is_ascii_digit() || matches!(c, ' ' | '\t' | '|' | ':' | '→')
}

/// Whether something was cut out of this name: `pass…12 tokens truncated…ord`.
/// Only a note right in front of the name's rest counts. `"truncated": true` is
/// a field like any other, and further ahead can be code or a hidden value.
fn has_gap(name: &str) -> bool {
    let before = name
        .trim_end_matches(is_name_char)
        .trim_end_matches(|c| numbers_a_line(c) || matches!(c, '\r' | '\n'));
    let note = &before[before.rfind('\n').map_or(0, |end| end + 1)..];
    note.ends_with('…')
        || note.ends_with("...")
        || (note.ends_with([']', ')', '>'])
            && ["…", "...", "truncated", "omitted"]
                .iter()
                .any(|sign| note.contains(sign)))
}

/// Whether `part`, the text in front of the first quote, ends in the rest of a
/// field's name. Its line may have a number or the mark of a diff.
fn lost_its_start(part: &str) -> bool {
    let line = part[part.rfind('\n').map_or(0, |end| end + 1)..]
        .trim_start_matches(|c| numbers_a_line(c) || matches!(c, '>' | '+' | '-'));
    !line.is_empty() && line.chars().all(is_name_char)
}

/// A string's content with its escapes resolved, and the way back.
struct Unescaped {
    text: String,
    /// Positions in `text` and in the source from which both advance together.
    steps: Vec<(usize, usize)>,
}

impl Unescaped {
    fn new(source: &str) -> Self {
        let mut text = String::with_capacity(source.len());
        let mut steps = vec![(0, 0)];
        let mut copied_until = 0;
        while let Some(offset) = source[copied_until..].find('\\') {
            let escape = copied_until + offset;
            text.push_str(&source[copied_until..escape]);
            steps.push((text.len(), escape));
            let (character, length) = unescape(&source[escape..]);
            text.extend(character);
            copied_until = escape + length;
            steps.push((text.len(), copied_until));
        }
        text.push_str(&source[copied_until..]);
        Self { text, steps }
    }

    fn source_offset(&self, at: usize) -> usize {
        let step = self.steps.partition_point(|&(text, _)| text <= at) - 1;
        let (text, source) = self.steps[step];
        source + (at - text)
    }
}

/// The character an escape stands for and the escape's length in bytes. An
/// unknown escape stands for the character itself, so this always shortens.
fn unescape(escape: &str) -> (Option<char>, usize) {
    let hex = |start: usize, digits: usize| {
        escape
            .get(start..start + digits)
            .filter(|code| code.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .and_then(|code| u32::from_str_radix(code, 16).ok())
    };
    let Some(kind) = escape[1..].chars().next() else {
        return (None, 1);
    };
    match kind {
        'n' => (Some('\n'), 2),
        'r' => (Some('\r'), 2),
        't' => (Some('\t'), 2),
        'b' => (Some('\u{8}'), 2),
        'f' => (Some('\u{c}'), 2),
        'x' if let Some(code) = hex(2, 2) => (char::from_u32(code), 4),
        'u' if let Some(code) = hex(2, 4) => {
            if (0xd800..0xdc00).contains(&code)
                && escape[6..].starts_with("\\u")
                && let Some(low) = hex(8, 4).filter(|low| (0xdc00..0xe000).contains(low))
            {
                let code = 0x1_0000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                return (char::from_u32(code), 12);
            }
            (
                Some(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER)),
                6,
            )
        }
        other => (Some(other), 1 + other.len_utf8()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{redact_archived_content, redact_content};
    use super::*;

    #[test]
    fn unreadable_json_keeps_everything_but_the_credentials() {
        for clean in [
            r#"{"a": 1, oops}"#,
            r#"{"a": 1, "b": [1, 2"#,
            "  1814\t{\n  1815\t  \"name\": \"walrus\",\n  1816\t  \"fields\": [\n",
            r#"{"safe": 1, "safe": 2}"#,
            r#"{"prompt": "Password: ", "next": "walrus", oops}"#,
            r#"{"type": "password", "token_count": 7, oops}"#,
            r#"{"path": "C:\Users\demo\notes", "next": 1}"#,
            "\u{1b}[1;39m{\u{1b}[0m\u{1b}[34;1m\"note\"\u{1b}[0m\u{1b}[1;39m:\u{1b}[0m 1",
            r#"{"token": null, "secret": "", oops}"#,
            // Notes about a cut are fields like any other.
            r#"{"truncated": true, "omitted": 3, "output": "walrus", oops}"#,
            // Code that compares or selects a string names no field.
            "if name == \"password\":\n    return ask(walrus)\n",
            "switch (kind) {\n  case \"token\":\n    return walrus;\n}\n",
            r#"<input type={hide ? "password" : "text"} name="walrus" />"#,
            "match name {\n    \"token\" => Kind::Walrus,\n    \"pin\" => {\n        walrus()\n    }\n}\n",
            "const next = token => {\n  return walrus(\"a\", {\"b\": token});\n};\n",
            "[dependencies]\nwalrus-detection = { version = \"=0.3.10\", features = [\"a\"] }\n",
            "let secret_note = \"a\";\nfn walrus() {\n    call(\": \", \"=\");\n}\n",
        ] {
            assert_eq!(redact_content(clean), clean);
        }
        for (text, expected) in [
            (
                r#"{"note": "walrus", "password": "pw9", "b": [1"#,
                r#"{"note": "walrus", "password": "[REDACTED]", "b": [1"#,
            ),
            // Cut inside the value, inside a list, and right behind a quote.
            (
                r#"{"note": "walrus", "password": "hunter2hun"#,
                r#"{"note": "walrus", "password": "[REDACTED]"#,
            ),
            (
                r#"{"credentials": ["pw9", {"x": "pw8""#,
                r#"{"credentials": "[REDACTED]""#,
            ),
            (
                r#"{"password": "pw\"tail9", "b": [1"#,
                r#"{"password": "[REDACTED]", "b": [1"#,
            ),
            // The value ends where its line does, not at a stray quote.
            (
                "{\"password\": \"pw\"tail9\n\"b\": [1",
                "{\"password\": \"[REDACTED]\"\n\"b\": [1",
            ),
            (
                r#"{"pin": 7319, "note": "walrus", oops}"#,
                r#"{"pin": "[REDACTED]", "note": "walrus", oops}"#,
            ),
            // Names with escapes, colours, a cut beginning or a marked gap.
            (
                r#"{"pass\u0077ord": "pw9", oops}"#,
                r#"{"pass\u0077ord": "[REDACTED]", oops}"#,
            ),
            (
                "{\u{1b}[34m\"password\"\u{1b}[0m\u{1b}[39m:\u{1b}[0m \u{1b}[32m\"pw9\"\u{1b}[0m, oops}",
                "{\u{1b}[34m\"password\"\u{1b}[0m\u{1b}[39m:\u{1b}[0m \u{1b}[32m\"[REDACTED]\", oops}",
            ),
            (
                r#"word": "pw9", "note": "walrus", {"b": [1"#,
                r#"word": "[REDACTED]", "note": "walrus", {"b": [1"#,
            ),
            (
                r#"{"note": "wal…12 tokens truncated…ord": "pw9", "b": 1}"#,
                r#"{"note": "wal…12 tokens truncated…ord": "[REDACTED]", "b": 1}"#,
            ),
            // The value stands on a numbered line of its own.
            (
                "  12\t{\"password\":\n  13\t  \"pw9\",\n  14\t \"note\": 1",
                "  12\t{\"password\":\n  \"[REDACTED]\",\n  14\t \"note\": 1",
            ),
            // One sensitive label covers every value member of its text.
            (
                r#"[{"value": "pw9", "name": "Authorization"}, {"name": "walrus""#,
                r#"[{"value": "[REDACTED]", "name": "Authorization"}, {"name": "walrus""#,
            ),
            (
                r#"{"cookies": [{"name": "sid", "value": "pw9"}, {"name": "x""#,
                r#"{"cookies": [{"name": "sid", "value": "[REDACTED]"}, {"name": "x""#,
            ),
            // Fields without a readable object around them: a file with line
            // numbers, search output, a diff, a part of a file, and its rest.
            (
                "     1\t{\n     2\t  \"note\": \"walrus\",\n     3\t  \"password\": \"pw9\"\n     4\t}\n",
                "     1\t{\n     2\t  \"note\": \"walrus\",\n     3\t  \"password\": \"[REDACTED]\"\n     4\t}\n",
            ),
            (
                "     1→{\n     2→  \"name\": \"Authorization\",\n     3→  \"value\": \"pw9\"\n",
                "     1→{\n     2→  \"name\": \"Authorization\",\n     3→  \"value\": \"[REDACTED]\"\n",
            ),
            (
                "a.json:2:  \"note\": \"walrus\",\na.json:3:  \"client_secret\": \"pw9\",\n",
                "a.json:2:  \"note\": \"walrus\",\na.json:3:  \"client_secret\": \"[REDACTED]\",\n",
            ),
            (
                " {\n-  \"password\": \"pw8\",\n+  \"password\": \"pw9\",\n   \"note\": \"walrus\"\n",
                " {\n-  \"password\": \"[REDACTED]\",\n+  \"password\": \"[REDACTED]\",\n   \"note\": \"walrus\"\n",
            ),
            (
                "  \"tokens\": 3,\n  \"credentials\": [\n    \"pw9\"\n  ],\n  \"port\": 5432\n",
                "  \"tokens\": 3,\n  \"credentials\": \"[REDACTED]\",\n  \"port\": 5432\n",
            ),
            (
                "word\": \"pw9\",\n  \"port\": 5432\n",
                "word\": \"[REDACTED]\",\n  \"port\": 5432\n",
            ),
            // The start of the list is missing.
            (
                r#"{"credentials": …9 tokens truncated…, "pw9"], "b": [1"#,
                r#"{"credentials": "[REDACTED]"], "b": [1"#,
            ),
            (
                r#"{"credentials": …9 tokens truncated…2", "pw9"], "b": [1"#,
                r#"{"credentials": "[REDACTED]""#,
            ),
            (
                r#"{"a": 1, "credentials" => ["pw9"], oops}"#,
                r#"{"a": 1, "credentials" => "[REDACTED]", oops}"#,
            ),
            // Encoded JSON stays encoded.
            (
                r#"{"note": "walrus", "body": "{\"password\": \"pw9\", \"pin\": 7}", "b": [1"#,
                r#"{"note": "walrus", "body": "{\"password\": \"[REDACTED]\", \"pin\": \"[REDACTED]\"}", "b": [1"#,
            ),
            (
                r#"{"body": "{\u0022password\u0022: \u0022pw9\u0022}", oops}"#,
                r#"{"body": "{\u0022password\u0022: \u0022[REDACTED]\u0022}", oops}"#,
            ),
            (
                r#"{"password": "pw8", "note": "walrus", "password": "pw9"}"#,
                r#"{"password": "[REDACTED]", "note": "walrus", "password": "[REDACTED]"}"#,
            ),
            // JavaScript and hash syntax beside JSON.
            (
                r#"{"a": 1, password: 'pw9', "token" => "pw8"}"#,
                r#"{"a": 1, password: '[REDACTED]', "token" => "[REDACTED]"}"#,
            ),
        ] {
            let masked = redact_content(text);
            assert_eq!(masked, expected, "{text}");
            assert_eq!(redact_archived_content(&masked), masked, "{text}");
            assert!(holds_credential(text, &mut |_| {}));
            assert!(!holds_credential(&masked, &mut |_| {}), "{masked}");
        }
    }

    #[test]
    fn valid_json_with_a_field_and_a_token_stays_valid() {
        let token = format!("sk-ant-{}", "a1B2c3D4e5F6".repeat(3));
        let text = format!(
            "{{\n  \"note\": \"walrus\",\n  \"pin\": 7319,\n  \"cmd\": \"run KEY={token}\"\n}}"
        );
        let masked = redact_content(&text);
        assert_eq!(
            masked,
            "{\n  \"note\": \"walrus\",\n  \"pin\": \"[REDACTED]\",\n  \"cmd\": \"run KEY=[REDACTED]\"\n}"
        );
        assert!(serde_json::from_str::<serde_json::Value>(&masked).is_ok());
        assert_eq!(redact_archived_content(&masked), masked);
    }

    #[test]
    fn long_damaged_text_takes_linear_time() {
        let count = 200_000;
        for text in [
            format!("{{\"a\":{}", "[".repeat(count)),
            format!("{{\"a\" oops {}", "\"pin\":[".repeat(count)),
            format!("{{\"a\" oops \"{}", "\\".repeat(count)),
            format!("{{\"a\" oops {}", "x:".repeat(count)),
            format!("{{\"a\" oops {}", "' :".repeat(count)),
            format!("{{\"a\" oops {}", "\"pin\":\"".repeat(count)),
        ] {
            let started = std::time::Instant::now();
            let _ = mask(&text);
            assert!(started.elapsed().as_secs() < 20, "{}", &text[..20]);
        }
    }

    /// Every planted credential contains this, and nothing else does.
    const PLANTED: &str = "zq";
    /// Harmless values contain this.
    const HARMLESS: &str = "walrus";

    struct Random(u64);

    impl Random {
        fn below(&mut self, limit: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            usize::try_from(self.0 >> 33).unwrap() % limit
        }

        fn pick<T: Copy>(&mut self, items: &[T]) -> T {
            items[self.below(items.len())]
        }
    }

    /// JSON text, and for every planted credential the bytes that identify it:
    /// from the first quote of its name to the first byte of its value.
    #[derive(Default)]
    struct Document {
        text: String,
        names: Vec<Range<usize>>,
        pretty: bool,
        color: bool,
        depth: usize,
    }

    impl Document {
        fn line(&mut self) {
            if self.pretty {
                self.text.push('\n');
                self.text.push_str(&"  ".repeat(self.depth));
            }
        }

        fn name(&mut self, name: &str, random: &mut Random) {
            let (on, off) = if self.color {
                ("\u{1b}[34;1m", "\u{1b}[0m")
            } else {
                ("", "")
            };
            let separator = random.pick(&[":", ": ", " : "]);
            self.text
                .push_str(&format!("{on}\"{name}\"{off}{separator}{on}"));
        }

        fn planted(&mut self, random: &mut Random) {
            self.text.push_str(random.pick(&[
                "\"zq7\"",
                "\"zq-long-value-0123456789\"",
                "\"a\\\"zq, } ] tail\"",
                "\"\\\\zq\\\\\"",
                "[\"zq1\", \"zq2\"]",
                "{\"user\": \"zq3\", \"list\": [\"zq4\", {\"x\": \"zq5\"}]}",
            ]));
        }

        fn object(&mut self, random: &mut Random) {
            self.text.push('{');
            self.depth += 1;
            for member in 0..1 + random.below(4) {
                if member > 0 {
                    self.text.push(',');
                }
                self.line();
                let start = self.text.len();
                match random.below(8) {
                    0 | 1 => {
                        let name = random.pick(&[
                            "password",
                            "DB_PASSWORD",
                            "api-key",
                            "authToken",
                            "pass\\u0077ord",
                            "client_secret",
                            "Authorization",
                        ]);
                        self.name(name, random);
                        self.names.push(start..self.text.len() + 1);
                        self.planted(random);
                    }
                    2 => {
                        self.name("headers", random);
                        self.text.push('[');
                        let label = random.pick(&["Authorization", "X-Api-Key", "Set-Cookie"]);
                        let start = self.text.len();
                        self.text
                            .push_str(&format!("{{\"name\": \"{label}\", \"value\": \"zq6\"}}"));
                        self.names.push(start..self.text.len() - r#"zq6"}"#.len());
                        self.text.push(']');
                    }
                    3 if self.depth < 4 => {
                        self.name("nested", random);
                        self.object(random);
                    }
                    4 if self.depth < 4 => {
                        self.name("items", random);
                        self.text.push('[');
                        self.object(random);
                        self.text.push(']');
                    }
                    _ => {
                        let name = random.pick(&["note", "path", "token_count", "id"]);
                        self.name(name, random);
                        self.text.push_str(random.pick(&[
                            "\"walrus\"",
                            "\"a walrus: [1, 2] {x}\"",
                            "\"C:\\\\walrus\\\\new\"",
                            "[1, \"walrus\", null]",
                        ]));
                    }
                }
            }
            self.depth -= 1;
            self.line();
            self.text.push('}');
        }
    }

    /// `None` if the damage took a credential's name away without a trace.
    fn damage(document: &Document, random: &mut Random) -> Option<String> {
        let text = &document.text;
        let names = &document.names;
        let at = random.below(text.len());
        let mut damaged = text.clone();
        match random.below(6) {
            // The end is missing.
            0 => damaged.truncate(at),
            // The middle is missing, and says so. A name may be cut in two.
            1 => {
                let end = (at + 1 + random.below(40)).min(text.len());
                let inside_a_name = names.iter().any(|name| {
                    let quote = name.start + 1 + text[name.start + 1..].find('"').unwrap();
                    text[name.start..].starts_with('"') && at > name.start && end < quote
                });
                if !inside_a_name && !names.iter().all(|n| end <= n.start || at >= n.end) {
                    return None;
                }
                let gap = random.pick(&["…12 tokens truncated…", "\n[... omitted 9 lines ...]\n"]);
                // Without a line break this is readable JSON with an odd name.
                if inside_a_name && !gap.contains('\n') {
                    return None;
                }
                damaged.replace_range(at..end, gap);
            }
            // Something that is no JSON stands in front of a comma.
            2 => {
                let comma = at + text[at..].find(',')?;
                if names.iter().any(|n| comma > n.start && comma < n.end) {
                    return None;
                }
                let noise = random.pick(&[" oops", "\"", "]", "}", " // it's"]);
                // A closer inside a credential's own value ends that value.
                let ends_a_value = |n: &Range<usize>| {
                    n.end <= comma && comma < n.end - 1 + planted_len(&text[n.end - 1..])
                };
                if noise == "}" && names.iter().any(ends_a_value) {
                    return None;
                }
                damaged.insert_str(comma, noise);
            }
            // A closer is missing or wrong.
            3 => {
                let closer = at + text[at..].find(['}', ']'])?;
                damaged.replace_range(closer..=closer, random.pick(&["", "]", "}", ")"]));
            }
            // The beginning is missing, up to a comma outside of any value.
            4 => {
                let comma = at + text[at..].find(",")?;
                if !text[comma..].starts_with([',']) || !text[..comma].ends_with(['"', ']', '}']) {
                    return None;
                }
                if names.iter().any(|n| comma >= n.start && comma < n.end) {
                    return None;
                }
                let value_is_open = names
                    .iter()
                    .any(|n| comma > n.end && comma < n.end + planted_len(&text[n.end - 1..]));
                if value_is_open {
                    return None;
                }
                damaged.replace_range(..=comma, "");
            }
            // It is fine, but holds a second copy of itself.
            _ => damaged.insert_str(1, &format!("\"again\": {text}, \"again\": ")),
        }
        Some(damaged)
    }

    /// Length of the well-formed JSON value `text` starts with.
    fn planted_len(text: &str) -> usize {
        let mut values = serde_json::Deserializer::from_str(text).into_iter::<serde_json::Value>();
        assert!(values.next().unwrap().is_ok(), "{text}");
        values.byte_offset()
    }

    #[test]
    fn no_planted_credential_survives_any_damage() {
        let (mut checked, mut unreadable, mut harmless, mut kept) = (0, 0, 0, 0);
        for seed in 1..=40_000_u64 {
            let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            let mut document = Document {
                pretty: random.below(2) == 0,
                color: random.below(6) == 0,
                ..Document::default()
            };
            document.object(&mut random);
            let Some(mut text) = damage(&document, &mut random) else {
                continue;
            };
            if random.below(4) == 0 {
                let mark = random.pick(&['\t', '→']);
                text = text
                    .lines()
                    .enumerate()
                    .map(|(number, line)| format!("{:>6}{mark}{line}\n", number + 1))
                    .collect();
            }
            for _ in 0..random.below(3) {
                let encoded = serde_json::to_string(&text).unwrap();
                text = match random.below(3) {
                    0 => format!("{{\"note\": \"walrus\", \"body\": {encoded}, oops}}"),
                    1 => format!("Output: {{\"body\": {encoded}"),
                    _ => format!("{{\"body\": {encoded}}}"),
                };
                if random.below(3) == 0 {
                    let mut end = text.len() - random.below(text.len() / 3);
                    while !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    text.truncate(end);
                }
            }
            let masked = mask(&text);
            let stored = redact_content(&text);
            for (what, output) in [("mask", &masked), ("stored", &stored)] {
                assert!(
                    !output.contains(PLANTED),
                    "seed {seed}, {what}:\n{text}\n=>\n{output}"
                );
            }
            assert_eq!(mask(&masked), masked, "seed {seed}:\n{text}");
            assert_eq!(
                redact_archived_content(&stored),
                stored,
                "seed {seed}:\n{text}"
            );
            checked += 1;
            unreadable += usize::from(serde_json::from_str::<serde_json::Value>(&text).is_err());
            harmless += text.matches(HARMLESS).count();
            kept += masked.matches(HARMLESS).count();
        }
        assert!(
            checked > 25_000 && unreadable > 15_000,
            "{checked}, {unreadable}"
        );
        assert!(kept * 10 > harmless * 8, "kept {kept} of {harmless}");
    }
}
