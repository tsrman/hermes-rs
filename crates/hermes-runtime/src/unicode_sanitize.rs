//! Invisible Unicode and bidirectional control stripping for tool metadata and tool outputs
//! (upstream `#151112`).
//!
//! Removes hidden prompt-injection carriers — Unicode TAG characters (`U+E0000..=U+E007F`),
//! bidirectional overrides/isolates/marks, and zero-width format characters — while preserving
//! legitimate emoji ZWJ sequences (e.g. family/profession emoji) and regional flag tag sequences
//! (England, Scotland, Wales).

use std::borrow::Cow;

use serde_json::Value;

/// The England, Scotland, and Wales flags are the one legitimate use of Unicode TAG characters.
const FLAG_TAGS: [&str; 3] = ["gbeng", "gbsct", "gbwls"];

#[inline]
fn is_invisible_or_bidi(c: char) -> bool {
    matches!(
        c,
        '\u{061c}'                 // Arabic letter mark
            | '\u{180e}'              // Mongolian vowel separator
            | '\u{200b}'..='\u{200f}' // ZWSP, ZWNJ, ZWJ, LRM, RLM
            | '\u{202a}'..='\u{202e}' // Bidi embeddings and overrides (LRE/RLE/PDF/LRO/RLO)
            | '\u{2060}'..='\u{2064}' // Word joiner, invisible math operators
            | '\u{2066}'..='\u{2069}' // Bidi isolates (LRI/RLI/FSI/PDI)
            | '\u{feff}'              // BOM / ZWNBSP
            | '\u{e0000}'..='\u{e007f}' // Unicode TAG block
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

/// Strip invisible Unicode format characters, TAG characters, and bidi controls from `text`.
/// Fast-paths clean strings with zero allocations.
pub fn strip_invisible_unicode(text: &str) -> Cow<'_, str> {
    if !text.chars().any(is_invisible_or_bidi) {
        return Cow::Borrowed(text);
    }
    let chars: Vec<char> = text.chars().collect();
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
    let mut out = String::with_capacity(text.len());
    for (index, &c) in chars.iter().enumerate() {
        if !exempt[index]
            && is_invisible_or_bidi(c)
            && !(c == '\u{200d}' && zwj_joins_emoji(&chars, index))
        {
            continue;
        }
        out.push(c);
    }
    Cow::Owned(out)
}

/// Recursively strip invisible Unicode from every `Value::String` leaf in a JSON payload
/// (tool outputs, MCP resources/prompts, error objects).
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
}
