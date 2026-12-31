//! Answers of the model that end in an unusual way must not cost the work of the whole turn.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::Duration;

use hermes_runtime::providers::{OpenAiProvider, Provider};
use hermes_runtime::stall_guards::IntentAckContinuation;
use hermes_runtime::tool_policy::ToolPolicy;
use hermes_runtime::turn::{
    run_turn, ApprovalDecision, ModelRoute, TurnError, TurnHistory, TurnOptions, TurnOutcome,
};
use serde_json::{json, Value};

fn read_http_json(stream: &mut std::net::TcpStream) -> Value {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut content_length: Option<usize> = None;
    let mut header_end: Option<usize> = None;
    loop {
        let n = stream.read(&mut chunk).unwrap();
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if header_end.is_none() {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = Some(pos + 4);
                let headers = String::from_utf8_lossy(&buf[..pos]);
                for line in headers.lines() {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            content_length = v.trim().parse().ok();
                        }
                    }
                }
            }
        }
        if let (Some(he), Some(cl)) = (header_end, content_length) {
            if buf.len() >= he + cl {
                return serde_json::from_slice(&buf[he..he + cl]).unwrap();
            }
        }
    }
    panic!("incomplete HTTP request");
}

/// One streamed answer: its text, the tool calls and the finish reason.
fn answer(text: &str, calls: Value, reason: &str) -> String {
    let delta = json!({"choices": [{"index": 0, "delta": {"content": text, "tool_calls": calls}}]});
    let end = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": reason}]});
    format!("data: {delta}\n\ndata: {end}\n\ndata: [DONE]\n\n")
}

fn read_note(arguments: &str) -> Value {
    json!([{"index": 0, "id": "call_1", "type": "function",
        "function": {"name": "read_file", "arguments": arguments}}])
}

/// Run a turn against these answers; gives its result and the messages of every request.
async fn run(answers: Vec<String>) -> (Result<String, TurnError>, Vec<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let mut seen = Vec::new();
        for body in answers {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let request = read_http_json(&mut stream);
            seen.push(request["messages"].as_array().unwrap().clone());
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close";
            write!(
                stream,
                "{head}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        seen
    });
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("note.txt"), "card 118\n").unwrap();
    let provider = OpenAiProvider::new(&format!("http://{addr}/v1"), "k", Duration::from_secs(5))
        .unwrap()
        .with_max_attempts(1);
    let route = ModelRoute {
        provider: Provider::OpenAi(provider),
        provider_name: "custom",
        model: "test-model".to_owned(),
    };
    let policy = ToolPolicy::default();
    let ack = IntentAckContinuation::default();
    let options = TurnOptions {
        mcp: None,
        web: None,
        browser: None,
        memory: None,
        vision: None,
        vision_route: None,
        image_gen: None,
        tts: None,
        stt: None,
        x_search: None,
        root: dir.path(),
        profile: None,
        session_id: None,
        single_query: true,
        max_turns: 12,
        approval_timeout_secs: None,
        terminal_approval_timeout_secs: None,
        terminal_local: false,
        compression: None,
        summarizer: None,
        compaction_guard: None,
        unfinished: None,
        keep_phone_numbers: false,
        stall_guards: true,
        intent_ack_continuation: &ack,
        terminal_env: None,
        clarify_timeout_secs: 0,
        tools: &policy,
        journal: None,
        delegation: None,
        system_prompt_override: None,
        ephemeral_system_prompt: None,
        child: None,
        delegate_depth: 0,
        cancel_flag: None,
        steer_queue: None,
        user_queue: None,
        prefill: None,
        state_scope: None,
        approval_policy: None,
        image_input_mode_text: false,
        user_images: &[],
    };

    let outcome = run_turn(
        &route,
        &[],
        "read note.txt",
        options,
        TurnHistory::default(),
        |_| {},
        |_| async { ApprovalDecision::Approved },
    )
    .await;
    let result = outcome.map(|outcome| match outcome {
        TurnOutcome::Completed(done) => done.final_response().to_owned(),
        _ => panic!("expected Completed"),
    });
    (result, server.join().unwrap())
}

fn last(messages: &[Value]) -> (&str, &str) {
    let message = messages.last().unwrap();
    (
        message["role"].as_str().unwrap(),
        message["content"].as_str().unwrap(),
    )
}

#[tokio::test]
async fn a_tool_call_cut_at_the_output_limit_is_not_run_and_asked_for_in_pieces() {
    let nameless = json!([{"index": 0, "id": "call_1", "type": "function", "function": {}}]);
    let (result, seen) = run(vec![
        answer("Reading", read_note("{\"path\":\"no"), "length"),
        answer("", nameless, "length"),
        answer("", json!([]), "length"),
        answer("", read_note("{\"path\":\"note.txt\"}"), "tool_calls"),
        answer("The note is about card 118.", json!([]), "stop"),
    ])
    .await;
    assert_eq!(result.unwrap(), "The note is about card 118.");
    let (role, text) = last(&seen[1]);
    assert_eq!(role, "user");
    assert!(
        text.contains("inside the call of read_file after 11 characters"),
        "{text}"
    );
    assert!(text.contains("smaller pieces"), "{text}");
    for messages in &seen[2..4] {
        let (role, text) = last(messages);
        assert_eq!(role, "user");
        assert!(text.contains("before any answer or tool call"), "{text}");
    }
    let (role, text) = last(&seen[4]);
    assert_eq!(role, "tool");
    assert!(text.contains("card 118"), "{text}");
    // The cut call is never sent back: servers refuse broken JSON in it.
    assert!(!json!(seen[4]).to_string().contains("\"tool_calls\":[]"));
}

#[tokio::test]
async fn tool_calls_that_end_with_stop_are_run() {
    let (result, seen) = run(vec![
        answer("", read_note("{\"path\":\"note.txt\"}"), "stop"),
        answer("The note is about card 118.", json!([]), "stop"),
    ])
    .await;
    assert_eq!(result.unwrap(), "The note is about card 118.");
    assert_eq!(last(&seen[1]).0, "tool");
}

#[tokio::test]
async fn an_answer_without_a_use_is_asked_for_again_unchanged() {
    let (result, seen) = run(vec![
        answer("", json!([]), "tool_calls"),
        answer("", json!([]), "error"),
        answer("The note is about card 118.", json!([]), "stop"),
    ])
    .await;
    assert_eq!(result.unwrap(), "The note is about card 118.");
    assert_eq!(seen[0], seen[1]);
    assert_eq!(seen[0], seen[2]);
}

#[tokio::test]
async fn the_turn_fails_with_the_reason_after_four_unusable_answers() {
    let cut = answer("", read_note("{\"path\":\"no"), "length");
    let (result, seen) = run(vec![cut; 4]).await;
    let Err(TurnError::InvalidCompletion(reason)) = result else {
        panic!("expected InvalidCompletion");
    };
    // The broker looks for "output limit".
    assert_eq!(
        reason,
        "the model reached its output limit inside a call of read_file (finish_reason: length)"
    );
    assert_eq!(seen.len(), 4);
}
