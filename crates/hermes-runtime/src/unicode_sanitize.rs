//! Invisible Unicode and bidirectional control stripping for tool metadata and tool outputs
//! (upstream `#151112`).
//!
//! Two tiers:
//! - **Tool outputs** ([`strip_tags_and_bidi_overrides`] / [`strip_tags_and_bidi_overrides_in_json`]):
//!   strips Unicode TAG prompt-injection carriers (`U+E0000..=U+E007F`, preserving England/Scotland/
//!   Wales flag tag sequences) and bidirectional overrides/isolates (`U+202A..=U+202E`,
//!   `U+2066..=U+2069`). Deliberately preserves ZWNJ (`U+200C`), ZWJ (`U+200D`), LRM/RLM
//!   (`U+200E..=U+200F`), ZWSP (`U+200B`), word joiner (`U+2060`), and BOM (`U+FEFF`) so
//!   `read_file` → `patch` never corrupts Persian/Urdu/Indic/Kurdish text or intentional markers.
//! - **Untrusted MCP metadata** ([`strip_invisible_unicode`] / [`strip_invisible_unicode_in_tool_schema`]):
//!   additionally strips zero-width spaces, word joiners, and directional marks from MCP server tool
//!   descriptions and schema comments while still preserving ZWNJ, emoji ZWJ, and regional flag tags.

use std::borrow::Cow;

use serde_json::Value;

/// The England, Scotland, and Wales flags are the one legitimate use of Unicode TAG characters.
const FLAG_TAGS: [&str; 3] = ["gbeng", "gbsct", "gbwls"];

#[inline]
fn is_tag_or_bidi_override(c: char) -> bool {
    matches!(
        c,
        '\u{202a}'..='\u{202e}' // Bidi embeddings and overrides (LRE/RLE/PDF/LRO/RLO)
            | '\u{2066}'..='\u{2069}' // Bidi isolates (LRI/RLI/FSI/PDI)
            | '\u{e0000}'..='\u{e007f}' // Unicode TAG block
    )
}

#[inline]
fn is_invisible_metadata_char(c: char) -> bool {
    is_tag_or_bidi_override(c)
        || matches!(
            c,
            '\u{061c}'                 // Arabic letter mark
                | '\u{180e}'           // Mongolian vowel separator
                | '\u{200b}'           // ZWSP (ZWNJ U+200C is deliberately preserved)
                | '\u{200d}'..='\u{200f}' // ZWJ (non-emoji), LRM, RLM
                | '\u{2060}'..='\u{2064}' // Word joiner, invisible math operators
                | '\u{feff}'           // BOM / ZWNBSP
        )
}

#[inline]
fn is_emoji(c: char) -> bool {
    matches!(
        c as u32,
        0x1F000..=0x1FFFF | 0x2600..=0x27BF | 0x2300..=0x23FF | 0x20E3
    )
}

/// A zero-width joiner (`U+200D`) between emoji (ignoring variation selector `U+FE0F`) is part of
/// a normal emoji ligature and should be kept.
fn zwj_joins_emoji(chars: &[char], at: usize) -> bool {
    let mut left = at;
    while left > 0 && chars[left - 1] == '\u{fe0f}' {
        left -= 1;
    }
    let mut right = at + 1;
    while right < chars.len() && chars[right] == '\u{fe0f}' {
        right += 1;
    }
    left > 0 && right < chars.len() && is_emoji(chars[left - 1]) && is_emoji(chars[right])
}

fn mark_regional_flag_tags(chars: &[char]) -> Vec<bool> {
    let mut exempt = vec![false; chars.len()];
    if chars.contains(&'\u{1F3F4}') {
        for flag in FLAG_TAGS {
            let sequence: Vec<char> = std::iter::once('\u{1F3F4}')
                .chain(
                    flag.chars()
                        .map(|c| char::from_u32(0xE0000 + c as u32).unwrap_or(c)),
                )
                .chain(std::iter::once('\u{E007F}'))
                .collect();
            let mut start = 0;
            while start + sequence.len() <= chars.len() {
                if chars[start..start + sequence.len()] == sequence[..] {
                    for slot in exempt.iter_mut().skip(start + 1).take(sequence.len() - 1) {
                        *slot = true;
                    }
                    start += sequence.len();
                } else {
                    start += 1;
                }
            }
        }
    }
    exempt
}

/// Strip Unicode TAG characters (preserving regional flag tags) and bidirectional
/// overrides/isolates from tool outputs while preserving ZWNJ, ZWJ, LRM/RLM, ZWSP, and BOM.
/// Fast-paths clean strings with zero allocations.
pub fn strip_tags_and_bidi_overrides(text: &str) -> Cow<'_, str> {
    if !text.chars().any(is_tag_or_bidi_override) {
        return Cow::Borrowed(text);
    }
    let chars: Vec<char> = text.chars().collect();
    let exempt = mark_regional_flag_tags(&chars);
    let mut out = String::with_capacity(text.len());
    for (index, &c) in chars.iter().enumerate() {
        if !exempt[index] && is_tag_or_bidi_override(c) {
            continue;
        }
        out.push(c);
    }
    Cow::Owned(out)
}

/// Recursively strip Unicode TAG characters and bidi overrides from every `Value::String` leaf
/// in a tool output JSON payload without disturbing ZWNJ/ZWJ/LRM/RLM/ZWSP/BOM.
pub fn strip_tags_and_bidi_overrides_in_json(value: &mut Value) {
    match value {
        Value::String(s) => {
            if let Cow::Owned(cleaned) = strip_tags_and_bidi_overrides(s) {
                *s = cleaned;
            }
        }
        Value::Array(items) => {
            for item in items {
                strip_tags_and_bidi_overrides_in_json(item);
            }
        }
        Value::Object(map) => {
            for (_, v) in map.iter_mut() {
                strip_tags_and_bidi_overrides_in_json(v);
            }
        }
        _ => {}
    }
}

