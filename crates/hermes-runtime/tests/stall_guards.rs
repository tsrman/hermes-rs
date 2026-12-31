//! Reference corpus replay for `agent.stall_guards` (`compat/create_stall_guards_corpus.py`).

use hermes_runtime::stall_guards::{
    looks_like_degenerate_final, parse_stall_guards, strip_think_blocks, trailing_continue_intent,
    trailing_tool_lead_in, IntentAckContinuation, StallGuardTracker, CONTINUE_INTENT_NUDGE,
};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
struct ObserveCall {
    tool: String,
    args: Value,
    result: String,
    id: String,
    failed: bool,
    notice: Option<String>,
    stub: Option<String>,
    kind: Option<String>,
}

#[derive(Deserialize)]
struct ObserveSequence {
    name: String,
    calls: Vec<ObserveCall>,
}

#[derive(Deserialize)]
struct ContinueCase {
    text: String,
    expected: bool,
}

#[derive(Deserialize)]
struct DegenerateCase {
    text: String,
    user_message: String,
    expected: bool,
}

#[derive(Deserialize)]
struct ConfigCase {
    label: String,
    present: bool,
    value: Value,
    expected: bool,
}

#[derive(Deserialize)]
struct IntentAckCase {
    label: String,
    present: bool,
    value: Value,
    model: String,
    is_responses: bool,
    expected: String,
}

#[derive(Deserialize)]
struct Corpus {
    observe_sequences: Vec<ObserveSequence>,
    continue_intent_cases: Vec<ContinueCase>,
    degenerate_final_cases: Vec<DegenerateCase>,
    config_cases: Vec<ConfigCase>,
    intent_ack_cases: Vec<IntentAckCase>,
}

fn corpus() -> Corpus {
    serde_json::from_str(include_str!("fixtures/stall_guards_cases.json")).unwrap()
}

#[test]
fn observe_call_matches_reference_corpus() {
    let data = corpus();
    assert!(!data.observe_sequences.is_empty());
    for seq in data.observe_sequences {
        let mut tracker = StallGuardTracker::new();
        for (idx, call) in seq.calls.iter().enumerate() {
            let obs =
                tracker.observe_call(&call.tool, &call.args, &call.result, &call.id, call.failed);
            assert_eq!(
                obs.notice, call.notice,
                "seq={} step={} tool={} notice mismatch",
                seq.name, idx, call.tool
            );
            assert_eq!(
                obs.stub, call.stub,
                "seq={} step={} tool={} stub mismatch",
                seq.name, idx, call.tool
            );
            assert_eq!(
                obs.kind.map(str::to_owned),
                call.kind,
                "seq={} step={} tool={} kind mismatch",
                seq.name,
                idx,
                call.tool
            );
        }
    }
}

#[test]
fn trailing_continue_intent_matches_reference_corpus() {
    let data = corpus();
    assert!(!data.continue_intent_cases.is_empty());
    for case in data.continue_intent_cases {
        assert_eq!(
            trailing_continue_intent(&case.text),
            case.expected,
            "text={:?}",
            case.text
        );
    }
}

#[test]
fn looks_like_degenerate_final_matches_reference_corpus() {
    let data = corpus();
    assert!(!data.degenerate_final_cases.is_empty());
    for case in data.degenerate_final_cases {
        assert_eq!(
            looks_like_degenerate_final(&case.text, &case.user_message),
            case.expected,
            "text={:?} user={:?}",
            case.text,
            case.user_message
        );
    }
}

#[test]
fn config_parsing_matches_reference_corpus() {
    let data = corpus();
    assert!(!data.config_cases.is_empty());
    for case in data.config_cases {
        let yaml = if case.present {
            serde_yaml::to_value(serde_json::json!({
                "agent": { "stall_guards": case.value }
            }))
            .unwrap()
        } else {
            serde_yaml::to_value(serde_json::json!({ "agent": {} })).unwrap()
        };
        assert_eq!(
            parse_stall_guards(&yaml),
            case.expected,
            "label={}",
            case.label
        );
    }
    // Missing `agent` section also defaults to true.
    let empty: serde_yaml::Value = serde_yaml::from_str("{}").unwrap();
    assert!(parse_stall_guards(&empty));
}

#[test]
fn think_blocks_are_stripped_before_continue_intent_check() {
    let text = "<think>planning long chain of thought...</think>\nLet me now check the file.";
    assert!(trailing_continue_intent(&strip_think_blocks(text)));
}

#[test]
fn intent_ack_continuation_matches_reference_corpus() {
    let data = corpus();
    assert!(!data.intent_ack_cases.is_empty());
    for case in data.intent_ack_cases {
        let yaml = if case.present {
            serde_yaml::to_value(serde_json::json!({
                "agent": { "intent_ack_continuation": case.value }
            }))
            .unwrap()
        } else {
            serde_yaml::to_value(serde_json::json!({ "agent": {} })).unwrap()
        };
        let mode = IntentAckContinuation::from_config(&yaml);
        assert_eq!(
            mode.resolve(&case.model, case.is_responses),
            case.expected,
            "label={}",
            case.label
        );
    }
}

