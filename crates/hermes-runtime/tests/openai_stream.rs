use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use hermes_runtime::providers::openai::{OpenAiProvider, ProviderError};
use serde_json::json;

fn server(response: String) -> (String, thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let thread = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut bytes = Vec::new();
        let mut buffer = [0; 4096];
        let body_start;
        loop {
            let read = stream.read(&mut buffer).unwrap();
            assert!(read > 0);
            bytes.extend_from_slice(&buffer[..read]);
            if let Some(pos) = bytes.windows(4).position(|v| v == b"\r\n\r\n") {
                body_start = pos + 4;
                break;
            }
        }
        let headers = String::from_utf8_lossy(&bytes[..body_start]);
        let length: usize = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap())
            })
            .unwrap();
        while bytes.len() - body_start < length {
            let read = stream.read(&mut buffer).unwrap();
            assert!(read > 0);
            bytes.extend_from_slice(&buffer[..read]);
        }
        stream.write_all(response.as_bytes()).unwrap();
        String::from_utf8(bytes[body_start..body_start + length].to_vec()).unwrap()
    });
    (format!("http://{address}/v1"), thread)
}

fn ok_response(body: &str) -> String {
    format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
}

#[tokio::test]
async fn retries_server_error_before_streaming() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        for attempt in 0..2 {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = [0; 8192];
            assert!(socket.read(&mut request).unwrap() > 0);
            let response = if attempt == 0 {
                "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
            } else {
                ok_response("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
            };
            socket.write_all(response.as_bytes()).unwrap();
        }
    });
    let provider = OpenAiProvider::new(
        &format!("http://{address}/v1"),
        "fixture",
        Duration::from_secs(5),
    )
    .unwrap();
    let result = provider
        .complete(&json!({"model":"test", "messages":[]}), |_| {})
        .await
        .unwrap();
    assert_eq!(result.content, "ok");
    handle.join().unwrap();
}

#[tokio::test]
async fn times_out_when_provider_stalls_after_a_text_delta() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (release, hold) = mpsc::channel::<()>();
    let handle = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut buffer = [0; 4096];
        assert!(socket.read(&mut buffer).unwrap() > 0);
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n")
            .unwrap();
        let _ = hold.recv_timeout(Duration::from_secs(5));
    });
    let provider = OpenAiProvider::new(
        &format!("http://{address}/v1"),
        "fixture",
        Duration::from_secs(1),
    )
    .unwrap()
    .with_max_attempts(1);
    let mut output = String::new();
    let result = provider
        .complete(&json!({"model":"test", "messages":[]}), |delta| {
            output.push_str(delta)
        })
        .await;
    drop(release);
    handle.join().unwrap();
    assert!(matches!(result, Err(ProviderError::Http(error)) if error.is_timeout()));
    assert_eq!(output, "partial");
}

#[tokio::test]
async fn stops_after_three_server_errors() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        for _ in 0..3 {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0; 8192];
            assert!(socket.read(&mut request).unwrap() > 0);
            socket.write_all(b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        }
    });
    let provider = OpenAiProvider::new(
        &format!("http://{address}/v1"),
        "fixture",
        Duration::from_secs(5),
    )
    .unwrap();
    let result = provider
        .complete(&json!({"model":"test", "messages":[]}), |_| {})
        .await;
    assert!(matches!(result, Err(ProviderError::HttpStatus(503, _))));
    handle.join().unwrap();
}

