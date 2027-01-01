use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::style::Color;

use super::render::*;
use super::selection::*;
use super::*;

use ratatui::backend::TestBackend;

fn sample_state() -> ReplState {
    let req = chat::prepare(
        None,
        chat::ChatArgs::for_test("http://127.0.0.1:9/v1", "gpt-5.4", "k"),
    )
    .unwrap();
    let mut st = ReplState::new(None, req, true);
    st.session = Some("sess-abcdef123456".into());
    st.record_usage(1200, 350);
    st.feed_entries
        .push(FeedEntry::User("Check Cargo.toml".into()));
    st.feed_entries.push(FeedEntry::Tool {
        name: "read_file".into(),
        detail: Some("Cargo.toml".into()),
        status: ToolStatus::Succeeded,
        summary: Some("22 lines".into()),
        elapsed_ms: Some(18),
    });
    st.feed_entries.push(FeedEntry::Assistant(
        "## Result\nFound **ratatui** in `Cargo.toml`.".into(),
    ));
    st
}

fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

#[test]
fn renders_header_feed_tool_cards_and_composer_in_test_backend() {
    let state = sample_state();
    let mut app = TuiApp::new();
    app.input = "/co".into();
    app.cursor = 3;

    let backend = TestBackend::new(90, 28);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();

    let text = buffer_text(&terminal);
    assert!(text.contains("HERMES"), "header missing HERMES:\n{text}");
    assert!(text.contains("gpt-5.4"), "header missing model:\n{text}");
    assert!(
        text.contains("1.2K/1.1M") && text.contains("[░░░░░░░░░░] 0%"),
        "header missing upstream-style context meter:\n{text}"
    );
    assert!(
        text.contains("read_file · Cargo.toml (22 lines · 18ms)"),
        "missing tool card with detail/status:\n{text}"
    );
    assert!(text.contains("Result"), "missing markdown heading:\n{text}");
    assert!(
        text.contains("Commands (Tab to complete)"),
        "missing slash palette:\n{text}"
    );
    assert!(
        text.contains("/compress"),
        "missing /compress in palette:\n{text}"
    );
}

#[test]
fn status_bar_renders_upstream_context_bar_tiers_thresholds_and_estimates() {
    let mut state = sample_state();
    let app = TuiApp::new();

    // 50% of gpt-5.4 (1.05M) -> 525K/1.1M, [█████░░░░░] 50%, Yellow
    state.record_context(525_000, false);
    state.compressions = 2;
    let mut wide = Terminal::new(TestBackend::new(100, 20)).unwrap();
    wide.draw(|f| render_frame(f, &app, &state)).unwrap();
    let wide_text = buffer_text(&wide);
    assert!(
        wide_text.contains("525K/1.1M")
            && wide_text.contains("[█████░░░░░] 50%")
            && wide_text.contains("🗜 2"),
        "wide header mismatch:\n{wide_text}"
    );
    assert_eq!(context_usage_style(49).fg, Some(Color::Green));
    assert_eq!(context_usage_style(50).fg, Some(Color::Yellow));
    assert_eq!(context_usage_style(80).fg, Some(Color::Yellow));
    assert_eq!(context_usage_style(81).fg, Some(Color::LightRed));
    assert_eq!(context_usage_style(95).fg, Some(Color::Red));

    // Estimated context (~) shown with tilde prefix; medium width omits token ratio but keeps bar.
    state.record_context(840_000, true);
    let mut medium = Terminal::new(TestBackend::new(64, 20)).unwrap();
    medium.draw(|f| render_frame(f, &app, &state)).unwrap();
    let medium_text = buffer_text(&medium);
    assert!(
        medium_text.contains("[████████░░] ~80%"),
        "medium header mismatch:\n{medium_text}"
    );

    // Narrow width keeps compact percentage.
    let mut narrow = Terminal::new(TestBackend::new(44, 20)).unwrap();
    narrow.draw(|f| render_frame(f, &app, &state)).unwrap();
    let narrow_text = buffer_text(&narrow);
    assert!(
        narrow_text.contains("~80%"),
        "narrow header mismatch:\n{narrow_text}"
    );
}

#[test]
fn renders_approval_and_clarify_modals_and_handles_keys() {
    let mut state = sample_state();
    let mut app = TuiApp::new();

    // 1. Approval modal
    let (tx, mut rx) = oneshot::channel();
    let req = ApprovalRequest {
        action: ApprovalAction::RunCommand,
        target: "/tmp/work".into(),
        content: "rm -rf build".into(),
        timeout_secs: 60,
        argv: None,
    };
    open_modal(&mut app, req, tx);
    assert!(app.modal.is_some());

    let backend = TestBackend::new(90, 28);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    let text = buffer_text(&terminal);
    assert!(
        text.contains("Approval Required"),
        "missing approval modal:\n{text}"
    );
    assert!(
        text.contains("rm -rf build"),
        "missing command preview:\n{text}"
    );

    handle_modal_key(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
    );
    assert!(app.modal.is_none());
    assert!(matches!(rx.try_recv(), Ok(ApprovalDecision::Approved)));

    // 2. Clarify modal
    let (tx2, mut rx2) = oneshot::channel();
    let clarify_req = ApprovalRequest {
        action: ApprovalAction::Clarify,
        target: "".into(),
        content: json!([{
            "qid": "q1",
            "question": "Which UI mode?",
            "choices": ["Inline", "TUI"],
            "multi_select": false
        }])
        .to_string(),
        timeout_secs: 60,
        argv: None,
    };
    open_modal(&mut app, clarify_req, tx2);
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    let text2 = buffer_text(&terminal);
    assert!(
        text2.contains("Clarification"),
        "missing clarify modal:\n{text2}"
    );
    assert!(
        text2.contains("Which UI mode?"),
        "missing question:\n{text2}"
    );

    // Press Down -> selects "TUI", then Enter -> submits
    handle_modal_key(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
    );
    handle_modal_key(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
    );
    assert!(app.modal.is_none());
    match rx2.try_recv() {
        Ok(ApprovalDecision::Answered(json_str)) => {
            let parsed: Value = serde_json::from_str(&json_str).unwrap();
            assert_eq!(parsed["answers"]["q1"], "TUI");
            assert_eq!(parsed["outcome"], "submitted");
        }
        _ => panic!("expected ApprovalDecision::Answered"),
    }
}

