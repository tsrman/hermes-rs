//! `kb_search`, `kb_read` and `kb_save` for `execute_code`: the knowledge bases of Open WebUI.
//!
//! Open WebUI searches with one query at a time, and each answer goes through the model. Here a
//! script asks in several wordings at once, and only the merged passages come back. The work is
//! done by Open WebUI's own read-only tools with the rights of the person, so nothing is visible
//! here that they could not open there.

use std::collections::BTreeMap;

use futures_util::future::join_all;
use serde_json::{json, Value};

use crate::mcp::McpClients;

pub(crate) const SEARCH: &str = "kb_search";
pub(crate) const READ: &str = "kb_read";
pub(crate) const SAVE: &str = "kb_save";
const QUERY_TOOL: &str = "mcp__openwebui__query_knowledge_files";
const GREP_TOOL: &str = "mcp__openwebui__grep_knowledge_files";
const VIEW_TOOL: &str = "mcp__openwebui__view_knowledge_file";
/// Added by `deploy/openwebui/pipe.py`, which copies the file into the workspace.
const SAVE_TOOL: &str = "mcp__openwebui__save_knowledge_file";

const MAX_QUERIES: usize = 8;
const MAX_LIMIT: usize = 30;
/// Passages asked for per query: a little more than shown, so that wordings can agree on some.
const PER_QUERY: usize = 10;
const MAX_PASSAGE_CHARS: usize = 3_000;
const MAX_LINES: usize = 40;
/// Below the size at which an answer of an MCP server is saved to a file instead.
const PAGE_CHARS: usize = 20_000;
const MAX_FILE_CHARS: usize = 1_000_000;
/// The usual constant of reciprocal rank fusion.
const FUSION: f64 = 60.0;

/// The helpers that work with the connected tools.
pub(crate) fn offered<'a>(tools: impl Iterator<Item = &'a str>) -> Vec<&'static str> {
    let tools: Vec<&str> = tools.collect();
    [(SEARCH, QUERY_TOOL), (READ, VIEW_TOOL), (SAVE, SAVE_TOOL)]
        .into_iter()
        .filter(|(_, tool)| tools.contains(tool))
        .map(|(name, _)| name)
        .collect()
}

pub(crate) async fn call(mcp: &McpClients, name: &str, args: &Value) -> Value {
    let answer = match name {
        SEARCH => search(mcp, args).await,
        READ => read(mcp, args).await,
        _ => save(mcp, args).await,
    };
    answer.unwrap_or_else(|error| json!({"status": "error", "error": error}))
}

/// The text of a tool's answer, or what went wrong.
async fn ask(mcp: &McpClients, tool: &str, args: Value) -> Result<String, String> {
    let answer = mcp.call(tool, &args.to_string()).await;
    let answer = match answer {
        Value::String(text) => serde_json::from_str(&text).unwrap_or(Value::String(text)),
        other => other,
    };
    if let Some(error) = answer["error"].as_str() {
        return Err(error.to_owned());
    }
    match &answer["result"] {
        Value::String(text) => Ok(text.clone()),
        Value::Null => Ok(answer.as_str().unwrap_or_default().to_owned()),
        other => Ok(other.to_string()),
    }
}

async fn ask_json(mcp: &McpClients, tool: &str, args: Value) -> Result<Value, String> {
    let text = ask(mcp, tool, args).await?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|_| "the answer of Open WebUI is too long or not readable".to_owned())?;
    match value["error"].as_str() {
        Some(error) => Err(error.to_owned()),
        None => Ok(value),
    }
}