#[tokio::test]
async fn backoff_can_be_cancelled_without_waiting_for_retry_after() {
    let (base, handle) = server("HTTP/1.1 503 Service Unavailable\r\nRetry-After: 10\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned());
    let provider = OpenAiProvider::new(&base, "fixture", Duration::from_secs(15)).unwrap();
    let request = json!({"model":"test", "messages":[]});
    let result = tokio::time::timeout(
        Duration::from_millis(300),
        provider.complete(&request, |_| {}),
    )
    .await;
    assert!(result.is_err());
    handle.join().unwrap();
}

#[tokio::test]
async fn accumulates_streamed_text_and_fragmented_tool_arguments() {
    let body = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Привет\",\"tool_calls\":[{\"index\":0,\"id\":\"call-1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"a.txt\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let (base, handle) = server(ok_response(body));
    let provider = OpenAiProvider::new(&base, "fixture", Duration::from_secs(5)).unwrap();
    let mut text = String::new();
    let result = provider
        .complete(&json!({"model":"test", "messages":[]}), |delta| {
            text.push_str(delta)
        })
        .await
        .unwrap();
    assert_eq!(text, "Привет");
    assert_eq!(result.content, "Привет");
    assert_eq!(result.finish_reason.as_deref(), Some("tool_calls"));
    assert_eq!(result.tool_calls[0].id, "call-1");
    assert_eq!(result.tool_calls[0].name, "read_file");
    assert_eq!(result.tool_calls[0].arguments, "{\"path\":\"a.txt\"}");
    let request: serde_json::Value = serde_json::from_str(&handle.join().unwrap()).unwrap();
    assert_eq!(request["stream"], true);
    assert_eq!(request["model"], "test");
}

#[tokio::test]
async fn reports_rate_limit_status() {
    let (base, handle) = server(
        "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            .to_owned(),
    );
    let provider = OpenAiProvider::new(&base, "fixture", Duration::from_secs(5))
        .unwrap()
        .with_max_attempts(1);
    let result = provider
        .complete(&json!({"model":"test", "messages":[]}), |_| {})
        .await;
    assert!(matches!(result, Err(ProviderError::HttpStatus(429, _))));
    handle.join().unwrap();
}

#[tokio::test]
async fn retries_a_rate_limit_in_any_words() {
    let refusals = [
        r#"{"error":{"code":"rate_limit_exceeded","message":"Rate limit exceeded"}}"#,
        r#"{"error":{"type":"upstream_error","code":429,"message":"upstream busy"}}"#,
        "<html>Slow down</html>",
        "",
    ];
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        for attempt in 0..=refusals.len() {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0; 8192];
            assert!(socket.read(&mut request).unwrap() > 0);
            let response = if let Some(body) = refusals.get(attempt) {
                format!("HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
            } else {
                ok_response("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
            };
            socket.write_all(response.as_bytes()).unwrap();
        }
    });
    let provider = OpenAiProvider::new(
        &format!("http://{address}/v1"),
        "fixture",
        Duration::from_secs(5),
    )
    .unwrap()
    .with_max_attempts(5);
    let result = provider
        .complete(&json!({"model":"test", "messages":[]}), |_| {})
        .await
        .unwrap();
    assert_eq!(result.content, "ok");
    handle.join().unwrap();
}

#[tokio::test]
async fn retries_usage_window_with_reset_header() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        for attempt in 0..2 {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0; 8192];
            assert!(socket.read(&mut request).unwrap() > 0);
            let response = if attempt == 0 {
                let body =
                    r#"{"error":{"code":"usage_limit_reached","message":"Daily quota exceeded"}}"#;
                format!("HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
            } else {
                ok_response("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
            };
            socket.write_all(response.as_bytes()).unwrap();
        }
    });
    let provider = OpenAiProvider::new(
        &format!("http://{address}/v1"),
        "fixture",
        Duration::from_secs(5),
    )
    .unwrap();
    let result = provider
        .complete(&json!({"model":"test", "messages":[]}), |_| {})
        .await
        .unwrap();
    assert_eq!(result.content, "ok");
    handle.join().unwrap();
}