struct TempDirGuard(std::path::PathBuf);
impl TempDirGuard {
    fn new(label: &str) -> Self {
        let unique = format!(
            "hsr-tui-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let path = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn up_arrow_recalls_persisted_and_submitted_history_without_palette_hijack() {
    let dir = TempDirGuard::new("history");
    let proj_a = dir.path().join("proj-a");
    let proj_b = dir.path().join("proj-b");
    std::fs::create_dir_all(&proj_a).unwrap();
    std::fs::create_dir_all(&proj_b).unwrap();
    let hist_a = crate::ui::project_history_path(Some(dir.path()), Some(&proj_a)).unwrap();
    std::fs::create_dir_all(hist_a.parent().unwrap()).unwrap();
    std::fs::write(
        &hist_a,
        "#V2\nfirst saved prompt\n/model\nsecond saved prompt\n",
    )
    .unwrap();

    let req = chat::prepare(
        Some(dir.path()),
        chat::ChatArgs::for_test("http://127.0.0.1:9/v1", "gpt-5.4", "k"),
    )
    .unwrap();
    let mut state = ReplState::new_in_dir(Some(dir.path()), req, true, proj_a.clone());
    let mut app = TuiApp::new();
    let mut handle = None;
    let mut rx = None;

    // Type draft, then walk up through persisted history (including a /command entry).
    app.input = "draft text".into();
    app.cursor = app.input.len();

    handle_key_event(
        &mut app,
        &mut state,
        Some(dir.path()),
        KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
        &mut handle,
        &mut rx,
    )
    .await;
    assert_eq!(app.input, "second saved prompt");

    // Second Up recalls `/model`; slash palette must stay hidden while browsing history.
    handle_key_event(
        &mut app,
        &mut state,
        Some(dir.path()),
        KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
        &mut handle,
        &mut rx,
    )
    .await;
    assert_eq!(app.input, "/model");
    assert!(app.slash_palette().is_empty());

    // Third Up must still continue walking history instead of moving slash palette!
    handle_key_event(
        &mut app,
        &mut state,
        Some(dir.path()),
        KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
        &mut handle,
        &mut rx,
    )
    .await;
    assert_eq!(app.input, "first saved prompt");

    // Key release events must be ignored.
    let release = KeyEvent {
        code: KeyCode::Down,
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Release,
        state: crossterm::event::KeyEventState::NONE,
    };
    handle_key_event(
        &mut app,
        &mut state,
        Some(dir.path()),
        release,
        &mut handle,
        &mut rx,
    )
    .await;
    assert_eq!(app.input, "first saved prompt");

    // Walking back down restores the original draft.
    for _ in 0..3 {
        handle_key_event(
            &mut app,
            &mut state,
            Some(dir.path()),
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &mut handle,
            &mut rx,
        )
        .await;
    }
    assert_eq!(app.input, "draft text");
    assert!(app.history_pos.is_none());

    // Submitting a new prompt appends it to state.prompt_history and .hsr_history.
    let submitted = handle_key_event(
        &mut app,
        &mut state,
        Some(dir.path()),
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut handle,
        &mut rx,
    )
    .await;
    assert_eq!(submitted, Some(TuiAction::Turn("draft text".into())));
    assert_eq!(
        state.prompt_history.last().map(String::as_str),
        Some("draft text")
    );
    let saved = std::fs::read_to_string(&hist_a).unwrap();
    assert!(saved.contains("draft text"));
    // Another project directory under the same profile must not see proj_a's prompt history.
    let req_b = chat::prepare(
        Some(dir.path()),
        chat::ChatArgs::for_test("http://127.0.0.1:9/v1", "gpt-5.4", "k"),
    )
    .unwrap();
    let state_b = ReplState::new_in_dir(Some(dir.path()), req_b, true, proj_b);
    assert!(
        state_b.prompt_history.is_empty(),
        "proj_b should start with empty prompt history: {:?}",
        state_b.prompt_history
    );
}

#[tokio::test]
async fn sessions_modal_renders_and_navigates_with_keys() {
    let mut state = sample_state();
    let mut app = TuiApp::new();
    app.modal = Some(ActiveModal::SessionPicker {
        sessions: vec![
            SessionSummary {
                id: "sess-newer-2222".into(),
                source: "cli".into(),
                model: Some("gpt-5.4".into()),
                title: Some("Deploy checklist".into()),
                cwd: Some("/tmp/proj-a".into()),
                started_at: 200.0,
                last_activity_at: Some(210.0),
                message_count: 6,
                preview: Some("second session hello".into()),
            },
            SessionSummary {
                id: "sess-older-1111".into(),
                source: "cli".into(),
                model: Some("gpt-5.4".into()),
                title: None,
                cwd: Some("/tmp/proj-a".into()),
                started_at: 100.0,
                last_activity_at: Some(110.0),
                message_count: 2,
                preview: Some("first session hello".into()),
            },
        ],
        cursor: 0,
        scroll: 0,
        show_all: false,
        project_label: "proj-a".into(),
    });

    let backend = TestBackend::new(90, 28);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    let text = buffer_text(&terminal);
    assert!(text.contains("Sessions"), "missing modal title:\n{text}");
    assert!(
        text.contains("Deploy checklist") && text.contains("first session hello"),
        "missing session entries:\n{text}"
    );

    let mut handle = None;
    let mut rx = None;
    handle_key_event(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
        &mut handle,
        &mut rx,
    )
    .await;
    match &app.modal {
        Some(ActiveModal::SessionPicker { cursor, .. }) => assert_eq!(*cursor, 1),
        _ => panic!("expected SessionPicker modal to remain open"),
    }

    handle_key_event(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        &mut handle,
        &mut rx,
    )
    .await;
    assert!(app.modal.is_none());
}

#[test]
fn mouse_wheel_scrolls_conversation_feed_with_clamping_and_modals() {
    let mut state = sample_state();
    for i in 0..30 {
        state
            .feed_entries
            .push(FeedEntry::User(format!("Message line {i}")));
    }
    let mut app = TuiApp::new();
    let mut terminal = Terminal::new(TestBackend::new(90, 20)).unwrap();
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    let max_scroll = app.last_max_scroll.get();
    assert!(
        max_scroll > 10,
        "expected scrollable feed, got {max_scroll}"
    );

    let wheel = |kind| MouseEvent {
        kind,
        column: 10,
        row: 5,
        modifiers: KeyModifiers::NONE,
    };

    // Scroll up moves away from bottom by 3 lines.
    assert!(handle_mouse_event(
        &mut app,
        wheel(MouseEventKind::ScrollUp)
    ));
    assert_eq!(app.scroll_from_bottom, 3);

    // Scrolling past top clamps cleanly at `max_scroll` (no overscroll debt).
    for _ in 0..100 {
        handle_mouse_event(&mut app, wheel(MouseEventKind::ScrollUp));
    }
    assert_eq!(app.scroll_from_bottom, max_scroll);
    assert!(!handle_mouse_event(
        &mut app,
        wheel(MouseEventKind::ScrollUp)
    ));

    // One notch down immediately moves back down by 3 lines.
    assert!(handle_mouse_event(
        &mut app,
        wheel(MouseEventKind::ScrollDown)
    ));
    assert_eq!(app.scroll_from_bottom, max_scroll.saturating_sub(3));

    // Mouse wheel also navigates SessionPicker modal.
    app.modal = Some(ActiveModal::SessionPicker {
        sessions: vec![
            SessionSummary {
                id: "s1".into(),
                source: "cli".into(),
                model: None,
                title: Some("One".into()),
                cwd: None,
                started_at: 2.0,
                last_activity_at: Some(2.0),
                message_count: 1,
                preview: None,
            },
            SessionSummary {
                id: "s2".into(),
                source: "cli".into(),
                model: None,
                title: Some("Two".into()),
                cwd: None,
                started_at: 1.0,
                last_activity_at: Some(1.0),
                message_count: 1,
                preview: None,
            },
        ],
        cursor: 0,
        scroll: 0,
        show_all: false,
        project_label: "proj-a".into(),
    });
    assert!(handle_mouse_event(
        &mut app,
        wheel(MouseEventKind::ScrollDown)
    ));
    assert!(matches!(
        app.modal,
        Some(ActiveModal::SessionPicker { cursor: 1, .. })
    ));
    assert!(handle_mouse_event(
        &mut app,
        wheel(MouseEventKind::ScrollUp)
    ));
    assert!(matches!(
        app.modal,
        Some(ActiveModal::SessionPicker { cursor: 0, .. })
    ));
}

#[tokio::test]
async fn multiline_composer_renders_wrapped_lines_pasted_newlines_and_scrolls_to_cursor() {
    let mut state = sample_state();
    let mut app = TuiApp::new();
    let mut terminal = Terminal::new(TestBackend::new(40, 24)).unwrap();

    // 1. Long single line without `\n` wraps across multiple visible composer lines.
    let long_line = "AlphaBetaGammaDeltaEpsilonZetaEtaThetaIotaKappaLambdaMuNuXi";
    app.insert_pasted(long_line);
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    let rendered = buffer_text(&terminal);
    assert!(
        rendered.contains("AlphaBeta") && rendered.contains("LambdaMuNuXi"),
        "wrapped multiline input was clipped:\n{rendered}"
    );

    // 2. Pasting CRLF / CR text normalizes to `\n` and renders every line visibly.
    app.input.clear();
    app.cursor = 0;
    app.insert_pasted("FirstLine\r\nSecondLine\rThirdLine");
    assert_eq!(app.input, "FirstLine\nSecondLine\nThirdLine");
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    let rendered_paste = buffer_text(&terminal);
    assert!(
        rendered_paste.contains("FirstLine")
            && rendered_paste.contains("SecondLine")
            && rendered_paste.contains("ThirdLine"),
        "pasted multiline lines missing:\n{rendered_paste}"
    );

    // 3. Trailing newline (e.g. after Alt+Enter / Ctrl+J) expands box immediately and moves cursor to row + 1.
    app.input = "LineOne\n".into();
    app.cursor = app.input.len();
    let layout = wrap_composer_lines(&app.input, app.cursor, None, 38);
    assert_eq!(layout.lines.len(), 2);
    assert_eq!((layout.cursor_row, layout.cursor_col), (1, 0));

    // 4. Input taller than max composer rows scrolls down so the active last line stays visible.
    app.input = (1..=12)
        .map(|i| format!("RowNumber{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.cursor = app.input.len();
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    let rendered_tall = buffer_text(&terminal);
    assert!(
        rendered_tall.contains("RowNumber12"),
        "composer failed to scroll to keep last line visible:\n{rendered_tall}"
    );

    // 5. Up/Down inside multiline input moves between lines before touching history.
    let mut handle = None;
    let mut rx = None;
    app.input = "LineA\nLineB".into();
    app.cursor = app.input.len();
    handle_key_event(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
        &mut handle,
        &mut rx,
    )
    .await;
    assert_eq!(app.cursor, 5); // end of "LineA"
    handle_key_event(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
        &mut handle,
        &mut rx,
    )
    .await;
    assert_eq!(app.cursor, app.input.len());
}

#[tokio::test]
async fn slash_palette_enter_executes_highlighted_command_and_tool_cards_show_status() {
    let mut state = sample_state();
    let mut app = TuiApp::new();
    let mut handle = None;
    let mut rx = None;

    // Typing `/se` matches `/sessions` uniquely; pressing Enter executes `/sessions`
    // instead of failing with "Unknown command /se".
    app.input = "/se".into();
    app.cursor = 3;
    handle_key_event(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut handle,
        &mut rx,
    )
    .await;
    assert!(app.input.is_empty());
    assert!(
        !state.feed_entries.iter().any(
            |e| matches!(e, FeedEntry::Notice { text, .. } if text.contains("Unknown command"))
        ),
        "palette Enter should execute highlighted /sessions, not report Unknown command"
    );
    assert!(
        state.feed_entries.iter().any(
            |e| matches!(e, FeedEntry::Notice { text, .. } if text.contains("No saved sessions"))
        ),
        "expected /sessions output in feed"
    );

    // Typing `/` + Down selects `/new`, and Enter executes `/new` (clearing session).
    app.input = "/".into();
    app.cursor = 1;
    handle_key_event(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
        &mut handle,
        &mut rx,
    )
    .await;
    handle_key_event(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut handle,
        &mut rx,
    )
    .await;
    assert!(state.session.is_none());

    // Running tool cards show live elapsed duration alongside `running…`.
    app.active_tools.insert(
        "terminal".into(),
        Instant::now()
            .checked_sub(Duration::from_secs(125))
            .unwrap_or_else(Instant::now),
    );
    state.feed_entries.push(FeedEntry::Tool {
        name: "terminal".into(),
        detail: Some("sleep 240".into()),
        status: ToolStatus::Running,
        summary: None,
        elapsed_ms: None,
    });
    let mut terminal = Terminal::new(TestBackend::new(96, 20)).unwrap();
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    let running_rendered = buffer_text(&terminal);
    assert!(
        running_rendered.contains("terminal · sleep 240 (running… · 2m 05s)"),
        "missing live elapsed time on running tool card:\n{running_rendered}"
    );
    app.active_tools.clear();
    state.feed_entries.pop();

    // Tool cards show command/code detail, exit code, duration, and error line on failure.
    state.feed_entries.push(FeedEntry::Tool {
        name: "terminal".into(),
        detail: Some("cargo test -p hermes-cli".into()),
        status: ToolStatus::Failed,
        summary: Some("exit 101 · 1 failed".into()),
        elapsed_ms: Some(12_900),
    });
    let mut terminal = Terminal::new(TestBackend::new(96, 20)).unwrap();
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    let rendered = buffer_text(&terminal);
    assert!(
        rendered.contains("terminal · cargo test -p hermes-cli (exit 101 · 12.9s)"),
        "missing failed tool header with command & exit code:\n{rendered}"
    );
    assert!(
        rendered.contains("↳ 1 failed"),
        "missing indented failure detail line:\n{rendered}"
    );
    assert!(
        !rendered.contains("╭─") && !rendered.contains("─╮"),
        "tool line should not render half-box corners:\n{rendered}"
    );

    // Leading newlines from model responses after a tool call must not create blank gaps under `Hermes`.
    handle_turn_event(&mut app, &mut state, ChatEvent::Stdout("\n\n".into()));
    handle_turn_event(
        &mut app,
        &mut state,
        ChatEvent::Stdout("\nDirectory listing ready.".into()),
    );
    finish_turn(&mut app, &mut state, Ok(0));
    let mut terminal = Terminal::new(TestBackend::new(96, 20)).unwrap();
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    let rendered2 = buffer_text(&terminal);
    let lines: Vec<&str> = rendered2.lines().collect();
    let hermes_row = lines
        .iter()
        .position(|l| l.contains("Hermes") && !l.contains("HERMES"))
        .expect("Hermes label present");
    assert!(
        lines[hermes_row + 1].contains("Directory listing ready."),
        "response text should start directly under Hermes without blank lines:\n{rendered2}"
    );
}

#[tokio::test]
async fn ctrl_v_russian_layout_and_shift_insert_paste_from_clipboard() {
    let mut state = sample_state();
    let mut app = TuiApp::new();
    let mut handle = None;
    let mut rx = None;

    // Ctrl+V inserts multiline clipboard text normalized to `\n`.
    {
        let _clip = clipboard::override_for_test(ClipboardRead::Text("line1\r\nline2".to_owned()));
        handle_key_event(
            &mut app,
            &mut state,
            None,
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
            &mut handle,
            &mut rx,
        )
        .await;
        assert_eq!(app.input, "line1\nline2");
        assert_eq!(app.cursor, app.input.len());
    }

    // Russian keyboard layout Ctrl+М also pastes.
    {
        let _clip = clipboard::override_for_test(ClipboardRead::Text(" привет".to_owned()));
        handle_key_event(
            &mut app,
            &mut state,
            None,
            KeyEvent::new(KeyCode::Char('м'), KeyModifiers::CONTROL),
            &mut handle,
            &mut rx,
        )
        .await;
        assert_eq!(app.input, "line1\nline2 привет");
    }

    // Shift+Insert pastes as well.
    {
        let _clip = clipboard::override_for_test(ClipboardRead::Text("!".to_owned()));
        handle_key_event(
            &mut app,
            &mut state,
            None,
            KeyEvent::new(KeyCode::Insert, KeyModifiers::SHIFT),
            &mut handle,
            &mut rx,
        )
        .await;
        assert_eq!(app.input, "line1\nline2 привет!");
    }

    // Unavailable clipboard reports a warning notice without modifying input.
    {
        let _clip = clipboard::override_for_test(ClipboardRead::Unavailable(
            "Clipboard unavailable".to_owned(),
        ));
        handle_key_event(
            &mut app,
            &mut state,
            None,
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
            &mut handle,
            &mut rx,
        )
        .await;
        assert_eq!(app.input, "line1\nline2 привет!");
        assert!(state.feed_entries.iter().any(|e| matches!(
            e,
            FeedEntry::Notice {
                kind: NoticeKind::Warn,
                text
            } if text.contains("Clipboard unavailable")
        )));
    }

    // Ctrl+V inside Clarify modal appends single-line text into custom input.
    {
        let (tx, _rx_reply) = oneshot::channel();
        app.modal = Some(ActiveModal::Clarify {
            questions: vec![ClarifyQuestion {
                qid: "q1".into(),
                prompt: "Details?".into(),
                choices: vec![],
                multi_select: false,
            }],
            current: 0,
            cursor: 0,
            selected: BTreeSet::new(),
            custom: String::new(),
            answers: Map::new(),
            reply: Some(tx),
        });
        let _clip = clipboard::override_for_test(ClipboardRead::Text("foo\r\nbar".to_owned()));
        handle_key_event(
            &mut app,
            &mut state,
            None,
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
            &mut handle,
            &mut rx,
        )
        .await;
        match &app.modal {
            Some(ActiveModal::Clarify { custom, .. }) => assert_eq!(custom, "foo bar"),
            _ => panic!("expected Clarify modal to stay open"),
        }
    }
}

#[tokio::test]
async fn mouse_drag_selection_copies_soft_wrapped_text_survives_move_and_handles_copy_commands() {
    let mut state = sample_state();
    state.feed_entries.push(FeedEntry::User("Question".into()));
    state.feed_entries.push(FeedEntry::Assistant(
        "Hello world from Hermes TUI selection\n```rust\nlet answer = 42;\n```".into(),
    ));
    let mut app = TuiApp::new();
    // Narrow 28-col viewport forces soft wrapping of "Hello world from Hermes TUI selection".
    let mut terminal = Terminal::new(TestBackend::new(28, 20)).unwrap();
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();

    let (inner, screen_y_start, screen_y_next) = {
        let snap = app.feed_snapshot.borrow();
        let inner = snap.inner_area;
        let hello_row_idx = snap
            .lines
            .iter()
            .position(|l| l.plain.starts_with("Hello world"))
            .expect("rendered assistant line");
        assert!(
            snap.lines[hello_row_idx + 1].soft_wrapped,
            "expected continuation row to be soft-wrapped: {:?}",
            snap.lines.iter().map(|l| &l.plain).collect::<Vec<_>>()
        );
        let screen_y_start = inner.y + (hello_row_idx - snap.scroll_y) as u16;
        (inner, screen_y_start, screen_y_start + 1)
    };

    let clip = clipboard::capture_writes_for_test();
    let mouse = |kind, col, row| MouseEvent {
        kind,
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    };

    // 1. Left drag across the soft-wrapped sentence auto-copies cleanly without fake `\n`.
    assert!(handle_mouse_event(
        &mut app,
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            inner.x,
            screen_y_start
        ),
    ));
    assert!(handle_mouse_event(
        &mut app,
        mouse(
            MouseEventKind::Drag(MouseButton::Left),
            inner.x + 25,
            screen_y_next,
        ),
    ));
    assert!(handle_mouse_event(
        &mut app,
        mouse(
            MouseEventKind::Up(MouseButton::Left),
            inner.x + 25,
            screen_y_next,
        ),
    ));
    assert!(
        app.selection.is_some(),
        "selection stays highlighted after release"
    );
    assert_eq!(
        clip.writes().last().map(String::as_str),
        Some("Hello world from Hermes TUI selection")
    );

    // 2. Moving the mouse afterwards must NOT clear the selection or trigger redraw.
    assert!(!handle_mouse_event(
        &mut app,
        mouse(MouseEventKind::Moved, inner.x + 2, screen_y_start),
    ));
    assert!(app.selection.is_some());

    // 3. Rendered frame highlights the selected cells in blue/white.
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    let highlighted_cell = terminal
        .backend()
        .buffer()
        .cell((inner.x, screen_y_start))
        .unwrap();
    assert_eq!(highlighted_cell.bg, Color::Blue);
    assert_eq!(highlighted_cell.fg, Color::White);

    // 4. Ctrl+C (and Russian Ctrl+С) copies active selection and clears it without touching composer.
    app.input = "draft text".into();
    app.cursor = app.input.len();
    let mut handle = None;
    let mut rx = None;
    handle_key_event(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Char('с'), KeyModifiers::CONTROL),
        &mut handle,
        &mut rx,
    )
    .await;
    assert!(app.selection.is_none());
    assert_eq!(app.input, "draft text");
    assert_eq!(clip.writes().len(), 2);

    // 5. Right-click copies active selection and clears it.
    assert!(handle_mouse_event(
        &mut app,
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            inner.x,
            screen_y_start
        ),
    ));
    assert!(handle_mouse_event(
        &mut app,
        mouse(
            MouseEventKind::Drag(MouseButton::Left),
            inner.x + 4,
            screen_y_start
        ),
    ));
    assert!(handle_mouse_event(
        &mut app,
        mouse(
            MouseEventKind::Up(MouseButton::Left),
            inner.x + 4,
            screen_y_start
        ),
    ));
    assert_eq!(clip.writes().last().map(String::as_str), Some("Hello"));
    assert!(handle_mouse_event(
        &mut app,
        mouse(
            MouseEventKind::Down(MouseButton::Right),
            inner.x + 2,
            screen_y_start
        ),
    ));
    assert!(app.selection.is_none());
    assert_eq!(clip.writes().last().map(String::as_str), Some("Hello"));

    // 6. Alt+M toggles mouse capture mode cleanly.
    assert!(app.mouse_capture);
    handle_key_event(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Char('m'), KeyModifiers::ALT),
        &mut handle,
        &mut rx,
    )
    .await;
    assert!(!app.mouse_capture);