/// A string or a list of strings, without empty and repeated ones.
fn strings(value: &Value) -> Vec<String> {
    let all = match value {
        Value::String(one) => vec![one.as_str()],
        Value::Array(many) => many.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    let mut found: Vec<String> = Vec::new();
    for text in all.into_iter().map(str::trim) {
        if !text.is_empty() && !found.iter().any(|other| other == text) {
            found.push(text.to_owned());
        }
    }
    found
}

fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

struct Passage {
    score: f64,
    queries: usize,
    shown: Value,
}

/// Merge the answers to several queries: what more of them find, and find earlier, comes first.
fn merge(answers: &[Value], limit: usize) -> Vec<Value> {
    let mut passages: BTreeMap<(String, String), Passage> = BTreeMap::new();
    for answer in answers {
        let mut seen = Vec::new();
        for (rank, piece) in answer.as_array().into_iter().flatten().enumerate() {
            let text = piece["content"].as_str().unwrap_or_default().trim();
            if text.is_empty() {
                continue;
            }
            let id = ["file_id", "note_id", "source"]
                .iter()
                .find_map(|key| piece[*key].as_str().filter(|id| !id.is_empty()))
                .unwrap_or_default();
            let key = (id.to_owned(), text.to_owned());
            if seen.contains(&key) {
                continue;
            }
            seen.push(key.clone());
            let passage = passages.entry(key).or_insert_with(|| {
                let mut shown = json!({
                    "source": piece["source"],
                    "text": clip(text, MAX_PASSAGE_CHARS),
                });
                for name in ["file_id", "note_id", "page"] {
                    if !piece[name].is_null() && piece[name] != "" {
                        shown[name] = piece[name].clone();
                    }
                }
                Passage {
                    score: 0.0,
                    queries: 0,
                    shown,
                }
            });
            passage.score += 1.0 / (FUSION + rank as f64 + 1.0);
            passage.queries += 1;
        }
    }
    let mut passages: Vec<Passage> = passages.into_values().collect();
    passages.sort_by(|a, b| b.score.total_cmp(&a.score));
    passages
        .into_iter()
        .take(limit)
        .map(|mut passage| {
            passage.shown["found_by"] = json!(passage.queries);
            passage.shown
        })
        .collect()
}

async fn search(mcp: &McpClients, args: &Value) -> Result<Value, String> {
    let queries = strings(&args["queries"]);
    let exact = strings(&args["exact"]);
    if queries.is_empty() && exact.is_empty() {
        return Err("kb_search needs queries=['...'] or exact=['...']".into());
    }
    if queries.len() + exact.len() > MAX_QUERIES {
        return Err(format!(
            "kb_search takes at most {MAX_QUERIES} queries and exact texts at a time"
        ));
    }
    let limit = args["limit"]
        .as_u64()
        .map_or(PER_QUERY, |limit| limit as usize)
        .clamp(1, MAX_LIMIT);
    let bases = strings(&args["knowledge_ids"]);
    let semantic = join_all(queries.iter().map(|query| {
        let mut args = json!({"query": query, "count": limit.max(PER_QUERY)});
        if !bases.is_empty() {
            args["knowledge_ids"] = json!(bases);
        }
        ask_json(mcp, QUERY_TOOL, args)
    }));
    let literal = join_all(exact.iter().map(|text| {
        ask(
            mcp,
            GREP_TOOL,
            json!({"pattern": text, "case_insensitive": true}),
        )
    }));
    let (semantic, literal) = tokio::join!(semantic, literal);

    let mut problems = Vec::new();
    let mut answers = Vec::new();
    for (query, answer) in queries.iter().zip(semantic) {
        match answer {
            Ok(answer) => answers.push(answer),
            Err(error) => problems.push(format!("{query}: {error}")),
        }
    }
    let mut lines = Vec::new();
    for (text, answer) in exact.iter().zip(literal) {
        // An error is an object, anything else is lines or one that says there are none.
        let refused = |answer: &str| {
            let value: Value = serde_json::from_str(answer).ok()?;
            value["error"].as_str().map(str::to_owned)
        };
        match answer {
            Ok(answer) => match refused(&answer) {
                Some(error) => problems.push(format!("{text}: {error}")),
                None => lines.extend(
                    answer
                        .lines()
                        .filter(|line| !line.starts_with("No matches for"))
                        .map(|line| clip(line, 500)),
                ),
            },
            Err(error) => problems.push(format!("{text}: {error}")),
        }
    }
    if answers.is_empty() && lines.is_empty() && !problems.is_empty() {
        return Err(problems.join("; "));
    }
    let mut result = json!({"status": "ok", "passages": merge(&answers, limit)});
    if !exact.is_empty() {
        result["more_lines"] = json!(lines.len().saturating_sub(MAX_LINES));
        lines.truncate(MAX_LINES);
        result["lines"] = json!(lines);
    }
    if !problems.is_empty() {
        result["problems"] = json!(problems);
    }
    Ok(result)
}

async fn save(mcp: &McpClients, args: &Value) -> Result<Value, String> {
    let id = args["file_id"].as_str().unwrap_or_default().trim();
    if id.is_empty() {
        return Err("kb_save needs the file_id of a passage".into());
    }
    let saved = ask_json(mcp, SAVE_TOOL, json!({"file_id": id})).await?;
    Ok(json!({"status": "ok", "path": saved["path"], "filename": saved["filename"]}))
}

async fn read(mcp: &McpClients, args: &Value) -> Result<Value, String> {
    let id = args["file_id"].as_str().unwrap_or_default().trim();
    if id.is_empty() {
        return Err("kb_read needs the file_id of a passage or of list_knowledge".into());
    }
    let mut text = String::new();
    let (mut offset, mut chars) = (0u64, 0usize);
    let (name, whole) = loop {
        let page = ask_json(
            mcp,
            VIEW_TOOL,
            json!({"file_id": id, "offset": offset, "max_chars": PAGE_CHARS}),
        )
        .await?;
        let part = page["content"].as_str().unwrap_or_default();
        text.push_str(part);
        chars += part.chars().count();
        let next = page["next_offset"].as_u64().filter(|next| *next > offset);
        match next {
            Some(next) if chars < MAX_FILE_CHARS => offset = next,
            next => break (page["filename"].clone(), next.is_none()),
        }
    };
    let mut result = json!({
        "status": "ok", "file_id": id, "filename": name, "chars": chars, "whole": whole,
    });
    let words = strings(&args["find"]);
    if words.is_empty() {
        result["text"] = json!(text);
        return Ok(result);
    }
    let around = args["around"].as_u64().unwrap_or(1).min(10) as usize;
    let limit = args["limit"].as_u64().unwrap_or(10).clamp(1, 50) as usize;
    let (passages, found) = passages_with(&text, &words, around, limit);
    result["found"] = json!(found);
    result["passages"] = json!(passages);
    Ok(result)
}

fn words_of(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(|word| word.to_lowercase().replace('ё', "е"))
}

/// The part of a word that its endings leave alone, roughly: "приказом" is found by "приказ".
/// Numbers and short words stay whole.
fn stem(word: &str) -> &str {
    let letters = word.chars().count();
    let ending = match letters {
        0..=3 => 0,
        4..=5 => 1,
        _ => 2,
    };
    if word.chars().any(|c| c.is_ascii_digit()) {
        return word;
    }
    let end = word.char_indices().nth(letters - ending);
    end.map_or(word, |(end, _)| &word[..end])
}

/// The paragraphs that have the words of `find`, in any form, with `around` paragraphs on each
/// side. The best ones are chosen and given in the order of the document.
fn passages_with(text: &str, find: &[String], around: usize, limit: usize) -> (Vec<Value>, usize) {
    let wanted: Vec<Vec<String>> = find
        .iter()
        .map(|phrase| {
            words_of(phrase)
                .map(|word| stem(&word).to_owned())
                .collect()
        })
        .collect();
    let paragraphs: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let mut hits: Vec<(usize, usize)> = Vec::new();
    for (index, paragraph) in paragraphs.iter().enumerate() {
        let words: Vec<String> = words_of(paragraph).collect();
        let phrases = wanted
            .iter()
            .filter(|phrase| {
                !phrase.is_empty()
                    && phrase
                        .iter()
                        .all(|stem| words.iter().any(|word| word.starts_with(stem.as_str())))
            })
            .count();
        if phrases > 0 {
            hits.push((phrases, index));
        }
    }
    let found = hits.len();
    hits.sort_by_key(|(phrases, index)| (std::cmp::Reverse(*phrases), *index));
    hits.truncate(limit);
    let mut places: Vec<usize> = hits.into_iter().map(|(_, index)| index).collect();
    places.sort_unstable();
    // Neighbours that touch become one passage.
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for place in places {
        let (from, to) = (
            place.saturating_sub(around),
            (place + around + 1).min(paragraphs.len()),
        );
        match ranges.last_mut() {
            Some(last) if from <= last.1 => last.1 = to,
            _ => ranges.push((from, to)),
        }
    }
    let passages = ranges
        .into_iter()
        .map(|(from, to)| {
            json!({"paragraph": from + 1, "text": clip(&paragraphs[from..to].join("\n"), 2 * MAX_PASSAGE_CHARS)})
        })
        .collect();
    (passages, found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn piece(file: &str, text: &str) -> Value {
        json!({"file_id": file, "source": format!("{file}.txt"), "content": text, "distance": 0.5})
    }

    #[test]
    fn passages_that_more_queries_find_come_first_and_once() {
        let first = json!([piece("a", "one"), piece("b", "both"), piece("b", "both")]);
        let second = json!([piece("c", "two"), piece("b", "both")]);
        let merged = merge(&[first, second], 2);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0]["text"], "both");
        assert_eq!(merged[0]["found_by"], 2);
        assert_eq!(merged[0]["file_id"], "b");
        assert_eq!(merged[1]["found_by"], 1);
    }

    #[test]
    fn paragraphs_are_found_by_other_forms_of_the_words() {
        let text = "Введение\n\nОтпуск оформляют приказом директора.\nСрок 14 дней.\n\nСтоловая\nЕщё раздел\nПриказы хранят 75 лет";
        let find = |words: &str, around| passages_with(text, &[words.to_owned()], around, 10);
        let (passages, found) = find("приказ директор", 0);
        assert_eq!(found, 1);
        assert_eq!(passages[0]["text"], "Отпуск оформляют приказом директора.");
        // Neighbours come along, and both places are given in the order of the document.
        let (passages, found) = find("приказ", 1);
        assert_eq!((passages.len(), found), (2, 2));
        assert!(passages[0]["text"].as_str().unwrap().ends_with("14 дней."));
        assert_eq!(find("еще", 0).1, 1);
        assert_eq!(find("15", 0).1, 0);
        assert_eq!(find("…", 0).1, 0);
    }

    #[test]
    fn helpers_are_offered_with_their_tools_only() {
        assert!(offered(["mcp__other__query_knowledge_files"].into_iter()).is_empty());
        assert_eq!(offered([VIEW_TOOL].into_iter()), [READ]);
        assert_eq!(
            offered([SAVE_TOOL, VIEW_TOOL, QUERY_TOOL].into_iter()),
            [SEARCH, READ, SAVE]
        );
    }
}