#[tokio::test]
async fn does_not_retry_exhausted_quota_even_with_retry_after() {
    let body = r#"{"error":{"code":"insufficient_quota","message":"Rate limit exceeded"}}"#;
    let response = format!("HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    let (base, handle) = server(response);
    let provider = OpenAiProvider::new(&base, "fixture", Duration::from_secs(5)).unwrap();
    let result = provider
        .complete(&json!({"model":"test", "messages":[]}), |_| {})
        .await;
    assert!(matches!(result, Err(ProviderError::HttpStatus(429, _))));
    handle.join().unwrap();
}

#[tokio::test]
async fn does_not_retry_daily_quota_wall() {
    let body = r#"{"error":{"message":"Daily quota exceeded; rate limit reached"}}"#;
    let response = format!(
        "HTTP/1.1 429 Too Many Requests\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let (base, handle) = server(response);
    let provider = OpenAiProvider::new(&base, "fixture", Duration::from_secs(5)).unwrap();
    let result = provider
        .complete(&json!({"model":"test", "messages":[]}), |_| {})
        .await;
    assert!(matches!(result, Err(ProviderError::HttpStatus(429, _))));
    handle.join().unwrap();
}

#[tokio::test]
async fn does_not_retry_invalid_request() {
    let (base, handle) = server(
        "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
    );
    let provider = OpenAiProvider::new(&base, "fixture", Duration::from_secs(5)).unwrap();
    let result = provider
        .complete(&json!({"model":"test", "messages":[]}), |_| {})
        .await;
    assert!(matches!(result, Err(ProviderError::HttpStatus(400, _))));
    handle.join().unwrap();
}

#[tokio::test]
async fn rejects_stream_without_done_marker() {
    let body = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n";
    let (base, handle) = server(ok_response(body));
    let provider = OpenAiProvider::new(&base, "fixture", Duration::from_secs(5)).unwrap();
    let result = provider
        .complete(&json!({"model":"test", "messages":[]}), |_| {})
        .await;
    assert!(matches!(result, Err(ProviderError::IncompleteStream)));
    handle.join().unwrap();
}

#[tokio::test]
async fn rejects_done_without_finish_reason() {
    let body = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\ndata: [DONE]\n\n";
    let (base, handle) = server(ok_response(body));
    let provider = OpenAiProvider::new(&base, "fixture", Duration::from_secs(5)).unwrap();
    let result = provider
        .complete(&json!({"model":"test", "messages":[]}), |_| {})
        .await;
    assert!(matches!(result, Err(ProviderError::IncompleteStream)));
    handle.join().unwrap();
}

#[tokio::test]
async fn assembles_interleaved_tool_calls_in_index_order() {
    let body = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"b\",\"function\":{\"name\":\"second\",\"arguments\":\"{\"}},{\"index\":0,\"id\":\"a\",\"function\":{\"name\":\"first\",\"arguments\":\"{\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"}\"}},{\"index\":1,\"function\":{\"arguments\":\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let (base, handle) = server(ok_response(body));
    let provider = OpenAiProvider::new(&base, "fixture", Duration::from_secs(5)).unwrap();
    let completion = provider
        .complete(&json!({"model":"test", "messages":[]}), |_| {})
        .await
        .unwrap();
    assert_eq!(completion.tool_calls.len(), 2);
    assert_eq!(completion.tool_calls[0].id, "a");
    assert_eq!(completion.tool_calls[0].name, "first");
    assert_eq!(completion.tool_calls[0].arguments, "{}");
    assert_eq!(completion.tool_calls[1].id, "b");
    assert_eq!(completion.tool_calls[1].name, "second");
    assert_eq!(completion.tool_calls[1].arguments, "{}");
    handle.join().unwrap();
}

#[tokio::test]
async fn asks_for_usage_and_reads_a_chunk_without_choices() {
    let body = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":7}}\n\n",
        "data: [DONE]\n\n"
    );
    let (base, handle) = server(ok_response(body));
    let provider = OpenAiProvider::new(&base, "fixture", Duration::from_secs(5)).unwrap();
    let result = provider
        .complete(&json!({"model":"test", "messages":[]}), |_| {})
        .await
        .unwrap();
    let usage = result.usage.unwrap();
    assert_eq!((usage.input_tokens, usage.output_tokens), (120, 7));
    let request: serde_json::Value = serde_json::from_str(&handle.join().unwrap()).unwrap();
    assert_eq!(request["stream_options"]["include_usage"], true);
}

fn read_http_request(stream: &mut std::net::TcpStream) {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    let body_start;
    loop {
        let read = stream.read(&mut buffer).unwrap();
        assert!(read > 0);
        bytes.extend_from_slice(&buffer[..read]);
        if let Some(pos) = bytes.windows(4).position(|v| v == b"\r\n\r\n") {
            body_start = pos + 4;
            break;
        }
    }
    let headers = String::from_utf8_lossy(&bytes[..body_start]);
    let length: usize = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().unwrap_or(0))
        })
        .unwrap_or(0);
    while bytes.len() - body_start < length {
        let read = stream.read(&mut buffer).unwrap();
        assert!(read > 0);
        bytes.extend_from_slice(&buffer[..read]);
    }
}

