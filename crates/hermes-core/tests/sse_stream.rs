use hermes_core::sse::{SseDecoder, SseError};

#[test]
fn decodes_utf8_split_across_network_chunks_and_multiple_events() {
    let wire = "data: Привет\r\n\r\ndata: [DONE]\n\n".as_bytes();
    let split = wire.iter().position(|byte| *byte == 0xd0).unwrap() + 1;
    let mut decoder = SseDecoder::new();
    assert!(decoder.push(&wire[..split]).unwrap().is_empty());
    assert_eq!(decoder.push(&wire[split..]).unwrap(), ["Привет", "[DONE]"]);
    assert_eq!(decoder.finish().unwrap(), Vec::<String>::new());
}

#[test]
fn joins_data_lines_and_ignores_comments_and_other_fields() {
    let mut decoder = SseDecoder::new();
    let input = b": keepalive\nevent: message\ndata: first\ndata: second\n\n";
    assert_eq!(decoder.push(input).unwrap(), ["first\nsecond"]);
}

#[test]
fn rejects_incomplete_event_at_end_of_stream() {
    let mut decoder = SseDecoder::new();
    assert!(decoder.push(b"data: partial").unwrap().is_empty());
    assert_eq!(decoder.finish(), Err(SseError::IncompleteEvent));
}

#[test]
fn rejects_invalid_utf8_in_complete_event() {
    let mut decoder = SseDecoder::new();
    assert_eq!(decoder.push(b"data: \xff\n\n"), Err(SseError::InvalidUtf8));
}

#[test]
fn handles_crlf_split_across_chunks_and_cr_only_lines() {
    let mut decoder = SseDecoder::new();
    assert!(decoder.push(b"data: one\r").unwrap().is_empty());
    assert_eq!(
        decoder.push(b"\n\r\ndata: two\r\r").unwrap(),
        ["one", "two"]
    );
    assert!(decoder.finish().unwrap().is_empty());
}

#[test]
fn emits_empty_data_event_and_ignores_keepalive() {
    let mut decoder = SseDecoder::new();
    assert_eq!(decoder.push(b": ping\n\ndata:\n\n").unwrap(), [""]);
}

#[test]
fn tracks_the_last_event_id_and_retry_across_events_and_chunks() {
    let mut decoder = SseDecoder::new();
    assert_eq!(decoder.last_event_id(), None);
    // A priming event has an id and empty data; the id counts once the event ends.
    assert!(decoder.push(b"id: r0\nretry: 25\n").unwrap().is_empty());
    assert_eq!(decoder.last_event_id(), None);
    assert_eq!(decoder.push(b"data:\n\n").unwrap(), [""]);
    assert_eq!(decoder.last_event_id(), Some("r0"));
    assert_eq!(decoder.retry_ms(), Some(25));
    // An event without an id keeps the previous one; an id with a NUL or a bad retry is ignored.
    assert_eq!(decoder.push(b"data: a\n\n").unwrap(), ["a"]);
    assert_eq!(decoder.last_event_id(), Some("r0"));
    assert_eq!(
        decoder
            .push(b"id: bad\x00id\nretry: 1x\ndata: b\n\n")
            .unwrap(),
        ["b"]
    );
    assert_eq!(decoder.last_event_id(), Some("r0"));
    assert_eq!(decoder.retry_ms(), Some(25));
    assert_eq!(decoder.push(b"id: r7\r\ndata: c\r\n\r\n").unwrap(), ["c"]);
    assert_eq!(decoder.last_event_id(), Some("r7"));
}

#[test]
fn strips_leading_utf8_bom_across_chunk_sizes_and_preserves_inner_bom() {
    let stream = "\u{feff}data: first\n\ndata: \u{feff}second\n\n".as_bytes();
    for chunk_size in [1, 2, 64] {
        let mut decoder = SseDecoder::new();
        let mut out = Vec::new();
        for chunk in stream.chunks(chunk_size) {
            out.extend(decoder.push(chunk).unwrap());
        }
        assert!(decoder.finish().unwrap().is_empty());
        assert_eq!(
            out,
            vec!["first".to_owned(), "\u{feff}second".to_owned()],
            "chunk_size={chunk_size}"
        );
    }

    // Empty first line consumes the stream start; BOM on a later line is not stripped.
    let mut decoder = SseDecoder::new();
    let out = decoder
        .push("\n\u{feff}data: ignored\n\ndata: ok\n\n".as_bytes())
        .unwrap();
    assert_eq!(out, vec!["ok".to_owned()]);
    assert!(decoder.finish().unwrap().is_empty());

    // First line containing only BOM is treated as empty, and the next line parses normally.
    let mut decoder = SseDecoder::new();
    let out = decoder
        .push("\u{feff}\ndata: after-bom\n\n".as_bytes())
        .unwrap();
    assert_eq!(out, vec!["after-bom".to_owned()]);
    assert!(decoder.finish().unwrap().is_empty());
}

#[test]
fn enforces_line_and_event_size_limits_and_resets_between_events() {
    // Exact line limit passes; +1 byte fails immediately without waiting for newline.
    let mut decoder = SseDecoder::with_limits(16, 64);
    // "data: 0123456789" is exactly 16 bytes.
    assert_eq!(
        decoder.push(b"data: 0123456789\n\n").unwrap(),
        vec!["0123456789"]
    );
    assert_eq!(
        decoder.push(b"data: 0123456789a"),
        Err(SseError::EventTooLarge)
    );

    // Exact event payload limit passes across multiple events (counter resets on dispatch).
    let mut decoder = SseDecoder::with_limits(64, 10);
    assert_eq!(
        decoder.push(b"data: 01234\ndata: 5678\n\n").unwrap(),
        vec!["01234\n5678"]
    );
    assert_eq!(
        decoder.push(b"data: abcdefghij\n\n").unwrap(),
        vec!["abcdefghij"]
    );
    // Exceeding event limit by 1 byte across two data lines fails.
    assert_eq!(
        decoder.push(b"data: 01234\ndata: 56789\n\n"),
        Err(SseError::EventTooLarge)
    );

    // Many empty `data:` lines still count newline separators against the event limit.
    let mut decoder = SseDecoder::with_limits(64, 5);
    // 6 empty `data:` lines produce 5 `\n` bytes (exact limit).
    let exact_empty = "data:\n".repeat(6) + "\n";
    assert_eq!(
        decoder.push(exact_empty.as_bytes()).unwrap(),
        vec!["\n\n\n\n\n"]
    );
    // 7 empty `data:` lines produce 6 `\n` bytes (+1 over limit).
    let over_empty = "data:\n".repeat(7) + "\n";
    assert_eq!(
        decoder.push(over_empty.as_bytes()),
        Err(SseError::EventTooLarge)
    );
}