    // 7. `/copy`, `/copy code`, and `/copy all` write clean clipboard payloads.
    handle_slash_command(&mut app, &mut state, None, "copy").await;
    assert!(clip
        .writes()
        .last()
        .unwrap()
        .contains("Hello world from Hermes TUI selection"));
    handle_slash_command(&mut app, &mut state, None, "copy code").await;
    assert_eq!(
        clip.writes().last().map(String::as_str),
        Some("let answer = 42;")
    );
    handle_slash_command(&mut app, &mut state, None, "copy all").await;
    let all = clip.writes().last().cloned().unwrap();
    assert!(all.contains("You:\nQuestion") && all.contains("Hermes:\nHello world"));
}

#[test]
fn renders_live_reasoning_and_tool_output_preview_lines_and_clears_when_done() {
    let mut state = sample_state();
    state.feed_entries.clear();
    let mut app = TuiApp::new();
    app.turn_started = Some(Instant::now());

    // 1. Live reasoning preview shows last 3 lines under Thinking…
    handle_turn_event(
        &mut app,
        &mut state,
        ChatEvent::Stderr("Reasoning: \"thought 1\\nthought 2\\nthought 3\\nthought 4\"".into()),
    );
    let backend = TestBackend::new(90, 20);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    let screen1 = buffer_text(&terminal);
    assert!(screen1.contains("Thinking…"), "{screen1}");
    assert!(!screen1.contains("thought 1"), "{screen1}");
    assert!(screen1.contains("thought 2"), "{screen1}");
    assert!(screen1.contains("thought 3"), "{screen1}");
    assert!(screen1.contains("thought 4"), "{screen1}");

    // 1b. Tool-call argument streaming renders live "Preparing <tool>…" indicator
    handle_turn_event(
        &mut app,
        &mut state,
        ChatEvent::Stderr("Preparing tool: \"write_file\"\t2048".into()),
    );
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    let screen1b = buffer_text(&terminal);
    assert!(
        screen1b.contains("Preparing write_file… (2.0 KB)"),
        "{screen1b}"
    );

    // 2. Live tool output preview shows last 3 lines under running tool card
    handle_turn_event(
        &mut app,
        &mut state,
        ChatEvent::Stderr("Tool started: \"terminal\"\tpython3 run.py".into()),
    );
    handle_turn_event(
        &mut app,
        &mut state,
        ChatEvent::Stderr("Tool output: \"terminal\"\t\"row 1\\nrow 2\\nrow 3\\nrow 4\\n\"".into()),
    );
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    let screen2 = buffer_text(&terminal);
    assert!(screen2.contains("terminal"), "{screen2}");
    assert!(!screen2.contains("row 1"), "{screen2}");
    assert!(screen2.contains("row 2"), "{screen2}");
    assert!(screen2.contains("row 3"), "{screen2}");
    assert!(screen2.contains("row 4"), "{screen2}");

    // 3. Finishing the tool clears its transient output lines cleanly.
    handle_turn_event(
        &mut app,
        &mut state,
        ChatEvent::Stderr("Tool completed: \"terminal\"\texit 0".into()),
    );
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    let screen3 = buffer_text(&terminal);
    assert!(!screen3.contains("row 4"), "{screen3}");
    assert!(screen3.contains("exit 0"), "{screen3}");
}