#[tokio::test]
async fn active_stream_longer_than_read_timeout_completes_without_body_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_http_request(&mut stream);
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        stream.flush().unwrap();
        let chunks = [
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"one \"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"two \"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"three \"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"four \"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"five\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        ];
        // 5 chunks * 120ms = 600ms total wall-clock (> 300ms per-read timeout),
        // proving active streams are never killed mid-body by a total request timeout.
        for chunk in chunks {
            thread::sleep(Duration::from_millis(120));
            let frame = format!("{:x}\r\n{}\r\n", chunk.len(), chunk);
            stream.write_all(frame.as_bytes()).unwrap();
            stream.flush().unwrap();
        }
        stream.write_all(b"0\r\n\r\n").unwrap();
        stream.flush().unwrap();
    });

    let base = format!("http://{address}/v1");
    let provider = OpenAiProvider::new(&base, "fixture", Duration::from_millis(300))
        .unwrap()
        .with_max_attempts(1);
    let completion = provider
        .complete(&json!({"model":"test", "messages":[]}), |_| {})
        .await
        .expect("active stream exceeding total timeout should complete with read_timeout");
    assert_eq!(completion.content, "one two three four five");
    handle.join().unwrap();
}

#[tokio::test]
async fn stalled_stream_still_times_out_after_read_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_http_request(&mut stream);
        let first = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"start\"},\"finish_reason\":null}]}\n\n";
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n",
            first.len(),
            first
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.flush();
        thread::sleep(Duration::from_millis(800));
    });

    let base = format!("http://{address}/v1");
    let provider = OpenAiProvider::new(&base, "fixture", Duration::from_millis(200))
        .unwrap()
        .with_max_attempts(1);
    let err = provider
        .complete(&json!({"model":"test", "messages":[]}), |_| {})
        .await
        .expect_err("stalled stream must time out");
    match err {
        ProviderError::Http(http_err) => {
            assert!(
                http_err.is_timeout(),
                "expected timeout error, got: {http_err:?}"
            );
        }
        other => panic!("expected ProviderError::Http timeout, got: {other:?}"),
    }
    handle.join().unwrap();
}

#[tokio::test]
async fn emits_reasoning_variants_and_tool_call_streaming_progress() {
    use hermes_runtime::providers::StreamDelta;

    let big_arg = "x".repeat(600);
    let body = format!(
        concat!(
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"thinking\":\"step one \"}},\"finish_reason\":null}}]}}\n\n",
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"reasoning_details\":[{{\"text\":\"step two\"}}]}},\"finish_reason\":null}}]}}\n\n",
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{{\"name\":\"write_file\",\"arguments\":\"{{\\\"content\\\":\\\"\"}}}}]}},\"finish_reason\":null}}]}}\n\n",
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"function\":{{\"arguments\":\"{}\"}}}}]}},\"finish_reason\":null}}]}}\n\n",
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"function\":{{\"arguments\":\"\\\"}}\"}}}}]}},\"finish_reason\":\"tool_calls\"}}]}}\n\n",
            "data: [DONE]\n\n"
        ),
        big_arg
    );
    let (base, handle) = server(ok_response(&body));
    let provider = OpenAiProvider::new(&base, "fixture", Duration::from_secs(5)).unwrap();
    let mut thoughts = String::new();
    let mut tool_progress: Vec<(String, usize)> = Vec::new();
    let completion = provider
        .complete_stream(
            &json!({"model":"test", "messages":[]}),
            |delta| match delta {
                StreamDelta::Text(_) => {}
                StreamDelta::Reasoning(t) => thoughts.push_str(t),
                StreamDelta::ToolCallProgress { name, args_bytes } => {
                    tool_progress.push((name.to_owned(), args_bytes));
                }
            },
        )
        .await
        .unwrap();
    assert_eq!(thoughts, "step one step two");
    assert_eq!(completion.tool_calls.len(), 1);
    assert_eq!(completion.tool_calls[0].name, "write_file");
    assert!(
        tool_progress.len() >= 2,
        "expected initial + argument growth progress deltas, got: {tool_progress:?}"
    );
    assert_eq!(tool_progress[0].0, "write_file");
    assert!(
        tool_progress.last().unwrap().1 >= 600,
        "expected growing args_bytes: {tool_progress:?}"
    );
    handle.join().unwrap();
}

fn read_http_body(stream: &mut std::net::TcpStream) -> serde_json::Value {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 1024];
    let body_start = loop {
        let read = stream.read(&mut buffer).unwrap();
        assert!(read > 0);
        bytes.extend_from_slice(&buffer[..read]);
        if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = std::str::from_utf8(&bytes[..body_start]).unwrap();
    let length: usize = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().unwrap_or(0))
        })
        .unwrap_or(0);
    while bytes.len() - body_start < length {
        let read = stream.read(&mut buffer).unwrap();
        assert!(read > 0);
        bytes.extend_from_slice(&buffer[..read]);
    }
    serde_json::from_slice(&bytes[body_start..body_start + length]).unwrap()
}