/// Strip invisible Unicode format characters, TAG characters, and bidi controls from untrusted
/// metadata text (MCP descriptions, schema comments, error labels). Preserves ZWNJ, emoji ZWJ,
/// and regional flag tag sequences. Fast-paths clean strings with zero allocations.
pub fn strip_invisible_unicode(text: &str) -> Cow<'_, str> {
    if !text.chars().any(is_invisible_metadata_char) {
        return Cow::Borrowed(text);
    }
    let chars: Vec<char> = text.chars().collect();
    let exempt = mark_regional_flag_tags(&chars);
    let mut out = String::with_capacity(text.len());
    for (index, &c) in chars.iter().enumerate() {
        if !exempt[index]
            && is_invisible_metadata_char(c)
            && !(c == '\u{200d}' && zwj_joins_emoji(&chars, index))
        {
            continue;
        }
        out.push(c);
    }
    Cow::Owned(out)
}

/// Recursively strip invisible Unicode from every `Value::String` leaf in a JSON metadata payload.
pub fn strip_invisible_unicode_in_json(value: &mut Value) {
    match value {
        Value::String(s) => {
            if let Cow::Owned(cleaned) = strip_invisible_unicode(s) {
                *s = cleaned;
            }
        }
        Value::Array(items) => {
            for item in items {
                strip_invisible_unicode_in_json(item);
            }
        }
        Value::Object(map) => {
            for (_, v) in map.iter_mut() {
                strip_invisible_unicode_in_json(v);
            }
        }
        _ => {}
    }
}

/// Recursively strip invisible Unicode from descriptive metadata fields (`description`, `title`,
/// `$comment`, `examples`) inside an MCP/tool JSON Schema while keeping argument names (property
/// keys), `enum`, `const`, `type`, `required`, and `default` intact so tool calls keep working.
pub fn strip_invisible_unicode_in_tool_schema(schema: &mut Value) {
    match schema {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                match key.as_str() {
                    "description" | "title" | "$comment" => {
                        if let Value::String(s) = value {
                            if let Cow::Owned(cleaned) = strip_invisible_unicode(s) {
                                *s = cleaned;
                            }
                        }
                    }
                    "examples" => {
                        strip_invisible_unicode_in_json(value);
                    }
                    // Preserve exact argument identifiers and server-declared allowed values.
                    "enum" | "const" | "required" | "type" | "pattern" | "format" | "default" => {}
                    _ => strip_invisible_unicode_in_tool_schema(value),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                strip_invisible_unicode_in_tool_schema(item);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn fast_paths_clean_text_and_strips_hidden_tags_and_bidi() {
        assert!(matches!(
            strip_invisible_unicode("hello world"),
            Cow::Borrowed("hello world")
        ));
        let hidden = "normal\u{200b}\u{202e}text\u{e0049}\u{e0067}\u{2066}here\u{feff}";
        assert_eq!(strip_invisible_unicode(hidden), "normaltexthere");
    }

    #[test]
    fn preserves_emoji_zwj_and_regional_flag_tags() {
        let family = "team \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
        assert_eq!(strip_invisible_unicode(family), family);

        let scotland = "flag \u{1F3F4}\u{E0067}\u{E0062}\u{E0073}\u{E0063}\u{E0074}\u{E007F} ok";
        assert_eq!(strip_invisible_unicode(scotland), scotland);

        // Standalone ZWJ outside emoji is still stripped.
        let spoof = "a\u{200D}b";
        assert_eq!(strip_invisible_unicode(spoof), "ab");
    }

    #[test]
    fn cleans_schema_descriptions_without_altering_keys_or_enum_values() {
        let mut schema = json!({
            "type": "object",
            "title": "My\u{202e}Tool",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search query\u{200b}\u{e0041} info",
                    "enum": ["exact\u{200b}val", "other"]
                }
            },
            "required": ["query"]
        });
        strip_invisible_unicode_in_tool_schema(&mut schema);
        assert_eq!(schema["title"], "MyTool");
        assert_eq!(
            schema["properties"]["query"]["description"],
            "Search query info"
        );
        assert_eq!(schema["properties"]["query"]["enum"][0], "exact\u{200b}val");
    }

    #[test]
    fn tool_output_sanitizer_strips_tags_and_bidi_overrides_but_preserves_script_and_file_markers()
    {
        // ZWNJ (Persian), RLM, ZWSP, LRM, BOM, and emoji ZWJ must survive intact in tool outputs.
        let text =
            "\u{feff}می\u{200c}خواهم rtl\u{200f}mark zw\u{200b}sp \u{1F468}\u{200D}\u{1F469}";
        assert_eq!(strip_tags_and_bidi_overrides(text), text);

        // TAG prompt-injection payloads and bidi overrides/isolates are stripped.
        let hostile = "می\u{200c}خواهم\u{e0049}\u{e0067}\u{202e}spoof\u{2066}!";
        assert_eq!(
            strip_tags_and_bidi_overrides(hostile),
            "می\u{200c}خواهمspoof!"
        );

        // Regional flag tag sequences are still preserved.
        let wales = "flag \u{1F3F4}\u{E0067}\u{E0062}\u{E0077}\u{E006C}\u{E0073}\u{E007F}";
        assert_eq!(strip_tags_and_bidi_overrides(wales), wales);

        // ZWNJ is also preserved even in metadata sanitization.
        assert_eq!(
            strip_invisible_unicode("می\u{200c}خواهم"),
            "می\u{200c}خواهم"
        );
    }
}