#[tokio::test]
async fn compress_clears_input_immediately_and_approval_modal_places_options_above_script() {
    let dir = std::env::temp_dir().join(format!("hsr-tui-compress-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let mut state = sample_state();
    state.session = Some("sess-123".into());
    let mut app = TuiApp::new();
    app.input = "/compress focus on errors".into();
    app.cursor = app.input.len();
    let mut handle = None;
    let mut rx = None;

    let action = handle_key_event(
        &mut app,
        &mut state,
        Some(&dir),
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut handle,
        &mut rx,
    )
    .await;
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        app.input.is_empty(),
        "composer input must clear immediately on /compress Enter"
    );
    assert_eq!(
        action,
        Some(TuiAction::Compress {
            session_id: "sess-123".into(),
            focus: Some("focus on errors".into()),
        })
    );

    // Approval modal must render action options ABOVE the script body, even for long scripts.
    let long_script: String = (1..=40)
        .map(|i| format!("print('script_line_{i}')"))
        .collect::<Vec<_>>()
        .join("\n");
    let (reply_tx, _reply_rx) = oneshot::channel();
    app.modal = Some(ActiveModal::Approval {
        request: ApprovalRequest {
            target: "/tmp/work".into(),
            content: long_script,
            action: ApprovalAction::RunCode,
            timeout_secs: 60,
            argv: None,
        },
        reason: None,
        reply: Some(reply_tx),
        scroll: 0,
    });
    let backend = TestBackend::new(100, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    let screen = buffer_text(&terminal);
    let options_pos = screen
        .find("[y] Approve once")
        .expect("approval options must be visible without scrolling");
    let script_pos = screen
        .find("script_line_1")
        .expect("script body must be visible");
    assert!(
        options_pos < script_pos,
        "approval options must appear above script text:\n{screen}"
    );
}

#[test]
fn palette_scrolls_viewport_to_keep_selected_item_visible() {
    let palette: Vec<PaletteEntry> = (1..=15)
        .map(|i| PaletteEntry {
            replacement: format!("/cmd{i:02}"),
            usage: format!("/cmd{i:02}"),
            description: format!("Command {i}"),
            at_start: None,
        })
        .collect();
    let backend = TestBackend::new(80, 14);
    let mut terminal = Terminal::new(backend).unwrap();
    let area = Rect::new(0, 0, 80, 14);
    terminal
        .draw(|f| render_palette(f, area, " Commands ", &palette, 10))
        .unwrap();
    let screen = buffer_text(&terminal);
    assert!(
        screen.contains("/cmd11"),
        "selected item must be visible:\n{screen}"
    );
    assert!(
        screen.contains("(11/15)"),
        "counter must reflect selection:\n{screen}"
    );
    assert!(
        !screen.contains("/cmd01"),
        "top items should scroll out:\n{screen}"
    );
}

#[tokio::test]
async fn ctrl_a_selects_highlights_and_supports_editor_shortcuts_including_russian_and_putty() {
    let _writes = clipboard::capture_writes_for_test();
    let mut app = TuiApp::new();
    let mut state = sample_state();
    let mut handle = None;
    let mut rx = None;

    for ch in "Привет мир test".chars() {
        handle_key_event(
            &mut app,
            &mut state,
            None,
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &mut handle,
            &mut rx,
        )
        .await;
    }
    assert_eq!(app.input, "Привет мир test");

    // Ctrl+A selects the entire composer text and highlights it in blue.
    handle_key_event(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
        &mut handle,
        &mut rx,
    )
    .await;
    assert_eq!(app.selected_input_text(), Some("Привет мир test"));

    let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    let buf = terminal.backend().buffer();
    let has_blue_cell = (0..60).any(|x| {
        (0..12).any(|y| {
            let cell = &buf[(x, y)];
            cell.symbol() == "П" && cell.bg == Color::Blue
        })
    });
    assert!(has_blue_cell, "selected composer text must be highlighted");

    // Ctrl+C while composer text is selected copies it without wiping the input.
    handle_key_event(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &mut handle,
        &mut rx,
    )
    .await;
    assert_eq!(app.input, "Привет мир test");
    assert_eq!(
        _writes.writes().last().map(String::as_str),
        Some("Привет мир test")
    );

    // Typing any character replaces the active selection.
    handle_key_event(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Char('X'), KeyModifiers::NONE),
        &mut handle,
        &mut rx,
    )
    .await;
    assert_eq!(app.input, "X");
    assert!(app.input_selection().is_none());

    // Russian layout Ctrl+Ф selects all, and Ctrl+Ч cuts it to clipboard.
    app.insert_pasted("alpha beta gamma");
    assert_eq!(app.input, "Xalpha beta gamma");
    handle_key_event(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Char('ф'), KeyModifiers::CONTROL),
        &mut handle,
        &mut rx,
    )
    .await;
    assert_eq!(app.selected_input_text(), Some("Xalpha beta gamma"));
    handle_key_event(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Char('ч'), KeyModifiers::CONTROL),
        &mut handle,
        &mut rx,
    )
    .await;
    assert!(app.input.is_empty());
    assert_eq!(
        _writes.writes().last().map(String::as_str),
        Some("Xalpha beta gamma")
    );

    // Word navigation, Shift selection, Ctrl+Backspace, and PuTTY Ctrl+H.
    app.insert_pasted("one two three");
    handle_key_event(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL | KeyModifiers::SHIFT),
        &mut handle,
        &mut rx,
    )
    .await;
    assert_eq!(app.selected_input_text(), Some("three"));
    handle_key_event(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
        &mut handle,
        &mut rx,
    )
    .await;
    assert_eq!(app.input, "one two ");
    handle_key_event(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL),
        &mut handle,
        &mut rx,
    )
    .await;
    assert_eq!(app.input, "one two");
    handle_key_event(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL),
        &mut handle,
        &mut rx,
    )
    .await;
    assert_eq!(app.input, "one ");
}