#[test]
fn trailing_tool_lead_in_detects_multilingual_dangling_colons_and_announcements() {
    // Exact Russian dangling-colon lead-in reported from a real session.
    assert!(trailing_tool_lead_in(
        "Проверю ещё, как старый движок ведёт себя с новой областью и неизвестным типом `datatable` (карточка 118):"
    ));
    assert!(trailing_tool_lead_in("Let me inspect src/parser.rs:"));
    assert!(trailing_tool_lead_in("接下来检查配置文件："));
    assert!(trailing_tool_lead_in("Сейчас проверю файл config.rs."));
    assert!(trailing_tool_lead_in("Посмотрю ещё тесты для парсера..."));
    assert!(trailing_tool_lead_in("Let me check the remaining tests."));
    assert!(trailing_tool_lead_in("I'll verify the schema next."));

    // Negative cases: finished answers, conditionals, questions, code blocks, lists, long text.
    assert!(!trailing_tool_lead_in(
        "Готово! Я проверил старый движок и исправил обработку datatable."
    ));
    assert!(!trailing_tool_lead_in(
        "Если нужно, проверю и другие файлы."
    ));
    assert!(!trailing_tool_lead_in(
        "Let me know if you want me to check the other files."
    ));
    assert!(!trailing_tool_lead_in("Проверить остальные тесты?"));
    assert!(!trailing_tool_lead_in(
        "Вот что удалось найти:\n- баг 1\n- баг 2"
    ));
    assert!(!trailing_tool_lead_in("```rust\nfn main() {}\n```"));
    assert!(!trailing_tool_lead_in("https:"));
    assert!(!trailing_tool_lead_in(&format!("{}:", "a".repeat(420))));
}

#[tokio::test]
async fn run_turn_nudges_on_russian_lead_in_after_tool_work_and_surfaces_length_truncation() {
    use hermes_runtime::providers::{OpenAiProvider, Provider};
    use hermes_runtime::tool_policy::ToolPolicy;
    use hermes_runtime::turn::{
        run_turn, ApprovalDecision, ModelRoute, TurnEvent, TurnHistory, TurnOptions, TurnOutcome,
    };
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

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

    // Scenario 1: tool call -> premature Russian lead-in stop -> automatic CONTINUE_INTENT_NUDGE -> final answer.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_srv = Arc::clone(&seen);
    let server = thread::spawn(move || {
        let replies = [
            json!({
                "id": "cmpl-1",
                "object": "chat.completion",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call_1",
                            "type": "function",
                            "function": {"name": "read_file", "arguments": "{\"path\":\"note.txt\"}"}
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            }),
            json!({
                "id": "cmpl-2",
                "object": "chat.completion",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": "Проверю ещё, как старый движок ведёт себя с новой областью и неизвестным типом `datatable` (карточка 118):"
                    },
                    "finish_reason": "stop"
                }]
            }),
            json!({
                "id": "cmpl-3",
                "object": "chat.completion",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": "Проверил: старый движок пропускает неизвестный тип `datatable`."
                    },
                    "finish_reason": "stop"
                }]
            }),
        ];
        for body in replies {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let req = read_http_json(&mut stream);
            seen_srv.lock().unwrap().push(req);
            let payload = body.to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            stream.write_all(resp.as_bytes()).unwrap();
        }
    });

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("note.txt"), "card 118\n").unwrap();
    let base_url = format!("http://{addr}/v1");
    let provider = OpenAiProvider::new(&base_url, "k", Duration::from_secs(5))
        .unwrap()
        .with_max_attempts(1)
        .with_streaming(false);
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
        max_turns: 6,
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

    let mut saw_truncated = false;
    let outcome = run_turn(
        &route,
        &[],
        "проверь карточку 118",
        options,
        TurnHistory::default(),
        |ev| {
            if matches!(ev, TurnEvent::OutputTruncated) {
                saw_truncated = true;
            }
        },
        |_| async { ApprovalDecision::Approved },
    )
    .await
    .expect("turn succeeds");
    server.join().unwrap();

    assert!(!saw_truncated);
    match outcome {
        TurnOutcome::Completed(done) => {
            assert_eq!(
                done.final_response(),
                "Проверил: старый движок пропускает неизвестный тип `datatable`."
            );
        }
        _ => panic!("expected Completed"),
    }
    {
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let last_user = requests[2]["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(last_user["role"], "user");
        assert_eq!(last_user["content"], CONTINUE_INTENT_NUDGE);
    }

    // Scenario 2: finish_reason == "length" on a normal truncated reply emits TurnEvent::OutputTruncated.
    let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let server2 = thread::spawn(move || {
        let (mut stream, _) = listener2.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let _ = read_http_json(&mut stream);
        let payload = json!({
            "id": "cmpl-len",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "Here is the detailed analysis of every component in the system and how it behaves when"
                },
                "finish_reason": "length"
            }]
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });

    let base_url2 = format!("http://{addr2}/v1");
    let provider2 = OpenAiProvider::new(&base_url2, "k", Duration::from_secs(5))
        .unwrap()
        .with_max_attempts(1)
        .with_streaming(false);
    let route2 = ModelRoute {
        provider: Provider::OpenAi(provider2),
        provider_name: "custom",
        model: "test-model".to_owned(),
    };
    let options2 = TurnOptions {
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
        max_turns: 4,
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
    let mut saw_truncated2 = false;
    let outcome2 = run_turn(
        &route2,
        &[],
        "explain everything",
        options2,
        TurnHistory::default(),
        |ev| {
            if matches!(ev, TurnEvent::OutputTruncated) {
                saw_truncated2 = true;
            }
        },
        |_| async { ApprovalDecision::Approved },
    )
    .await
    .expect("truncated turn succeeds");
    server2.join().unwrap();

    assert!(saw_truncated2, "expected TurnEvent::OutputTruncated");
    match outcome2 {
        TurnOutcome::Completed(done) => {
            assert!(done
                .final_response()
                .starts_with("Here is the detailed analysis"));
        }
        _ => panic!("expected Completed"),
    }
}
