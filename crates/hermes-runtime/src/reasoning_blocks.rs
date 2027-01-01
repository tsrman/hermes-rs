//! Reasoning that only its author can read: Claude's signed thinking blocks and the encrypted
//! reasoning items of the Responses API. They go back unchanged, in their place among the text and
//! the calls of the step, and only to the model and the endpoint that wrote them.
//!
//! Claude also refuses a block when anything before it has changed since, so each step remembers a
//! digest of what was before it. After a compression, a new system prompt or other tools, the
//! blocks no longer match and stay behind; the text and the calls of the step go on without them.

use ring::digest::{Context, SHA256};
use serde_json::{json, Value};

/// The field of an assistant message: the origin, then the blocks as the API gave them.
pub(crate) const BLOCKS: &str = "reasoning_blocks";

/// The blocks of one reply, each with the number of other parts of the reply before it.
pub(crate) type Blocks = Vec<(usize, Value)>;

/// Who takes the blocks back.
pub(crate) struct Reader {
    /// The endpoint and the model.
    pub by: String,
    /// The blocks are bound to the conversation before them.
    pub bound: bool,
}

/// Take the blocks that `reader` cannot use out of the request. Returns whether any are left, and
/// the digest to keep with the blocks of the answer.
pub(crate) fn place(request: &mut Value, reader: Option<&Reader>) -> (bool, String) {
    let mut digest = Context::new(&SHA256);
    if reader.is_some() {
        digest.update(request["tools"].to_string().as_bytes());
    }
    let mut any = false;
    for message in request["messages"].as_array_mut().into_iter().flatten() {
        let blocks = message.as_object_mut().and_then(|m| m.remove(BLOCKS));
        let Some(reader) = reader else { continue };
        let before = blocks.is_some().then(|| hex(&digest));
        add(&mut digest, message);
        let Some(blocks) = blocks else { continue };
        let origin = &blocks[0];
        if origin["by"] == reader.by.as_str() && (!reader.bound || origin["after"] == json!(before))
        {
            any = true;
            message[BLOCKS] = blocks;
        }
    }
    let after = hex(&digest);
    (any, after)
}

/// Count in what the API gets of a message. A saved one may hold the same fields in another order.
fn add(digest: &mut Context, message: &Value) {
    let mut part = |value: &Value| {
        digest.update(value.to_string().as_bytes());
        digest.update(b"\n");
    };
    part(&message["role"]);
    part(&message["content"]);
    part(&message["tool_call_id"]);
    for call in message["tool_calls"].as_array().into_iter().flatten() {
        part(&call["id"]);
        part(&call["function"]["name"]);
        part(&call["function"]["arguments"]);
    }
}

/// The value of [`BLOCKS`] for a reply to a request with the digest `after`.
pub(crate) fn sealed(blocks: Blocks, reader: &Reader, after: &str) -> Value {
    let (at, mut blocks): (Vec<usize>, Vec<Value>) = blocks.into_iter().unzip();
    let origin = json!({"type": "origin", "by": reader.by, "after": after, "at": at});
    blocks.insert(0, origin);
    Value::Array(blocks)
}

/// The value of [`BLOCKS`] as it was saved, unless another program wrote it: the reference does not
/// say who the blocks belong to.
pub(crate) fn saved(encoded: &str) -> Option<Value> {
    let blocks: Value = serde_json::from_str(encoded).ok()?;
    (blocks[0]["type"] == "origin" && blocks[1].is_object()).then_some(blocks)
}

/// Put the blocks of `message` back among its other `parts`.
pub(crate) fn weave(message: &serde_json::Map<String, Value>, parts: &mut Vec<Value>) {
    let Some([origin, blocks @ ..]) = message
        .get(BLOCKS)
        .and_then(Value::as_array)
        .map(|b| &b[..])
    else {
        return;
    };
    for (index, block) in blocks.iter().enumerate() {
        let before = origin["at"][index].as_u64().unwrap_or(0) as usize;
        parts.insert((before + index).min(parts.len()), block.clone());
    }
}

/// The readable part of the blocks, which may hold a secret that must not be stored.
pub(crate) fn readable(blocks: &Blocks) -> String {
    let mut text = String::new();
    for (_, block) in blocks {
        text.push_str(block["thinking"].as_str().unwrap_or_default());
        for part in ["summary", "content"] {
            for part in block[part].as_array().into_iter().flatten() {
                text.push_str(part["text"].as_str().unwrap_or_default());
            }
        }
        text.push('\n');
    }
    text
}

fn hex(digest: &Context) -> String {
    let digest = digest.clone().finish();
    digest.as_ref()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reader(by: &str, bound: bool) -> Reader {
        Reader {
            by: by.into(),
            bound,
        }
    }

    /// A conversation in which the second step followed the first.
    fn conversation(author: &Reader) -> Value {
        let mut messages = vec![json!({"role": "user", "content": "go"})];
        for step in ["one", "two"] {
            let mut request = json!({"messages": messages, "tools": []});
            let (_, after) = place(&mut request, Some(author));
            let blocks = vec![(0, json!({"type": "thinking", "thinking": step}))];
            messages.push(json!({"role": "assistant", "content": step,
                                 BLOCKS: sealed(blocks, author, &after)}));
            messages.push(json!({"role": "user", "content": "on"}));
        }
        json!({"messages": messages, "tools": []})
    }

    fn left(mut request: Value, reader: Option<&Reader>) -> Vec<usize> {
        place(&mut request, reader);
        let messages = request["messages"].as_array().unwrap();
        (0..messages.len())
            .filter(|&at| messages[at].get(BLOCKS).is_some())
            .collect()
    }

    #[test]
    fn blocks_go_back_only_to_their_author() {
        let author = reader("a", true);
        let mut request = conversation(&author);
        request["messages"][0] = json!({"content": "go", "role": "user"});
        assert_eq!(left(request.clone(), Some(&author)), [1, 3]);
        assert!(left(request.clone(), Some(&reader("b", true))).is_empty());
        assert!(left(request, None).is_empty());
    }

    #[test]
    fn a_change_leaves_out_the_bound_blocks_after_it() {
        let author = reader("a", true);
        let mut request = conversation(&author);
        request["messages"][2]["content"] = "other".into();
        assert_eq!(left(request.clone(), Some(&author)), [1]);
        request["tools"] = json!([{"name": "new"}]);
        assert!(left(request.clone(), Some(&author)).is_empty());
        // Encrypted items of the Responses API are not bound to the conversation.
        assert_eq!(left(request, Some(&reader("a", false))), [1, 3]);
    }

    #[test]
    fn blocks_return_to_their_places() {
        let blocks = vec![(0, json!("t1")), (2, json!("t2"))];
        let message = json!({BLOCKS: sealed(blocks, &reader("a", true), "x")});
        let mut parts = vec![json!("text"), json!("call1"), json!("call2")];
        weave(message.as_object().unwrap(), &mut parts);
        assert_eq!(json!(parts), json!(["t1", "text", "call1", "t2", "call2"]));
    }

    #[test]
    fn blocks_of_another_program_are_not_used() {
        assert!(saved(r#"[{"type": "reasoning", "encrypted_content": "x"}]"#).is_none());
        assert!(saved("broken").is_none());
    }
}