#[test]
fn typing_and_streaming_on_large_history_reuse_cached_feed_entries() {
    let mut state = sample_state();
    state.feed_entries.clear();
    for i in 0..100 {
        state.feed_entries.push(FeedEntry::User(format!(
            "Turn {i}: explain module_{i} behavior in detail"
        )));
        state.feed_entries.push(FeedEntry::Assistant(format!(
            "## Heading {i}\n\nSummary for **module_{i}** with `inline_code`.\n\n```rust\nfn run_{i}(x: usize) -> usize {{\n    x + {i}\n}}\n```\n"
        )));
    }
    let initial_entries = state.feed_entries.len();
    let mut app = TuiApp::new();
    let backend = TestBackend::new(96, 28);
    let mut terminal = Terminal::new(backend).unwrap();

    // First draw populates the incremental cache once for all 200 entries.
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    assert_eq!(app.feed_cache.borrow().entry_renders, initial_entries);

    // Typing 40 characters into the composer must NOT re-render any history entries.
    for ch in "Hello, please check the logs for errors!".chars() {
        app.insert_char(ch);
        terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    }
    assert_eq!(
        app.feed_cache.borrow().entry_renders,
        initial_entries,
        "typing in the composer must not re-parse or re-wrap cached history"
    );

    // Streaming tokens & spinner ticks must NOT re-render past completed history either.
    app.turn_started = Some(Instant::now());
    for chunk in ["Working ", "on ", "your ", "request..."] {
        app.streaming_assistant.push_str(chunk);
        app.spinner_tick = app.spinner_tick.wrapping_add(1);
        terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    }
    assert_eq!(app.feed_cache.borrow().entry_renders, initial_entries);

    // Appending a new completed turn renders ONLY the newly added entries.
    app.turn_started = None;
    app.streaming_assistant.clear();
    state.feed_entries.push(FeedEntry::User("Follow-up".into()));
    state
        .feed_entries
        .push(FeedEntry::Assistant("Done.".into()));
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    assert_eq!(app.feed_cache.borrow().entry_renders, initial_entries + 2);

    // Resizing width invalidates and re-wraps once; subsequent typing reuses cache again.
    let mut wide_terminal = Terminal::new(TestBackend::new(120, 28)).unwrap();
    wide_terminal
        .draw(|f| render_frame(f, &app, &state))
        .unwrap();
    let after_resize = app.feed_cache.borrow().entry_renders;
    assert_eq!(after_resize, (initial_entries + 2) * 2);
    app.insert_char('!');
    wide_terminal
        .draw(|f| render_frame(f, &app, &state))
        .unwrap();
    assert_eq!(app.feed_cache.borrow().entry_renders, after_resize);
}