#[tokio::test]
async fn clamps_vllm_400_reasoning_effort_and_remembers_for_next_request() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        // Request 1: receives `max`, rejects with vLLM structured `supported` list.
        let (mut s1, _) = listener.accept().unwrap();
        let req1 = read_http_body(&mut s1);
        assert_eq!(req1["reasoning_effort"], "max");
        let err_body = r#"{"error":{"message":"reasoning_effort: 'max' is not supported","type":"invalid_request_error","param":"reasoning_effort","code":"unsupported_value","supported":["none","minimal","low","high","xhigh"]}}"#;
        let resp1 = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            err_body.len(),
            err_body
        );
        s1.write_all(resp1.as_bytes()).unwrap();

        // Request 2 (automatic retry): receives clamped `xhigh`, succeeds.
        let (mut s2, _) = listener.accept().unwrap();
        let req2 = read_http_body(&mut s2);
        assert_eq!(req2["reasoning_effort"], "xhigh");
        let ok1 = ok_response(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"clamped ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        );
        s2.write_all(ok1.as_bytes()).unwrap();

        // Request 3 (subsequent turn asking for `medium`): pre-clamped to `low` without another 400!
        let (mut s3, _) = listener.accept().unwrap();
        let req3 = read_http_body(&mut s3);
        assert_eq!(req3["reasoning_effort"], "low");
        let ok2 = ok_response(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"remembered ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        );
        s3.write_all(ok2.as_bytes()).unwrap();
    });

    let base = format!("http://{address}/v1");
    let provider = OpenAiProvider::new(&base, "fixture", Duration::from_secs(5))
        .unwrap()
        .with_max_attempts(1);
    let r1 = provider
        .complete(
            &json!({"model": "local-vllm", "messages": [], "reasoning_effort": "max"}),
            |_| {},
        )
        .await
        .unwrap();
    assert_eq!(r1.content, "clamped ok");
    let r2 = provider
        .complete(
            &json!({"model": "local-vllm", "messages": [], "reasoning_effort": "medium"}),
            |_| {},
        )
        .await
        .unwrap();
    assert_eq!(r2.content, "remembered ok");
    handle.join().unwrap();
}

#[tokio::test]
async fn drops_reasoning_effort_when_clamped_level_is_also_rejected() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        // Request 1: `max` -> 400 listing `low`, `high`.
        let (mut s1, _) = listener.accept().unwrap();
        let req1 = read_http_body(&mut s1);
        assert_eq!(req1["reasoning_effort"], "max");
        let err1 = r#"{"error":{"message":"reasoning_effort invalid; supported levels: low, high","param":"reasoning_effort"}}"#;
        s1.write_all(
            format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                err1.len(),
                err1
            )
            .as_bytes(),
        )
        .unwrap();

        // Request 2: retries with `high`, server STILL rejects reasoning_effort.
        let (mut s2, _) = listener.accept().unwrap();
        let req2 = read_http_body(&mut s2);
        assert_eq!(req2["reasoning_effort"], "high");
        let err2 = r#"{"error":{"message":"reasoning_effort not supported by model","param":"reasoning_effort"}}"#;
        s2.write_all(
            format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                err2.len(),
                err2
            )
            .as_bytes(),
        )
        .unwrap();

        // Request 3: retries with `reasoning_effort` dropped completely and succeeds.
        let (mut s3, _) = listener.accept().unwrap();
        let req3 = read_http_body(&mut s3);
        assert!(req3.get("reasoning_effort").is_none());
        let ok = ok_response(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"dropped ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        );
        s3.write_all(ok.as_bytes()).unwrap();
    });

    let base = format!("http://{address}/v1");
    let provider = OpenAiProvider::new(&base, "fixture", Duration::from_secs(5))
        .unwrap()
        .with_max_attempts(1);
    let res = provider
        .complete(
            &json!({"model": "local-vllm", "messages": [], "reasoning_effort": "max"}),
            |_| {},
        )
        .await
        .unwrap();
    assert_eq!(res.content, "dropped ok");
    handle.join().unwrap();
}