#[test]
fn incremental_feed_cache_matches_cold_render_across_tools_notices_and_streaming() {
    let mut state = sample_state();
    state.feed_entries.clear();
    state
        .feed_entries
        .push(FeedEntry::User("Check status".into()));
    state.feed_entries.push(FeedEntry::Tool {
        name: "terminal".into(),
        detail: Some("git status".into()),
        status: ToolStatus::Running,
        summary: None,
        elapsed_ms: None,
    });

    let mut incremental_app = TuiApp::new();
    incremental_app
        .active_tools
        .insert("terminal".into(), Instant::now());
    let mut term_inc = Terminal::new(TestBackend::new(84, 24)).unwrap();
    term_inc
        .draw(|f| render_frame(f, &incremental_app, &state))
        .unwrap();

    // Transition the running tool to succeeded and append notice + assistant reply + live stream.
    if let Some(FeedEntry::Tool {
        status,
        summary,
        elapsed_ms,
        ..
    }) = state.feed_entries.last_mut()
    {
        *status = ToolStatus::Succeeded;
        *summary = Some("exit 0".into());
        *elapsed_ms = Some(420);
    }
    incremental_app.active_tools.clear();
    state.feed_entries.push(FeedEntry::Notice {
        kind: NoticeKind::Info,
        text: "Note line".into(),
    });
    state.feed_entries.push(FeedEntry::Assistant(
        "All clean.\n\n- item 1\n- item 2".into(),
    ));
    incremental_app.turn_started = Some(Instant::now());
    incremental_app.streaming_assistant = "Next answer".into();

    term_inc
        .draw(|f| render_frame(f, &incremental_app, &state))
        .unwrap();

    let mut cold_app = TuiApp::new();
    cold_app.turn_started = incremental_app.turn_started;
    cold_app.streaming_assistant = incremental_app.streaming_assistant.clone();
    let mut term_cold = Terminal::new(TestBackend::new(84, 24)).unwrap();
    term_cold
        .draw(|f| render_frame(f, &cold_app, &state))
        .unwrap();

    let inc_plain: Vec<String> = incremental_app
        .feed_snapshot
        .borrow()
        .lines
        .iter()
        .map(|l| l.plain.clone())
        .collect();
    let cold_plain: Vec<String> = cold_app
        .feed_snapshot
        .borrow()
        .lines
        .iter()
        .map(|l| l.plain.clone())
        .collect();
    assert_eq!(inc_plain, cold_plain);
    assert_eq!(buffer_text(&term_inc), buffer_text(&term_cold));
}

#[tokio::test]
async fn double_esc_opens_prompt_rewind_and_loads_selected_prompt() {
    let mut state = sample_state();
    state
        .feed_entries
        .push(FeedEntry::User("First prompt".into()));
    state
        .feed_entries
        .push(FeedEntry::Assistant("First reply".into()));
    state
        .feed_entries
        .push(FeedEntry::User("Second prompt".into()));

    let mut app = TuiApp::new();
    let mut handle = None;
    let mut rx = None;

    // First Esc arms double-Esc without opening modal yet.
    handle_key_event(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        &mut handle,
        &mut rx,
    )
    .await;
    assert!(app.modal.is_none());
    assert!(app.last_esc_at.is_some());

    // Second Esc within window opens PromptRewind modal (newest first).
    handle_key_event(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        &mut handle,
        &mut rx,
    )
    .await;
    assert!(matches!(
        &app.modal,
        Some(ActiveModal::PromptRewind { prompts, cursor: 0, .. })
            if prompts == &vec![
                "Second prompt".to_owned(),
                "First prompt".to_owned(),
                "Check Cargo.toml".to_owned(),
            ]
    ));

    // Renders cleanly via TestBackend.
    let mut terminal = Terminal::new(TestBackend::new(90, 24)).unwrap();
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    let rendered = buffer_text(&terminal);
    assert!(rendered.contains("Rewind / Recall Prompt"), "{rendered}");
    assert!(rendered.contains("Second prompt"), "{rendered}");

    // Down selects "First prompt", Enter loads it into composer.
    handle_key_event(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
        &mut handle,
        &mut rx,
    )
    .await;
    handle_key_event(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut handle,
        &mut rx,
    )
    .await;
    assert!(app.modal.is_none());
    assert_eq!(app.input, "First prompt");
    assert_eq!(app.cursor, "First prompt".len());
}

#[test]
fn stale_approval_modal_auto_dismisses_when_receiver_drops_on_timeout() {
    let mut app = TuiApp::new();
    let mut state = sample_state();
    let (reply_tx, reply_rx) = oneshot::channel();
    open_modal(
        &mut app,
        ApprovalRequest {
            target: "/tmp/work".into(),
            content: "print('hi')".into(),
            action: ApprovalAction::RunCode,
            timeout_secs: 60,
            argv: None,
        },
        reply_tx,
    );
    assert!(matches!(app.modal, Some(ActiveModal::Approval { .. })));
    // While receiver is still alive, modal stays open.
    assert!(!dismiss_stale_modal(&mut app, &mut state, true));
    assert!(matches!(app.modal, Some(ActiveModal::Approval { .. })));

    // Dropping receiver simulates approval timeout: modal closes and posts a warning notice.
    drop(reply_rx);
    assert!(dismiss_stale_modal(&mut app, &mut state, true));
    assert!(app.modal.is_none());
    assert!(state.feed_entries.iter().any(|entry| matches!(
        entry,
        FeedEntry::Notice {
            kind: NoticeKind::Warn,
            text
        } if text.contains("Approval prompt timed out")
    )));
}

#[tokio::test]
async fn finish_turn_and_ctrl_c_finalize_running_tools_so_feed_cache_stays_warm() {
    let mut state = sample_state();
    state.feed_entries.clear();
    state.feed_entries.push(FeedEntry::User("Run build".into()));
    state.feed_entries.push(FeedEntry::Tool {
        name: "terminal".into(),
        detail: Some("cargo build".into()),
        status: ToolStatus::Running,
        summary: None,
        elapsed_ms: None,
    });
    state.feed_entries.push(FeedEntry::Assistant(
        "```rust\nfn main() { println!(\"hi\"); }\n```".into(),
    ));

    let mut app = TuiApp::new();
    app.turn_started = Some(Instant::now());
    app.active_tools.insert("terminal".into(), Instant::now());

    // Finishing the turn must transition leftover Running tools to Failed so subsequent typing
    // never re-parses Markdown after that tool card.
    finish_turn(&mut app, &mut state, Err("network timeout".into()));
    assert!(state.feed_entries.iter().all(|e| !matches!(
        e,
        FeedEntry::Tool {
            status: ToolStatus::Running,
            ..
        }
    )));

    let mut terminal = Terminal::new(TestBackend::new(96, 26)).unwrap();
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    let renders_after_warm = app.feed_cache.borrow().entry_renders;

    // Deleting characters in the middle of text must reuse 100% of cached feed entries.
    app.input = "Удаляем символы прямо в середине длинного предложения".into();
    app.cursor = "Удаляем символы прямо ".len();
    for _ in 0..8 {
        app.backspace();
        terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    }
    assert_eq!(app.feed_cache.borrow().entry_renders, renders_after_warm);

    // Ctrl+C cancellation during a running tool must also finalize Running tool cards.
    state.feed_entries.push(FeedEntry::Tool {
        name: "terminal".into(),
        detail: Some("sleep 60".into()),
        status: ToolStatus::Running,
        summary: None,
        elapsed_ms: None,
    });
    app.turn_started = Some(Instant::now());
    app.active_tools.insert("terminal".into(), Instant::now());
    let mut handle = Some(tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(60)).await;
    }));
    let (_tx, rx) = mpsc::unbounded_channel();
    let mut turn_rx = Some(rx);
    handle_key_event(
        &mut app,
        &mut state,
        None,
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &mut handle,
        &mut turn_rx,
    )
    .await;
    assert!(state.feed_entries.iter().all(|e| !matches!(
        e,
        FeedEntry::Tool {
            status: ToolStatus::Running,
            ..
        }
    )));
}

#[test]
fn should_ignore_key_event_skips_release_modifiers_and_boundary_deletes() {
    let mut app = TuiApp::new();
    app.input = "привет мир".into();
    app.cursor = 0;

    let mut release = KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE);
    release.kind = KeyEventKind::Release;
    assert!(should_ignore_key_event(&app, release));
    assert!(should_ignore_key_event(
        &app,
        KeyEvent::new(
            KeyCode::Modifier(crossterm::event::ModifierKeyCode::LeftShift),
            KeyModifiers::SHIFT,
        )
    ));
    // Boundary Backspace at cursor 0 is a no-op; Delete at 0 is NOT ignored.
    assert!(should_ignore_key_event(
        &app,
        KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)
    ));
    assert!(!should_ignore_key_event(
        &app,
        KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE)
    ));

    // At end of input, Delete is a no-op; Backspace is NOT ignored.
    app.cursor = app.input.len();
    assert!(should_ignore_key_event(
        &app,
        KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE)
    ));
    assert!(!should_ignore_key_event(
        &app,
        KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)
    ));

    // In the middle of text, neither Backspace nor Delete is ignored.
    app.cursor = "привет".len();
    assert!(!should_ignore_key_event(
        &app,
        KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)
    ));
    assert!(!should_ignore_key_event(
        &app,
        KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE)
    ));

    // With an active selection at cursor 0, Backspace must NOT be ignored.
    app.input_anchor = Some(app.input.len());
    app.cursor = 0;
    assert!(!should_ignore_key_event(
        &app,
        KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)
    ));
}

#[test]
fn zero_copy_wrap_composer_lines_handles_cyrillic_mid_text_edits_and_selection() {
    let text = "Привет, мир!\nВторая длинная строка";
    let sel_start = "Привет, ".len();
    let sel_end = "Привет, мир".len();
    let layout = wrap_composer_lines(text, sel_start, Some(sel_start..sel_end), 10);
    assert_eq!(layout.cursor_row, 0);
    assert_eq!(layout.cursor_col, 8);
    // Line 0 wraps at 10 chars: "Привет, ми" (8 raw + 2 selected), line 1: "р!" (1 selected + 1 raw).
    assert_eq!(layout.lines.len(), 5);
    let rendered: Vec<String> = layout
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect();
    assert_eq!(
        rendered,
        vec!["Привет, ми", "р!", "Вторая дли", "нная строк", "а"]
    );
    // Verify selection spans on wrapped boundary.
    assert_eq!(layout.lines[0].spans.len(), 2);
    assert_eq!(layout.lines[0].spans[0].content.as_ref(), "Привет, ");
    assert_eq!(layout.lines[0].spans[1].content.as_ref(), "ми");
    assert_eq!(layout.lines[1].spans.len(), 2);
    assert_eq!(layout.lines[1].spans[0].content.as_ref(), "р");
    assert_eq!(layout.lines[1].spans[1].content.as_ref(), "!");
}

#[test]
fn synced_frame_writer_flushes_mid_text_delete_diff_in_one_atomic_write() {
    #[derive(Default)]
    struct SinkState {
        writes: usize,
        flushes: usize,
        bytes: Vec<u8>,
    }
    #[derive(Clone)]
    struct CountingSink(Arc<std::sync::Mutex<SinkState>>);
    impl io::Write for CountingSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut g = self.0.lock().unwrap();
            g.writes += 1;
            g.bytes.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            self.0.lock().unwrap().flushes += 1;
            Ok(())
        }
    }

    let state = sample_state();
    let mut app = TuiApp::new();
    app.input = "Первая длинная строка на русском языке для проверки сдвига текста при удалении символов прямо в середине композитора и переноса строк.".into();
    app.cursor = "Первая длинная строка ".len();

    let sink_state = Arc::new(std::sync::Mutex::new(SinkState::default()));
    let defer_flush = Arc::new(AtomicBool::new(false));
    let backend = CrosstermBackend::new(SyncedFrameWriter::new(
        CountingSink(Arc::clone(&sink_state)),
        Arc::clone(&defer_flush),
    ));
    let mut terminal = Terminal::with_options(
        backend,
        ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Fixed(Rect::new(0, 0, 60, 20)),
        },
    )
    .unwrap();
    draw_synced(&mut terminal, &defer_flush, &app, &state).unwrap();

    // Verify initial draw produced synchronized output in a single write_all.
    let (writes_before, bytes_before) = {
        let g = sink_state.lock().unwrap();
        assert_eq!(g.writes, 1);
        assert_eq!(g.flushes, 1);
        assert!(g.bytes.starts_with(b"\x1b[?2026h"));
        assert!(g.bytes.ends_with(b"\x1b[?2026l"));
        (g.writes, g.bytes.len())
    };

    // Perform a mid-text Backspace that shifts dozens of cells across wrapped lines.
    app.backspace();
    draw_synced(&mut terminal, &defer_flush, &app, &state).unwrap();

    let g = sink_state.lock().unwrap();
    assert_eq!(
        g.writes - writes_before,
        1,
        "mid-text delete frame should flush in exactly one atomic write"
    );
    let frame_bytes = &g.bytes[bytes_before..];
    assert!(frame_bytes.starts_with(b"\x1b[?2026h"));
    assert!(frame_bytes.ends_with(b"\x1b[?2026l"));
}

fn sample_test_png() -> Vec<u8> {
    let mut dib = Vec::new();
    dib.extend_from_slice(&40u32.to_le_bytes());
    dib.extend_from_slice(&1i32.to_le_bytes());
    dib.extend_from_slice(&1i32.to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&24u16.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&[0u8; 16]);
    dib.extend_from_slice(&[0, 0, 255, 0]);
    hermes_runtime::mcp_media::dib_to_png(&dib).expect("valid png")
}

struct PasteTestDir(PathBuf);
impl PasteTestDir {
    fn new(tag: &str) -> Self {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hsr-tui-paste-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for PasteTestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn ctrl_v_image_attaches_and_submits_without_polluting_history() {
    let profile = PasteTestDir::new("ctrlv-prof");
    let root = PasteTestDir::new("ctrlv-root");
    let mut state = sample_state();
    let mut app = TuiApp::new();
    app.home = Some(profile.path().to_path_buf());
    app.root = root.path().to_path_buf();
    let mut handle = None;
    let mut rx = None;

    let png = sample_test_png();
    {
        let _clip = clipboard::override_content_for_test(ClipboardContent::Image(
            clipboard::ClipboardImage {
                extension: "png",
                mime_type: "image/png",
                bytes: png.clone(),
            },
        ));
        // Paste image with Ctrl+V.
        handle_key_event(
            &mut app,
            &mut state,
            Some(profile.path()),
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
            &mut handle,
            &mut rx,
        )
        .await;
        assert_eq!(app.pending_images.len(), 1);
        assert!(app.input.is_empty());

        // Composer border title shows the attached clip indicator.
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
        let rendered = buffer_text(&terminal);
        assert!(
            rendered.contains("📎"),
            "expected attachment badge in composer title:\n{rendered}"
        );

        // Backspace on empty composer pops the last pasted image.
        handle_key_event(
            &mut app,
            &mut state,
            Some(profile.path()),
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            &mut handle,
            &mut rx,
        )
        .await;
        assert!(app.pending_images.is_empty());

        // Re-paste image, add prompt text, and press Enter to submit.
        handle_key_event(
            &mut app,
            &mut state,
            Some(profile.path()),
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
            &mut handle,
            &mut rx,
        )
        .await;
        assert_eq!(app.pending_images.len(), 1);
    }

    app.insert_pasted("What is in this screenshot?");
    let action = handle_key_event(
        &mut app,
        &mut state,
        Some(profile.path()),
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut handle,
        &mut rx,
    )
    .await;
    assert!(app.pending_images.is_empty());
    let Some(TuiAction::Turn(prompt)) = action else {
        panic!("expected TuiAction::Turn, got {action:?}");
    };
    let scratch_prefix = profile
        .path()
        .join("cache")
        .join("scratch")
        .display()
        .to_string();
    assert!(prompt.contains("What is in this screenshot?"), "{prompt}");
    assert!(
        prompt.contains(&scratch_prefix),
        "expected scratch path in prompt: {prompt}"
    );
    let last_history = state.prompt_history.last().expect("history recorded");
    assert!(last_history.contains("What is in this screenshot?"));
    assert!(!last_history.contains("data:image/"));
    assert!(!last_history.contains("base64"));
}

#[tokio::test]
async fn bracketed_paste_data_image_uri_attaches_instead_of_dumping_base64() {
    let profile = PasteTestDir::new("bpaste-prof");
    let root = PasteTestDir::new("bpaste-root");
    let mut state = sample_state();
    let mut app = TuiApp::new();
    app.home = Some(profile.path().to_path_buf());
    app.root = root.path().to_path_buf();

    let png = sample_test_png();
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b64 = String::new();
    for chunk in png.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        b64.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        b64.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        b64.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        b64.push(if chunk.len() > 2 {
            TABLE[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }

    let pasted = format!("Explain this:\ndata:image/png;base64,{b64}");
    app.handle_pasted_text(&pasted, &mut state, Some(profile.path()));
    assert_eq!(app.input, "Explain this:");
    assert!(!app.input.contains("base64"));
    assert_eq!(app.pending_images.len(), 1);
    assert!(app.pending_images[0]
        .path
        .starts_with(profile.path().join("cache").join("scratch")));

    // `/detach` clears the pending pasted image.
    handle_slash_command(&mut app, &mut state, Some(profile.path()), "detach").await;
    assert!(app.pending_images.is_empty());
}

#[test]
fn tui_renders_cyrillic_markdown_table_with_aligned_box_borders() {
    let mut state = sample_state();
    state.feed_entries.clear();
    state.feed_entries.push(FeedEntry::Assistant(
        "\
| сценарий | Проектный | Капекс | АУП | Операционный | Σ частей | Итог H02 | Δ |
| --- | --- | --- | --- | --- | --- | --- | --- |
| факт | 2,138 | 1,721 | 2,827 | 14,502 | 21,188 | 21,185453 | +0,003 |
| план | 1,981 | 1,536 | 2,827 | 14,352 | 20,696 | 20,696118 | −0,0001 |"
            .to_owned(),
    ));
    let app = TuiApp::new();
    let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    let screen = buffer_text(&terminal);
    let table_lines: Vec<&str> = screen
        .lines()
        .filter(|line| {
            let t = line.trim_start();
            t.starts_with('┌') || t.starts_with('├') || t.starts_with('└') || t.starts_with('│')
        })
        .collect();
    assert!(table_lines.len() >= 5, "missing box table:\n{screen}");
    let width0 = table_lines[0].trim_end().chars().count();
    assert!(width0 <= 80, "table overflowed viewport:\n{screen}");
    for line in &table_lines {
        assert_eq!(
            line.trim_end().chars().count(),
            width0,
            "misaligned table row:\n{screen}"
        );
    }
}

#[tokio::test]
async fn a_message_written_during_a_turn_waits_for_the_model_or_comes_back() {
    let mut state = sample_state();
    let mut app = TuiApp::new();
    app.turn_started = Some(Instant::now());
    let mut handle = Some(tokio::spawn(std::future::pending::<()>()));
    let (_tx, rx) = mpsc::unbounded_channel();
    let mut turn_rx = Some(rx);
    let plain = |code| KeyEvent::new(code, KeyModifiers::NONE);
    macro_rules! press {
        ($key:expr) => {
            handle_key_event(&mut app, &mut state, None, $key, &mut handle, &mut turn_rx).await
        };
    }
    for letter in "/new".chars() {
        press!(plain(KeyCode::Char(letter)));
    }
    assert!(press!(plain(KeyCode::Enter)).is_none());
    assert_eq!(app.input, "/new", "a command stays until the turn ends");
    for _ in 0..4 {
        press!(plain(KeyCode::Backspace));
    }
    for letter in "in Russian".chars() {
        press!(plain(KeyCode::Char(letter)));
    }
    assert!(press!(plain(KeyCode::Enter)).is_none());
    assert_eq!(app.input, "");
    assert_eq!(*app.user_queue.lock().unwrap(), ["in Russian"]);
    let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
    terminal.draw(|f| render_frame(f, &app, &state)).unwrap();
    let screen = buffer_text(&terminal);
    assert!(screen.contains("1 waiting for the next step"), "{screen}");

    // An approval that opens while the person types does not take the letter for its answer.
    let (reply, mut answer) = oneshot::channel();
    press!(plain(KeyCode::Char('d')));
    let request = ApprovalRequest {
        action: ApprovalAction::RunCommand,
        target: "/tmp/work".into(),
        content: "rm -rf build".into(),
        timeout_secs: 60,
        argv: None,
    };
    open_modal(&mut app, request, reply);
    press!(plain(KeyCode::Char('y')));
    press!(plain(KeyCode::Enter));
    assert!(app.modal.is_some() && answer.try_recv().is_err());
    app.last_typed_at = Instant::now().checked_sub(TYPING_PAUSE);
    press!(plain(KeyCode::Char('y')));
    assert!(app.modal.is_none() && answer.try_recv().is_ok());

    press!(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert_eq!(app.input, "in Russian\n\nd", "nothing written is lost");
    assert!(app.user_queue.lock().unwrap().is_empty() && !app.is_busy());
}

#[tokio::test]
async fn a_thought_is_hidden_until_ctrl_t_asks_for_it() {
    let mut app = TuiApp::new();
    let mut state = sample_state();
    let event = |kind: &str| ChatEvent::Stderr(kind.to_owned());
    app.thought = "First I read the file.\nThen I write the table.".into();
    let news = ChatEvent::Stdout("Reading the file now.".into());
    handle_turn_event(&mut app, &mut state, news);
    handle_turn_event(&mut app, &mut state, event("Tool started: \"read_file\""));
    let screen = |app: &TuiApp, state: &ReplState| {
        let mut terminal = Terminal::new(TestBackend::new(96, 40)).unwrap();
        terminal.draw(|f| render_frame(f, app, state)).unwrap();
        buffer_text(&terminal)
    };
    assert!(!screen(&app, &state).contains("Then I write"));
    for shown in [true, false] {
        let key = KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL);
        handle_key_event(&mut app, &mut state, None, key, &mut None, &mut None).await;
        assert_eq!(
            screen(&app, &state).contains("First I read the file."),
            shown
        );
        assert_eq!(
            screen(&app, &state).contains("Then I write the table."),
            shown
        );
    }
}
