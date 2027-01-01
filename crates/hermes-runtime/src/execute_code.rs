//! `execute_code`: Python that calls tools programmatically, in a kernel that keeps its state.
//!
//! Backends share the exact same cell protocol, persistent session globals, approvals,
//! redaction, output limits, and `hermes_tools` API:
//! - When a system Python (`VIRTUAL_ENV` / `CONDA_PREFIX`, or `python3` on Unix / `python.exe` on
//!   Windows) is available and `HERMES_PYTHON_ENGINE` / `code_execution.python_engine` is not set
//!   to `embedded`/`rustpython`: one persistent Python subprocess lives per conversation (fd-3
//!   Unix socketpair on Unix; token-authenticated loopback TCP + Win32 Job Object on Windows).
//! - When `HERMES_PYTHON_ENGINE=system|cpython` (or `code_execution.python_engine: system`),
//!   strict mode applies: if no runnable system Python is found, `execute_code` fails closed with
//!   an explicit error instead of falling back to embedded RustPython.
//! - Otherwise, when no system Python is available (or when
//!   `HERMES_PYTHON_ENGINE=embedded|rustpython`), on Windows and on Unix builds compiled with
//!   `--features embedded-python`: an embedded **RustPython** interpreter with frozen stdlib runs
//!   with zero external dependencies. Default Linux and macOS builds omit RustPython and use
//!   system `python3`.
//!
//! All backends also expose native pure-Rust Office/Document/HTTP helpers (`xlsx_read`,
//! `xlsx_write`, `docx_read`, `docx_write`, `docx_edit`, `pptx_read`, `pptx_write`, `pdf_read`,
//! `http_request`) via `from hermes_tools import ...`.

use crate::paths::PathExt;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex as StdMutex};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::collections::HashSet;
#[cfg(unix)]
use std::os::fd::{AsRawFd, OwnedFd};
#[cfg(windows)]
use std::sync::Weak;

use serde_json::{json, Map, Value};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
#[cfg(any(windows, test))]
use tokio::net::tcp::{OwnedReadHalf as TcpOwnedReadHalf, OwnedWriteHalf as TcpOwnedWriteHalf};
#[cfg(unix)]
use tokio::net::unix::{OwnedReadHalf as UnixOwnedReadHalf, OwnedWriteHalf as UnixOwnedWriteHalf};
#[cfg(any(windows, test))]
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

#[cfg(any(windows, feature = "embedded-python"))]
use crate::embedded_python::{
    use_subprocess_worker, EmbeddedEvent, EmbeddedKernel, EmbeddedSubprocessKernel, SandboxLimits,
};
use crate::excel_tools;
use crate::file_tools::{
    approval_error, request_approval, ApprovalAction, ApprovalDecision, ApprovalRequest,
};
use crate::office_tools;
use crate::redact::{redact_with, Mode};
#[cfg(windows)]
use crate::terminal::windows_shell::{
    resume_process_threads, JobObject, CREATE_NO_WINDOW, CREATE_SUSPENDED,
};
use crate::tools::{BoxFuture, ToolContext, ToolEnv};

pub(crate) const EXECUTE_CODE: &str = "execute_code";

const MAX_STDOUT_BYTES: usize = 50_000;
const MAX_STDERR_BYTES: usize = 10_000;
/// What a cell may capture in memory before further output is dropped.
const CAPTURE_LIMIT: usize = 5_000_000;
pub(crate) const DEFAULT_TIMEOUT: u64 = 300;
pub(crate) const DEFAULT_MAX_TOOL_CALLS: usize = 50;

/// The tools a script may call, in the reference's order.
const SANDBOX_TOOLS: [&str; 10] = [
    "web_search",
    "web_extract",
    "read_file",
    "write_file",
    "search_files",
    "patch",
    "terminal",
    "vision_analyze",
    "transcribe",
    "video_frames",
];

/// The tools of `env` a script can call: those offered to the model that the sandbox allows.
pub(crate) fn sandbox_tools(env: &ToolEnv) -> Vec<&'static str> {
    SANDBOX_TOOLS
        .iter()
        .copied()
        .filter(|name| env.policy.allows(name) && !env.policy.is_deferred(name))
        .filter(|name| match *name {
            "web_search" => env
                .web
                .as_ref()
                .is_some_and(crate::web_tools::WebSettings::offers_search),
            "web_extract" => env
                .web
                .as_ref()
                .is_some_and(crate::web_tools::WebSettings::offers_extract),
            "read_file" | "search_files" => true,
            "write_file" | "patch" => env.write_files,
            "terminal" => env.terminal,
            "vision_analyze" => env.vision_available,
            "transcribe" => env.transcribe_available,
            "video_frames" => env.video_frames_available,
            _ => false,
        })
        .chain(crate::knowledge::offered(
            env.mcp_tools.iter().map(|tool| tool.exposed.as_str()),
        ))
        .collect()
}

pub(crate) fn schema(tools: &[&str], embedded_python: bool) -> Value {
    #[derive(serde::Deserialize)]
    struct Docs {
        schema: Value,
        lines: Vec<(String, String)>,
    }
    let docs: Docs = serde_json::from_str(include_str!("schemas/execute_code.json"))
        .expect("valid execute_code.json");
    let mut function = docs.schema;
    if let Some(text) = function["description"].as_str() {
        let mut text = text.to_owned();
        for (name, line) in &docs.lines {
            if !tools.contains(&name.as_str()) {
                text = text.replacen(&format!("{line}\n"), "", 1);
            }
        }
        if tools.contains(&"transcribe") {
            text.push_str(
                "\n\nAudio and video (`from hermes_tools import transcribe`): transcribe(path, language=None, start=None, end=None) returns {'success', 'duration', 'times': 'exact'|'approximate', 'segments': [{'start', 'end', 'text'}]} in seconds. Save the result to a file: it takes minutes for a long recording.",
            );
        }
        if tools.contains(&"kb_search") {
            text.push_str(
                "\n\nKnowledge bases (`from hermes_tools import kb_search, kb_read`): kb_search(queries=['wording 1', 'wording 2', ...], exact=['No. 47-HR'], limit=10) searches in several wordings at once (synonyms, full and short names, the language of the documents) and returns {'passages': [{'source', 'file_id', 'text', 'found_by'}], 'lines'} with the best first; `exact` is for numbers, codes and names. kb_read(file_id, find=['words']) returns only the places of a long document that have these words in any form, with their neighbours; without `find` it returns all of its 'text' to work on in Python: do not print a long one. Prefer them to single mcp__openwebui__query_knowledge_files calls, and name the source documents in your answer.",
            );
        }
        if tools.contains(&"kb_save") {
            text.push_str(
                "\n\nkb_save(file_id) from `hermes_tools` copies the original file of a knowledge base document (Word, Excel, PDF, drawing) into the current directory and returns {'path', 'filename'}: to fill in a template with docx_edit, to calculate with a table, to look at pages and pictures. Save the result under another name.",
            );
        }
        if tools.contains(&"video_frames") {
            text.push_str(
                "\n\nPictures from a video (`from hermes_tools import video_frames`): video_frames(path, times=[12.5, 40], every=None, width=1600) returns {'success', 'duration', 'frames': [{'time', 'until', 'path'}]}: a new picture only when the screen has changed, shown from 'time' until 'until'. The paths work in vision_analyze and in docx_write image blocks as they are; do not copy the files. Only when the user asks for the pictures themselves, pass out_dir='folder'.",
            );
        }
        if embedded_python {
            let has_vision = tools.contains(&"vision_analyze");
            let helper_imports = if has_vision {
                "xlsx_read, xlsx_write, docx_read, docx_write, docx_edit, pptx_read, pptx_write, pdf_read, pdf_extract_images, pdf_texts, pdf_labels, pdf_translate, pdf_tables, pdf_compare, pdf_edit, pdf_write, mail_read, dwg_read, dwg_edit, image_edit, vision_analyze, http_request"
            } else {
                "xlsx_read, xlsx_write, docx_read, docx_write, docx_edit, pptx_read, pptx_write, pdf_read, pdf_extract_images, pdf_texts, pdf_labels, pdf_translate, pdf_tables, pdf_compare, pdf_edit, pdf_write, mail_read, dwg_read, dwg_edit, image_edit, http_request"
            };
            let vision_line = if has_vision {
                "\n- vision_analyze(image_url, question='Describe this image in detail.', region=None, quick=False): call the configured vision LLM (`auxiliary.vision` or the active vision-capable model) on a local image path, extracted PDF page image, `data:` URL, or `http(s)` URL and return `{'success': True, 'analysis': '...'}` directly to Python (ideal for batch OCR over images or PDF pages, scanned or vector)."
            } else {
                ""
            };
            text.push_str(&format!(
                "\n\nBuilt-in RustPython + Office/Document/Vision/HTTP helpers (no system Python, Poppler, Tesseract, Pillow, or Office required): `from hermes_tools import {helper_imports}`.\n- xlsx_read(path, sheet=None, max_rows=5000) / xlsx_write(path, sheets=None, rows=None, sheet_name=None, headers=None): `xlsx_read` returns `{{'status': 'ok', 'path': str, 'sheet_names': [...], 'sheets': {{name: [[...]]}}, 'truncated': bool}}` (no `'content'` key); `xlsx_write` writes .xlsx workbooks (`sheets={{'Sheet1': [[...]]}}` or `[{{'name': 'Sheet1', 'headers': [...], 'rows': [[...]]}}]`, or `rows=[[...]], sheet_name='...'`; formulas like '=SUM(B2:B10)', bold headers, autofit).\n- docx_read(path, max_paragraphs=5000) / docx_write(path, content=None, title=None, subtitle=None, blocks=None, author=None): `docx_read` returns `{{'status': 'ok', 'path': str, 'paragraphs': [...], 'tables': [...], 'paragraph_count': int, 'table_count': int, 'truncated': bool}}`; `docx_write` creates formatted Word .docx documents from Markdown (`content`) or structured `blocks` (heading, paragraph, bullets, numbered, table, image, quote, code, rule, page_break); pictures (PNG/JPEG/GIF files): `{{'type': 'image', 'path': 'shot.png', 'caption': '...', 'width_cm': 12}}` or `![caption](shot.png)` on its own Markdown line. To change an existing .docx (translate it, fill in a form, correct it) and keep its formatting, never edit its XML: `docx_read(path, segments=True)` returns `'segments': [{{'id', 'text', ...}}]` with all paragraphs, also of tables, headers and footnotes, then `docx_edit(path, out_path, replace={{id: 'new text'}}, find_replace={{'old': 'new'}})` puts the text back. Marks like `<1>word</1>` and `<2/>` in a text stand for formatting and objects: keep them around the matching words. Translate by reading the segments yourself and writing the new texts as a dict, in several cells for a long document (collect them in one variable).\n- pptx_read(path, max_slides=200) / pptx_write(path, slides, title=None, author=None, theme='corporate'): `pptx_read` returns `{{'status': 'ok', 'path': str, 'slide_count': int, 'slides': [...], 'truncated': bool}}`; `pptx_write` creates formatted 16:9 PowerPoint .pptx decks from `slides` dicts (title, subtitle, layout='title'|'content'|'section', bullets, body, table, left/right columns, notes; themes: 'corporate', 'dark', 'minimal').\n- pdf_read(path, max_chars=100000, pages=None, first_page=None, last_page=None): extract text from a workspace .pdf file (optional `pages` list/`range`/`'1-5'` or `first_page`/`last_page`); returns `{{'status': 'ok', 'path': str, 'page_count': int, 'text': str, 'chars': int, 'truncated': bool}}` (plus `needs_ocr=True` and `hint` for PDFs without a text layer, scanned or vector).\n- pdf_extract_images(path, pages=None, first_page=None, last_page=None, max_images=30, out_dir=None, render=False, dpi=200, clip=None, figures=False): page images (JPEG/PNG) of any PDF, scanned or vector (a PDF without a text layer is not always a scan: CAD drawings and \"Print to PDF\" files often have their text as outlines), saved into `<profile>/cache/images/` (or workspace `out_dir`); returns `{{'status': 'ok', 'page_count': int, 'images': [{{'page': int, 'path': str, 'width': int, 'height': int, ...}}]}}` — iterate `for img in res['images']: vision_analyze(img['path'], ...)` (do NOT install `pypdf` or run `tesseract`). It takes the pictures inside the PDF and draws pages that have none (text as outlines); `render=True` draws any page as it looks, for drawings and diagrams. `figures=True` gives each chart, photo or diagram of the pages as a separate file, for use in another document; `clip=[left, top, right, bottom]` (fractions 0..1) draws only a part of a page, such as a chart drawn with lines. Never write a PDF rasterizer or image decoder yourself.\n- image_edit(path, out_path, crop=None, rotate=0, max_side=None): crop (`[left, top, right, bottom]` in pixels), turn (90/180/270 clockwise) or shrink a PNG/JPEG picture, saved as PNG.\n- pdf_write(path, content=None, title=None, blocks=None, page_size='A4', landscape=False, page_numbers=False): create a PDF from Markdown or the blocks of docx_write; `{{'type': 'pdf', 'path': 'a.pdf', 'pages': '1-3'}}` blocks join PDF files.\n- pdf_labels(path, pages=None) / pdf_translate(path, out_path, translated, check=True): the way to translate a drawing or a page in place, also when it is a scan or its letters are drawn as outlines (CAD). `pdf_labels` reads and numbers every line, `'labels': [{{'id', 'page', 'text'}}]` (call it again while it returns `'more'`); print them, translate them yourself, then `pdf_translate(path, 'out.pdf', {{id: 'new text'}})` puts the texts in place with the right size and direction, covers the old ones, checks the result and returns `'problems'`, `'too_long'` and `'not_translated'` to correct. For several files keep one dict of terms, so that the same words are translated alike.\n- pdf_tables(path, out_path=None, pages=None): the tables of a PDF as `'tables': [{{'page', 'rows'}}]`; out_path='tables.xlsx' saves them to Excel with numbers as numbers. It reads scans and outlined letters too and joins tables that go on over pages. Look at the rows before you report them.\n- pdf_compare(old, new, out_path='changes.pdf'): everything that differs between two versions of a drawing or document, `'changes': [{{'id', 'page', 'kind', 'was', 'now', 'what'}}]`, and a copy of the new version with numbered frames around the changes. Do not compare pages by eye.\n- pdf_texts(path, pages=None) / pdf_edit(path, out_path, replace=None, texts=None, images=None, pages=None): change an existing PDF, for example translate a drawing or a form in place. `pdf_texts` gives `'texts': [{{'page', 'text', 'box', 'size'}}]`; `replace={{old line: new line}}` writes over them; `texts=[{{'page', 'box': [left, top, right, bottom], 'text', 'angle': 0, 'background': 'auto'}}]` (fractions 0..1; angle 90 reads from the bottom to the top, 270 from the top to the bottom) writes anywhere. To replace text of a scan or a turned drawing do not search for coordinates and angles yourself: pdf_labels and pdf_translate do it. Check the result with pdf_extract_images(render=True). Fonts with Cyrillic are built in. Never write PDF or font code yourself.\n- mail_read(path, save_dir=None): read an Outlook .msg or .eml letter: `{{'subject', 'from', 'to', 'cc', 'date', 'body', 'attachments': [{{'name', 'bytes', 'path'}}]}}`; `save_dir='folder'` saves the attachments.\n- dwg_read(path, layer=None, layout=None, search=None): read an AutoCAD .dwg/.dxf drawing: `{{'layouts', 'layers', 'blocks', 'texts': [{{'text', 'layer', 'layout', 'x', 'y'}}], 'dimensions', 'tables', 'inserts': [{{'name', 'attributes'}}], 'notes'}}`; lines and shapes are only counted.\n- dwg_edit(path, out_path, replace): save a copy of the drawing with other texts, `replace={{old: new}}` with whole texts as dwg_read gives them; for translating a drawing in place. Lines and shapes cannot be changed. All Office/PDF helpers return `{{'status': 'error', 'error': str}}` on failure.{vision_line}\n- http_request(url, method='GET', headers=None, body=None, timeout=30): policy-gated HTTP(S) request (available when web tools are configured; bypasses system HTTP proxies to enforce SSRF/DNS-pin and website blocklist guards; mutating methods require approval; also backs sandboxed `urllib.request` and `requests`).\n- Stdlib + built-in modules: `open()` (writes restricted to workspace/temp; secret/profile reads blocked; deletions via `os.remove`/`os.unlink`/`os.rmdir`/`shutil.rmtree`/`os.replace` over existing files are hard-restricted to files/directories newly created by the model inside the active workspace or session temp), `pathlib`, `glob`, `shutil`, `tempfile`, `zipfile`, `tarfile`, `sqlite3`, `yaml`, `unittest`, and approval-gated `subprocess` (when `terminal` is enabled; on Windows, `cmd.exe` builtins such as `dir`/`echo` require `shell=True`).\n- RustPython sandbox limitations: this kernel is embedded RustPython (not CPython) — third-party PyPI / C-extension packages (e.g. `numpy`, `pandas`, `PIL`/`Pillow`, `pymupdf`/`fitz`, `openpyxl`, `python-docx`, `python-pptx`, `lxml`, `cryptography`) cannot be imported here; NEVER run `pip install`, `python -m pip`, or `uv pip` (blocked in `subprocess` and invisible to RustPython) — use stdlib or built-in `hermes_tools` helpers instead; raw sockets, `multiprocessing`, `sqlite3` `ATTACH DATABASE`/`VACUUM INTO`, and `subprocess` `stdin`/`input`/`env` overrides are blocked; `asyncio` is a minimal coroutine-only shim (no async I/O event loop)."
            ));
        } else if cfg!(windows) {
            text.push_str(
                "\n\nBuilt-in Office/PDF helpers are preinstalled in `hermes_tools` (no `pip install python-docx`/`openpyxl`/`python-pptx`/`pypdf` needed): `from hermes_tools import xlsx_read, xlsx_write, docx_read, docx_write, docx_edit, pptx_read, pptx_write, pdf_read, pdf_extract_images, pdf_texts, pdf_labels, pdf_translate, pdf_tables, pdf_compare, pdf_edit, pdf_write, mail_read, dwg_read, dwg_edit, image_edit`. `xlsx_read` returns `{'status': 'ok', 'path': str, 'sheet_names': [...], 'sheets': {name: [[...]]}, 'truncated': bool}` (no `'content'` key); `xlsx_write(path, sheets={'Sheet1': [[...]]})` also accepts `rows=[[...]], sheet_name='...'`. `docx_read` returns `{'status': 'ok', 'paragraphs': [...], 'tables': [...]}`; `docx_write(path, content=None, title=None, subtitle=None, blocks=None, author=None)` accepts Markdown `content` or structured `blocks` (heading, paragraph, bullets, numbered, table, image, quote, code, rule, page_break); pictures (PNG/JPEG/GIF files): `{'type': 'image', 'path': 'shot.png', 'caption': '...', 'width_cm': 12}` or `![caption](shot.png)` on its own Markdown line. To change an existing .docx (translate it, fill in a form, correct it) and keep its formatting, never edit its XML: `docx_read(path, segments=True)` returns `'segments': [{'id', 'text', ...}]` with all paragraphs, also of tables, headers and footnotes, then `docx_edit(path, out_path, replace={id: 'new text'}, find_replace={'old': 'new'})` puts the text back. Marks like `<1>word</1>` and `<2/>` in a text stand for formatting and objects: keep them around the matching words. Translate by reading the segments yourself and writing the new texts as a dict, in several cells for a long document (collect them in one variable). `pptx_read` returns `{'status': 'ok', 'slide_count': int, 'slides': [...]}`; `pptx_write(path, slides, title=None, author=None, theme='corporate')` takes `slides` dicts (title, subtitle, layout='title'|'content'|'section', bullets, body, paragraphs, table, left/right, notes; themes: 'corporate', 'dark', 'minimal'). `pdf_read(path, max_chars=100000, pages=None, first_page=None, last_page=None)` returns `{'status': 'ok', 'page_count': int, 'text': str, ...}`. `pdf_extract_images(path, pages=None, first_page=None, last_page=None, max_images=30, out_dir=None, render=False, dpi=200)` returns `{'status': 'ok', 'page_count': int, 'images': [{'page': int, 'path': str, ...}]}`; It works for scanned and vector PDFs (CAD drawings, text as outlines): pages without text or a large picture are drawn; `render=True` draws any page as it looks, `clip=[left, top, right, bottom]` (fractions) only a part of them, `figures=True` gives each picture of the pages separately. `image_edit(path, out_path, crop=None, rotate=0, max_side=None)` crops, turns and shrinks PNG/JPEG. `pdf_write(path, content=None, title=None, blocks=None, page_size='A4', landscape=False, page_numbers=False)` creates a PDF from Markdown or the blocks of docx_write; `{'type': 'pdf', 'path': 'a.pdf', 'pages': '1-3'}` blocks join PDF files. To change an existing PDF, `pdf_texts(path, pages=None)` gives its lines with their boxes, and `pdf_edit(path, out_path, replace={old line: new line}, texts=[{'page', 'box', 'text', 'angle': 0, 'background': 'auto'}], images=None, pages=None)` writes over them (angle 90 reads from the bottom to the top, 270 from the top to the bottom), also over pages that are only a picture. `mail_read(path, save_dir=None)` reads an Outlook .msg or .eml letter and saves its attachments. `dwg_read(path, layer=None, layout=None, search=None)` reads the texts, dimensions, tables and block attributes of an AutoCAD .dwg/.dxf drawing. `dwg_edit(path, out_path, replace={old: new})` saves a copy with other texts, for example their translation. All Office/PDF helpers return `{'status': 'error', 'error': str}` on failure. Every helper exposes `__doc__` and works with `inspect.getdoc`/`inspect.getsource`. Prefer these helpers inside `execute_code` over installing third-party document packages via `terminal`."
            );
        }
        function["description"] = Value::String(text);
    }
    json!({"type": "function", "function": function})
}

/// Virtual source filename registered in `linecache` for `hermes_tools` helpers so
/// `inspect.getsource(...)` and `help(...)` work identically in CPython and RustPython.
pub(crate) const HERMES_TOOLS_FILE: &str = "<hermes_tools>";

/// Shared Python source for `hermes_tools` utilities and tool wrapper stubs (with docstrings).
pub(crate) fn hermes_tools_source(tools: &[&str]) -> String {
    const UTILS: &str = r#"def json_parse(text):
    """Parse JSON tolerant of control characters and a UTF-8 BOM (strict=False)."""
    if isinstance(text, str) and text.startswith("\ufeff"):
        text = text[1:]
    return json.loads(text, strict=False)


def shell_quote(s):
    """Shell-escape a string for safe interpolation into shell commands."""
    return shlex.quote(s)


def retry(fn, max_attempts=3, delay=2):
    """Retry a zero-arg callable up to max_attempts times with exponential backoff."""
    last_err = None
    for attempt in range(max_attempts):
        try:
            return fn()
        except Exception as e:
            last_err = e
            if attempt < max_attempts - 1:
                time.sleep(delay * (2 ** attempt))
    raise last_err


"#;

    const STUBS: [(&str, &str); 34] = [
        (
            "kb_save",
            r#"def kb_save(file_id):
    """Copy the original file of a knowledge base document into the current directory.

    Returns {'status', 'path', 'filename'}: open 'path' with docx_edit, xlsx_read and so on.
    """
    return _call('kb_save', {'file_id': file_id})


"#,
        ),
        (
            "kb_search",
            r#"def kb_search(queries=None, exact=None, limit=10, knowledge_ids=None):
    """Search the knowledge bases in several wordings at once and merge what is found.

    queries: questions or key words in different wordings (synonyms, other languages).
    exact: texts that must occur literally, such as numbers, codes and names.
    Returns {'status', 'passages': [{'source', 'file_id', 'text', 'found_by'}], 'lines': [...]}.
    """
    return _call('kb_search', {'queries': queries, 'exact': exact, 'limit': limit, 'knowledge_ids': knowledge_ids})


"#,
        ),
        (
            "kb_read",
            r#"def kb_read(file_id, find=None, around=1, limit=10):
    """Read a document of a knowledge base: all of its 'text', or with find=['words'] only
    the 'passages' that have these words in any form, with `around` paragraphs on each side."""
    return _call('kb_read', {'file_id': file_id, 'find': find, 'around': around, 'limit': limit})


"#,
        ),
        (
            "web_search",
            r#"def web_search(query, limit=5):
    """Search the web and return matching results for query (up to limit items)."""
    return _call('web_search', {'query': query, 'limit': limit})


"#,
        ),
        (
            "web_extract",
            r#"def web_extract(urls, char_limit=None):
    """Fetch and extract readable text content from one or more URLs."""
    return _call('web_extract', {'urls': urls, 'char_limit': char_limit})


"#,
        ),
        (
            "read_file",
            r#"def read_file(path, offset=1, limit=2000):
    """Read a workspace file with 1-based line offset and line limit."""
    return _call('read_file', {'path': path, 'offset': offset, 'limit': limit})


"#,
        ),
        (
            "write_file",
            r#"def write_file(path, content):
    """Atomically write UTF-8 text content to a file inside the workspace."""
    return _call('write_file', {'path': path, 'content': content})


"#,
        ),
        (
            "search_files",
            r#"def search_files(pattern, target='content', path='.', file_glob=None, limit=50, offset=0, output_mode='content', context=0, order='discovery'):
    """Search file contents (target='content') or filenames (target='files') in the workspace."""
    return _call('search_files', {'pattern': pattern, 'target': target, 'path': path, 'file_glob': file_glob, 'limit': limit, 'offset': offset, 'output_mode': output_mode, 'context': context, 'order': order})


"#,
        ),
        (
            "patch",
            r#"def patch(path=None, old_string=None, new_string=None, replace_all=False, mode='replace'):
    """Replace exact text inside a workspace file (set replace_all=True to replace all matches)."""
    return _call('patch', {'path': path, 'old_string': old_string, 'new_string': new_string, 'replace_all': replace_all, 'mode': mode})


"#,
        ),
        (
            "terminal",
            r#"def terminal(command, timeout=None, workdir=None):
    """Run a shell command through the approval-gated terminal tool."""
    return _call('terminal', {'command': command, 'timeout': timeout, 'workdir': workdir})


"#,
        ),
        (
            "vision_analyze",
            r#"def vision_analyze(image_url, question='Describe this image in detail.', region=None, quick=False):
    """Analyze a local image path, data URL, or http(s) URL with the configured vision LLM.

    Returns {'success': True, 'analysis': str} (or an error dict on failure).
    Use region=[x1, y1, x2, y2] to crop before OCR. quick=True answers without reasoning, many
    times faster: use it to read the text of scans and pictures.
    """
    return _call('vision_analyze', {'image_url': image_url, 'question': question, 'region': region, 'quick': quick or None})


"#,
        ),
        (
            "xlsx_read",
            r#"def xlsx_read(path, sheet=None, max_rows=5000):
    """Read sheets from an .xlsx/.xls/.xlsb/.ods workbook inside the workspace.

    Returns {'status': 'ok', 'path': str, 'sheet_names': [str], 'sheets': {name: [[cell, ...], ...]}, 'truncated': bool}
    (no 'content' key), or {'status': 'error', 'error': str} on failure.
    """
    return _call('xlsx_read', {'path': path, 'sheet': sheet, 'max_rows': max_rows})


"#,
        ),
        (
            "xlsx_write",
            r#"def xlsx_write(path, sheets=None, rows=None, data=None, sheet_name=None, headers=None, autofit=True, freeze_header=True):
    """Write a formatted .xlsx workbook inside the workspace.

    Args:
        path: Output .xlsx path inside the workspace.
        sheets: Dict {'Sheet1': [[...]]}, list of {'name', 'headers', 'rows', 'autofit', 'freeze_header'},
            or a 2D list of rows (uses sheet_name or 'Sheet1').
        rows / data: Shorthand 2D list of rows when sheets is omitted.
        sheet_name: Sheet name for shorthand or 2D-list mode (default 'Sheet1').
        headers: Optional header row list for shorthand or 2D-list mode.
        autofit: Auto-size columns (default True).
        freeze_header: Freeze the top row (default True).

    Strings starting with '=' are written as Excel formulas.
    Returns {'status': 'ok', 'path': str, 'sheets_written': int, 'rows_written': int}.
    """
    if sheets is None:
        sheet_rows = rows if rows is not None else data
        if sheet_rows is not None:
            spec = {'name': sheet_name or 'Sheet1', 'rows': sheet_rows, 'autofit': autofit, 'freeze_header': freeze_header}
            if headers is not None:
                spec['headers'] = headers
            sheets = [spec]
    elif isinstance(sheets, list) and sheets and isinstance(sheets[0], list):
        spec = {'name': sheet_name or 'Sheet1', 'rows': sheets, 'autofit': autofit, 'freeze_header': freeze_header}
        if headers is not None:
            spec['headers'] = headers
        sheets = [spec]
    return _call('xlsx_write', {'path': path, 'sheets': sheets, 'rows': rows, 'data': data, 'sheet_name': sheet_name, 'headers': headers})


"#,
        ),
        (
            "docx_read",
            r#"def docx_read(path, max_paragraphs=5000, segments=False):
    """Read paragraphs and tables from a .docx Word document inside the workspace.

    segments=True numbers all paragraphs for docx_edit and returns {'status': 'ok',
    'segments': [{'id': int, 'text': str, 'where': 'table', 'style': str, 'marks': {'1': 'bold'}}],
    'segment_count': int, 'truncated': bool}. Otherwise
    returns {'status': 'ok', 'path': str, 'paragraphs': [str], 'tables': [...], 'paragraph_count': int,
    'table_count': int, 'truncated': bool}, or {'status': 'error', 'error': str} on failure.
    """
    return _call('docx_read', {'path': path, 'max_paragraphs': max_paragraphs, 'segments': segments})


"#,
        ),
        (
            "docx_write",
            r#"def docx_write(path, content=None, title=None, subtitle=None, blocks=None, author=None):
    """Create a formatted .docx Word document inside the workspace.

    Args:
        path: Output .docx path inside the workspace.
        content: Optional Markdown string or list of structured block dicts.
        title: Optional document title heading.
        subtitle: Optional document subtitle.
        blocks: Optional list of block dicts: heading, paragraph, bullets, numbered,
            table, image, quote, code, rule, page_break. A picture is
            {'type': 'image', 'path': 'shot.png', 'caption': None, 'alt': None,
            'width_cm': None, 'align': 'center'}; in Markdown, a line `![caption](shot.png)`.
            PNG, JPEG and GIF files work; large ones are scaled to the page.
        author: Optional author metadata (default 'Hermes').

    Returns {'status': 'ok', 'path': str, 'blocks_written': int, 'images_written': int}.
    """
    return _call('docx_write', {'path': path, 'content': content, 'title': title, 'subtitle': subtitle, 'blocks': blocks, 'author': author})


"#,
        ),
        (
            "docx_edit",
            r#"def docx_edit(path, out_path, replace=None, find_replace=None):
    """Change text in an existing .docx and keep everything else: styles, tables, pictures, headers.

    For a translation, a filled-in form or corrections. Never edit the XML by hand.

    Args:
        path: The document.
        out_path: The new document.
        replace: {id: new text} with the ids of docx_read(path, segments=True). Numbered marks
            in a text keep formatting: <1>words</1> is text formatted differently, <2/> is an
            object such as a picture or a footnote. Keep the marks around the matching words.
        find_replace: {'find': 'replacement'}, in all paragraphs not named in replace.

    Returns {'status': 'ok', 'path': str, 'segments_changed': int, 'segments_unchanged': int,
    'unchanged_ids': [int], 'replacements': int, 'not_found': [str], 'warnings': [str]}. If a mark
    or an id is wrong, nothing is written and 'error' names the segments.
    """
    return _call('docx_edit', {'path': path, 'out_path': out_path, 'replace': replace, 'find_replace': find_replace})


"#,
        ),
        (
            "pptx_read",
            r#"def pptx_read(path, max_slides=200):
    """Read slide text, tables, and speaker notes from a .pptx file inside the workspace.

    Returns {'status': 'ok', 'path': str, 'slide_count': int, 'slides': [...], 'truncated': bool},
    or {'status': 'error', 'error': str} on failure.
    """
    return _call('pptx_read', {'path': path, 'max_slides': max_slides})


"#,
        ),
        (
            "pptx_write",
            r#"def pptx_write(path, slides, title=None, author=None, theme=None):
    """Create a formatted 16:9 .pptx PowerPoint presentation inside the workspace.

    Args:
        path: Output .pptx path inside the workspace.
        slides: Non-empty list of slide dicts or Markdown strings. Slide dict keys:
            title (str), subtitle (str), layout ('title'|'content'|'section'),
            bullets ([str]), body (str, split on blank lines), paragraphs ([str]),
            table ({'headers': [...], 'rows': [[...]]} or [[...]]),
            left / right (column spec: dict with title/bullets/body/paragraphs, list, or str),
            notes (speaker notes str).
        title: Optional presentation metadata title (defaults to first slide title).
        author: Optional author metadata (default 'Hermes').
        theme: Optional color theme: 'corporate' (default), 'dark', or 'minimal'.

    Returns {'status': 'ok', 'path': str, 'slides_written': int}.
    """
    return _call('pptx_write', {'path': path, 'slides': slides, 'title': title, 'author': author, 'theme': theme})


"#,
        ),
        (
            "pdf_read",
            r#"def pdf_read(path, max_chars=100000, pages=None, first_page=None, last_page=None, start_page=None, end_page=None):
    """Extract text from a .pdf file inside the workspace.

    Optional page filtering: pass pages as a list of 1-based page numbers, range(...),
    or string range like '1-5' / '1,3,5-7', or first_page/last_page (start_page/end_page).
    Returns {'status': 'ok', 'path': str, 'page_count': int, 'text': str, 'chars': int,
    'truncated': bool} (plus needs_ocr=True and hint for PDFs without a text layer, scanned or vector), or
    {'status': 'error', 'error': str} on failure.
    """
    if pages is None:
        lo = first_page if first_page is not None else start_page
        hi = last_page if last_page is not None else end_page
        if lo is not None or hi is not None:
            lo = int(lo) if lo is not None else 1
            hi = int(hi) if hi is not None else lo + 49
            pages = list(range(lo, hi + 1))
    elif isinstance(pages, range):
        pages = list(pages)
    return _call('pdf_read', {'path': path, 'max_chars': max_chars, 'pages': pages, 'first_page': first_page, 'last_page': last_page, 'start_page': start_page, 'end_page': end_page})


"#,
        ),
        (
            "dwg_edit",
            r#"def dwg_edit(path, out_path, replace, font='Arial', encoding=None):
    """Replace texts of an AutoCAD drawing (.dwg or .dxf), e.g. with their translation.

    replace={old: new}: whole texts exactly as dwg_read gives them ('text' of texts and dimensions,
    table cells, attribute values); all copies are replaced, also inside blocks. Everything else
    stays as it was. A new text longer than the old one is condensed to 60% at most.
    font is used where the CAD font may have no letters of the new language.
    Returns {'status': 'ok', 'path', 'replaced', 'not_found': [...], 'condensed', 'too_long': [...]}:
    give 'too_long' texts a shorter wording.
    """
    return _call('dwg_edit', {'path': path, 'out_path': out_path, 'replace': replace, 'font': font, 'encoding': encoding})


"#,
        ),
        (
            "image_edit",
            r#"def image_edit(path, out_path, crop=None, rotate=0, max_side=None):
    """Crop, turn or shrink a PNG or JPEG picture and save it as PNG (in this order).

    crop=[left, top, right, bottom] in pixels; rotate=90, 180 or 270 degrees clockwise;
    max_side: the largest width or height in pixels.
    Returns {'status': 'ok', 'path', 'width', 'height', 'bytes'}.
    """
    return _call('image_edit', {'path': path, 'out_path': out_path, 'crop': crop, 'rotate': rotate, 'max_side': max_side})


"#,
        ),
        (
            "pdf_texts",
            r#"def pdf_texts(path, pages=None, max_items=1000):
    """Read the lines of text of a PDF with their places, for pdf_edit.

    Returns {'status': 'ok', 'page_count', 'pages': [{'page', 'width', 'height'}],
    'texts': [{'page', 'text', 'box': [left, top, right, bottom], 'size', 'angle'?}],
    'pages_without_text'?, 'drawn'?, 'truncated', 'note'?}. 'drawn' gives the places of lines whose
    letters are drawn as outlines (CAD, "Print to PDF"); 'note' says how to read and replace them.
    box is in fractions of the page from 0 to 1, size
    in points, angle in degrees counterclockwise (90 reads from the bottom to the top, 270 from the
    top to the bottom). Use pdf_read for plain text.
    """
    if isinstance(pages, range):
        pages = list(pages)
    return _call('pdf_texts', {'path': path, 'pages': pages, 'max_items': max_items})


"#,
        ),
        (
            "pdf_labels",
            r#"_PDF_LABELS = {}


def _pdf_ask(sheets, question, seconds):
    """What the vision model says about every sheet: (ids of the sheet, {id: answer}), or an error."""
    import re
    started = time.monotonic()
    for sheet in sheets:
        if time.monotonic() - started > seconds:
            return
        reply = vision_analyze(sheet['path'], question, quick=True)
        if not reply.get('success'):
            yield sheet['ids'], str(reply.get('error') or 'no answer')
            return
        said = {}
        for line in str(reply.get('analysis') or '').splitlines():
            found = re.match(r'[^\w]*(\d+)[^\w]*?\s*[:.|]\s*(.*)', line)
            if found and int(found.group(1)) in sheet['ids']:
                said[int(found.group(1))] = found.group(2).strip().strip('`').strip()
        yield sheet['ids'], said


def _pdf_directions(path, known, wanted):
    """The pixels of a scan do not say where its lines begin: look at them both ways round."""
    places, groups, every = known['places'], {}, {}
    for n in wanted:
        item = places[n]
        if item.get('scan') and n not in known['seen']:
            groups.setdefault((item['page'], item.get('angle', 0)), []).append(n)
            every[item['page']] = every.get(item['page'], 0) + 1
    long = lambda n: -max(places[n]['box'][2] - places[n]['box'][0], places[n]['box'][3] - places[n]['box'][1])
    some, alone = {}, set()
    for key, ids in groups.items():
        if key in known['seen']:
            continue
        # Most lines of a page stand alike. The few others may be turned either way.
        if len(ids) * 2 < every[key[0]] and len(ids) <= 40:
            alone.add(key)
            some[key] = ids
        else:
            some[key] = sorted(ids, key=long)[:7]
    question = (
        'Every red number has two pictures of the same line of text, on the left and on the right of the '
        'vertical red line. One of them stands upright, the other is upside down (turned by 180 degrees). '
        'For every number write one line "number: left" or "number: right": the side that is upright and '
        'can be read. Write nothing else.')
    votes = {n: 0 for ids in some.values() for n in ids}
    # The model is not always right, above all with short lines: ask again, with the sides exchanged.
    for turn in range(3):
        ask = []
        for key, ids in some.items():
            if key in alone:
                ask += [n for n in ids if abs(votes[n]) < 2]
            elif abs(sum(votes[n] for n in ids)) < 0.7 * len(ids):
                ask += ids
        if not ask:
            break
        sides = ([], [])
        for at, n in enumerate(ask):
            item = {'id': n, 'page': places[n]['page'], 'box': places[n]['box'], 'angle': places[n].get('angle', 0)}
            over = {**item, 'angle': (item['angle'] + 180) % 360}
            swap = (at + turn) % 2
            sides[swap].append(item)
            sides[1 - swap].append(over)
        order = {n: at for at, n in enumerate(ask)}
        for side in sides:
            side.sort(key=lambda item: order[item['id']])
        cut = _call('pdf_sheets', {'path': path, 'after': path, 'old_items': sides[0], 'items': sides[1]})
        for ids, said in _pdf_ask(cut.get('sheets', []), question, 60):
            if isinstance(said, str):
                return
            for n, word in said.items():
                word = word.strip(' ."').lower()
                if n in order and word in ('left', 'right'):
                    # Is the line as it was found the wrong way round?
                    votes[n] += 1 if (word == 'right') != bool((order[n] + turn) % 2) else -1

    def over(n):
        places[n]['angle'] = (places[n].get('angle', 0) + 180) % 360

    most = {}
    for key, ids in some.items():
        if key in alone:
            continue
        known['seen'].update([key, (key[0], (key[1] + 180) % 360)])
        wrong = sum(votes[n] for n in ids) > 0
        most[key[0]] = (key[1] + 180 * wrong) % 360
        if wrong:
            for n, item in places.items():
                if item.get('scan') and (item['page'], item.get('angle', 0)) == key and n not in known['text']:
                    over(n)
    for key in alone:
        for n in some[key]:
            known['seen'].add(n)
            # On a drawing they usually read upwards, seen from the other lines.
            usual = key[0] in most and (most[key[0]] + 90) % 360 != key[1]
            if votes[n] > 0 or votes[n] == 0 and usual:
                over(n)


def pdf_labels(path, pages=None):
    """Read every line of text of a PDF drawing or page and number it, for pdf_translate.

    Also reads scans and letters drawn as outlines (CAD, "Print to PDF"): each line is cut out, turned upright
    and read by the vision model. Numbers and dimensions are left out of the list.
    Returns {'status': 'ok', 'labels': [{'id', 'page', 'text'}], 'numbers': int, 'more'?: True,
    'unread'?: [ids], 'note'?}. With 'more' call it again: it goes on where it stopped, and 'labels'
    has all that have been read so far.
    """
    got = _call('pdf_texts', {'path': path, 'max_items': 20000})
    if got.get('status') != 'ok':
        return got
    places = dict(enumerate(got['texts'] + got.get('drawn', []), 1))
    size = {p['page']: (p['width'], p['height']) for p in got['pages']}
    known = _PDF_LABELS.get(path)
    if not known or known['version'] != got['version']:
        known = {'version': got['version'], 'places': places, 'size': size, 'turned': set(), 'seen': set(), 'tries': {},
                 'text': {n: item['text'] for n, item in places.items() if 'text' in item}}
        _PDF_LABELS[path] = known
    places = known['places']
    if isinstance(pages, int):
        pages = [pages]
    elif isinstance(pages, str):
        ranges = [part.split('-') for part in pages.split(',') if part.strip()]
        pages = [n for part in ranges for n in range(int(part[0]), int(part[-1]) + 1)]
    wanted = {n for n, item in places.items() if pages is None or item['page'] in pages}
    out = {'status': 'ok', 'path': path, 'page_count': got['page_count']}
    if got.get('warning'):
        out['warning'] = got['warning']
    left = [n for n in sorted(wanted) if n not in known['text'] and known['tries'].get(n, 0) < 2]
    if left and 'vision_analyze' not in globals():
        out['note'] = 'some text is drawn as outlines or is a picture and there is no vision model to read it'
    elif left:
        _pdf_directions(path, known, left)
        items = [{'id': n, 'page': places[n]['page'], 'box': places[n]['box'],
                  'angle': places[n].get('angle', 0)} for n in left]
        cut = _call('pdf_sheets', {'path': path, 'items': items})
        if cut.get('status') != 'ok':
            return cut
        question = (
            'The picture shows numbered pieces cut out of a drawing, in one or two columns. For every red '
            'number write one line "number: text" with exactly what is written to the right of it, in the '
            'original language and script, without a translation. If a piece is upside down, write '
            '"number: !text". If it is a part of the drawing and not text, write "number: -". '
            'Do not skip numbers and do not write anything else.')
        done = 0
        for ids, said in _pdf_ask(cut['sheets'], question, 200):
            if isinstance(said, str):
                out['note'] = f'the vision model failed: {said}'
                break
            done += 1
            for n in ids:
                known['tries'][n] = known['tries'].get(n, 0) + 1
                text = said.get(n)
                if text is None:
                    continue
                if text.startswith('!'):
                    text = text[1:].strip()
                    # What is said about the direction of a scan has been asked with more care.
                    if not places[n].get('scan'):
                        known['turned'].add(n)
                known['text'][n] = '' if text in ('-', '\u2013', '\u2014') else text
        if done < len(cut['sheets']):
            out['more'] = True
    texts = known['text']
    out['labels'] = [{'id': n, 'page': places[n]['page'], 'text': texts[n]} for n in sorted(wanted)
                     if any(c.isalpha() for c in texts.get(n, ''))]
    out['numbers'] = sum(1 for n in wanted if texts.get(n) and not any(c.isalpha() for c in texts[n]))
    unread = [n for n in sorted(wanted) if n not in texts]
    if unread and not out.get('more'):
        out['unread'] = unread
    if got.get('pages_without_text') and not got.get('drawn'):
        out['note'] = 'pages %s are pictures: read them with pdf_extract_images and vision_analyze' % (
            got['pages_without_text'],)
    if out.get('more'):
        print('[pdf_labels: not all is read yet, call pdf_labels again with the same path]')
    elif out['labels']:
        print('[pdf_labels: to translate, write the new texts yourself and call pdf_translate(path, out_path, '
              '{id: new text}). It knows the places, covers the old text and checks the result; no pictures, '
              'crops or coordinates are needed]')
    return out


"#,
        ),
        (
            "pdf_translate",
            r#"def pdf_translate(path, out_path, translated, check=True, font=None):
    """Save a copy of a PDF with other texts in the place of the labels that pdf_labels has listed.

    translated={id: new text}, or {old text: new text} for all labels with this text. Place, size,
    direction and background are taken from the drawing. Leave out what stays as it is; '' erases a label.
    check=True lets the vision model read every new text on the finished pages.
    Returns {'status': 'ok', 'path', 'changed': int, 'too_long': [...], 'not_translated': [{'id',
    'text'}], 'not_found': [...], 'problems': [{'id', 'text', 'problem', 'read'?}], 'look'?: [pictures of
    these places, before and after], 'unchecked'?: [ids],
    'unread'?: [ids that pdf_labels has not read]}. The same text is replaced everywhere it stands.
    Correct the problems and call it again with the same path and all the texts.
    """
    import os
    if os.path.abspath(path) == os.path.abspath(out_path):
        return {'status': 'error', 'error': 'out_path must be another file: the original is needed to correct the texts'}
    now = _call('pdf_texts', {'path': path, 'max_items': 1})
    if now.get('status') != 'ok':
        return now
    known = _PDF_LABELS.get(path)
    if not known or known['version'] != now['version']:
        # The ids of another version of the file would point to other places.
        read = pdf_labels(path)
        if read.get('status') != 'ok':
            return read
        known = _PDF_LABELS[path]
    places, old = known['places'], known['text']
    plain = lambda text: ' '.join(str(text).split())
    by_text = {}
    for n, text in old.items():
        by_text.setdefault(plain(text), []).append(n)
    new, not_found = {}, []
    for key, text in translated.items():
        if str(key).strip().isdigit() and int(key) in places:
            new[int(key)] = plain(text)
        elif plain(key) in by_text:
            for n in by_text[plain(key)]:
                new.setdefault(n, plain(text))
        else:
            not_found.append(key)
    new = {n: text for n, text in new.items() if text != plain(old.get(n, ''))}
    if not new:
        return {'status': 'error', 'error': 'nothing to change: take the ids or the texts from pdf_labels',
                'not_found': not_found[:50]}
    replace, texts = {}, []
    for n, text in new.items():
        item = dict(places[n])
        if 'text' in item:
            replace[item['text']] = text
            continue
        if n in known['turned']:
            item['angle'] = (item.get('angle', 0) + 180) % 360
        texts.append({**item, 'text': text})
    done = _call('pdf_edit', {'path': path, 'out_path': out_path, 'replace': replace, 'texts': texts,
                              'images': None, 'pages': None, 'font': font})
    if done.get('status') != 'ok':
        return done
    hieroglyphs = lambda text: any('\u2e80' <= c <= '\u9fff' or '\uac00' <= c <= '\ud7a3' for c in text)
    foreign = any(hieroglyphs(old.get(n, '')) for n in new)
    same = {old.get(n) for n in new if 'text' in places[n]}
    rest = [{'id': n, 'text': text} for n, text in sorted(old.items()) if n not in new and text not in same
            and (hieroglyphs(text) if foreign else sum(c.isalpha() for c in text) > 2)]
    out = {'status': 'ok', 'path': out_path, 'changed': len(new), 'too_long': done.get('too_long', []),
           'not_translated': rest[:100], 'not_found': not_found[:50], 'problems': []}
    if len(rest) > 100:
        out['not_translated_count'] = len(rest)
    unread = [n for n in places if n not in old]
    if unread:
        out['unread'] = unread[:100]
        out['unread_count'] = len(unread)
    notes = [note for note in done.get('notes', []) if 'painted over' not in note]
    if notes:
        out['notes'] = notes
    for one, other in done.get('overlaps', []):
        out['problems'] += [{'id': n, 'text': new[n], 'problem': f'it overlaps the new text {other!r}'} for n in new if new[n] == one][:1]
    if not check or 'vision_analyze' not in globals():
        return out
    items = []
    for n in sorted(n for n in new if new[n]):
        item = places[n]
        turn = 180 if n in known['turned'] else 0
        items.append({'id': n, 'page': item['page'], 'box': item['box'], 'angle': item.get('angle', 0) + turn,
                      'length': len(new[n]) * item['size'] * 0.6})
    cut = _call('pdf_sheets', {'path': out_path, 'items': items})
    if cut.get('status') != 'ok':
        out['unchecked'] = sorted(n for n in new if new[n])
        return out
    question = (
        'The picture shows numbered pieces cut out of a drawing, in one or two columns. For every red number '
        'write one line "number: text" with exactly what can be read to the right of it, letter by letter, '
        'without a translation. If a piece is upside down, write "number: !text". If letters lie over other '
        'letters so that they cannot be read, write "number: -". Do not skip numbers and do not write '
        'anything else.')

    def letters(text):
        # Letters of different alphabets that look the same.
        same = dict(zip('авекмнорстухіjѕ', 'abekmhopctyxijs'))
        return ''.join(same.get(c, c) for c in str(text).lower() if c.isalnum())

    def is_read(wanted, seen):
        # The end of a neighbouring text may be on the piece too.
        import difflib
        wanted, seen = letters(wanted), letters(seen)
        if not wanted or wanted in seen:
            return True
        blocks = difflib.SequenceMatcher(None, wanted, seen, False).get_matching_blocks()
        return sum(block.size for block in blocks) >= 0.75 * len(wanted)

    seen = set()
    for ids, said in _pdf_ask(cut['sheets'], question, 150):
        if isinstance(said, str):
            break
        for n in ids:
            if n not in said:
                continue
            seen.add(n)
            if said[n].startswith('!'):
                out['problems'].append({'id': n, 'text': new[n], 'problem': 'it seems to be upside down'})
            elif not is_read(new[n], said[n]):
                out['problems'].append({'id': n, 'text': new[n], 'problem': 'it cannot be read on the page', 'read': said[n]})
    if out['problems']:
        named = {p['id'] for p in out['problems']}
        again = _call('pdf_sheets', {'path': path, 'after': out_path, 'items': [i for i in items if i['id'] in named]})
        out['look'] = [sheet['path'] for sheet in again.get('sheets', [])]
    unchecked = [n for n in sorted(new) if new[n] and n not in seen]
    if unchecked:
        out['unchecked'] = unchecked
    elif not (out['problems'] or out['too_long'] or rest or unread):
        print(f'[pdf_translate: {out_path} is ready. All {len(new)} new texts were read again on its pages and are right, '
              'the old ones are covered. Tell the user; no pictures or more checks are needed]')
    else:
        print('[pdf_translate: only what problems, too_long, not_translated and unread name needs a change, '
              'all the other texts were read again on the pages and are right]')
    return out


"#,
        ),
        (
            "pdf_tables",
            r#"def pdf_tables(path, out_path=None, pages=None, join=True):
    """Take the tables out of a PDF: specifications, title blocks, price lists, reports.

    out_path='tables.xlsx' saves them to Excel, a sheet for each table, with numbers as numbers.
    join=True makes one table of a table that goes on over several pages. Cells whose letters are
    drawn as outlines (CAD) are read by the vision model. In merged cells the text stands in the first.
    Returns {'status': 'ok', 'tables': [{'page', 'pages'?, 'box', 'rows': [[...]], 'ruled': bool}],
    'path'?, 'unread'?: int, 'note'?}. ruled=False: a table without lines, found by its columns; check it.
    """
    got = _call('pdf_tables', {'path': path, 'pages': pages})
    if got.get('status') != 'ok':
        return got
    tables, cells = got['tables'], {}
    for table in tables:
        for cell in table.pop('drawn'):
            cells[len(cells) + 1] = (table, cell)
    notes = []
    if cells and 'vision_analyze' not in globals():
        notes.append('the letters of %d cells are drawn as outlines and there is no vision model to read them' % len(cells))
        unread = len(cells)
    elif cells:
        items = [{'id': n, 'page': table['page'], 'box': cell['box']} for n, (table, cell) in cells.items()]
        cut = _call('pdf_sheets', {'path': path, 'items': items})
        if cut.get('status') != 'ok':
            return cut
        question = (
            'The picture shows numbered cells of a table, in one or two columns. For every red number write one '
            'line "number: text" with exactly what is written in the cell to the right of it, in the original '
            'language, without a translation. Join several lines of a cell with a space. Lines at the edges '
            'are borders of the cell. If a cell has no text, write "number: -". Do not skip numbers and do '
            'not write anything else.')
        read = set()
        for ids, said in _pdf_ask(cut['sheets'], question, 200):
            if isinstance(said, str):
                notes.append(f'the vision model failed: {said}')
                break
            for n, text in said.items():
                read.add(n)
                table, cell = cells[n]
                table['rows'][cell['row']][cell['column']] = '' if text in ('-', '\u2013', '\u2014') else text
        unread = len(cells) - len(read)
    else:
        unread = 0
    # Pictures in cells leave empty rows and columns behind.
    for table in tables:
        table['rows'] = [row for row in table['rows'] if any(row)]
        used = [n for n in range(len(table['columns']) - 1) if any(row[n] for row in table['rows'])]
        table['rows'] = [[row[n] for n in used] for row in table['rows']]
        table['columns'] = [table['columns'][n] for n in used] + table['columns'][-1:]
    joined = []
    for table in tables:
        if len(table['rows']) < 2 and not (joined and table['rows']):
            continue
        last = joined[-1] if joined else None
        if (join and last and table['page'] == last.get('pages', [last['page']])[-1] + 1
                and last['ruled'] == table['ruled'] and len(last['columns']) == len(table['columns'])
                and all(abs(a - b) < 0.015 for a, b in zip(last['columns'], table['columns']))):
            rows = table['rows']
            if rows[0] == last['rows'][0]:
                rows = rows[1:]
            last['rows'] += rows
            last['pages'] = last.get('pages', [last['page']]) + [table['page']]
        elif len(table['rows']) > 1:
            joined.append(table)
    for table in joined:
        del table['columns']
    out = {'status': 'ok', 'tables': joined}
    if unread:
        out['unread'] = unread
    if got.get('pages_without_text'):
        notes.append('pages %s are pictures: read them with pdf_extract_images and vision_analyze' % (
            got['pages_without_text'],))
    if out_path and joined:
        import re

        def value(text):
            plain = text.replace('\u00a0', '').replace(' ', '')
            if re.fullmatch(r'-?(0|[1-9]\d{0,14})', plain) and (plain == text or re.fullmatch(r'-?\d{1,3}([ \u00a0]\d{3})+', text)):
                return int(plain)
            if re.fullmatch(r'-?(0|[1-9]\d{0,11})(\.\d{1,6}|,\d{1,2}|,\d{4,6})', plain) and (
                    plain == text or re.fullmatch(r'-?\d{1,3}([ \u00a0]\d{3})*[.,]\d+', text)):
                return float(plain.replace(',', '.'))
            # A formula of the PDF must not run in Excel.
            return ' ' + text if text.startswith('=') else text

        sheets = [{'name': f"{n}, page {table['page']}", 'rows': [[value(cell) for cell in row] for row in table['rows']]}
                  for n, table in enumerate(joined, 1)]
        saved = xlsx_write(out_path, sheets=sheets)
        if saved.get('status') != 'ok':
            return saved
        out['path'] = out_path
    if not joined:
        notes.append('no tables were found')
    if notes:
        out['note'] = '; '.join(notes)
    return out


"#,
        ),
        (
            "pdf_compare",
            r#"def pdf_compare(old, new, out_path=None, describe=True):
    """Find everything that is different between two versions of a PDF: a drawing, a contract.

    The pages are compared as they are seen, so letters drawn as outlines, lines and pictures count
    too. Added, removed and moved pages are found. out_path='changes.pdf' saves the new version with
    numbered frames: red changed, green added, orange removed.
    describe=True lets the vision model say what has changed where the texts do not tell it.
    Returns {'status': 'ok', 'changes': [{'id', 'page', 'kind': 'changed'|'added'|'removed', 'box',
    'was'?, 'now'?, 'what'?}], 'same_pages': int, 'added_pages'?, 'removed_pages'?, 'path'?,
    'look'?: [pictures of the changes, before and after]}. The same number is in the frame.
    """
    got = _call('pdf_compare', {'old': old, 'new': new})
    if got.get('status') != 'ok':
        return got
    changes = got['changes']
    if not changes:
        got['note'] = 'nothing that can be seen is different' if not (
            got.get('added_pages') or got.get('removed_pages')) else 'only whole pages are different'
        return got
    if out_path:
        colors = {'changed': '#dc0000', 'added': '#008a2e', 'removed': '#e07000'}
        frames = [{'page': c['page'], 'box': c['box'], 'color': colors[c['kind']], 'name': str(c['id'])} for c in changes]
        saved = _call('pdf_edit', {'path': new, 'out_path': out_path, 'replace': None, 'texts': None,
                                   'images': None, 'pages': None, 'font': None, 'frames': frames})
        if saved.get('status') != 'ok':
            return saved
        got['path'] = out_path
    DRAWING = 'lines or shapes'
    silent = [c for c in changes if not c.get('was') and not c.get('now')][:120]
    if silent:
        items = [{'id': c['id'], 'page': c['page'], 'box': c['box']} for c in silent]
        old_items = [{'id': c['id'], 'page': c.get('old_page', c['page']), 'box': c.get('old_box', c['box'])} for c in silent]
        cut = _call('pdf_sheets', {'path': old, 'after': new, 'items': items, 'old_items': old_items, 'tall': 300})
        got['look'] = [sheet['path'] for sheet in cut.get('sheets', [])]
        if describe and 'vision_analyze' in globals():
            question = (
                'Every row shows a place of a document: left of the thin red line as it was in the old version, right '
                'of it as it is in the new one. For every red number write one line "number: what has changed". '
                'If a text or a number has changed, write exactly "old text → new text". If lines or shapes of a '
                'drawing have changed and no text, write only "number: drawing". Do not skip numbers and do not write anything else.')
            for ids, said in _pdf_ask(cut.get('sheets', []), question, 150):
                if isinstance(said, str):
                    got['note'] = f'the vision model failed: {said}'
                    break
                for c in silent:
                    if said.get(c['id']):
                        c['what'] = said[c['id']]
            for c in silent:
                if c.get('what', '').strip(' .').lower() == 'drawing':
                    c['what'] = DRAWING
    for c in changes:
        c.pop('old_box', None)
    drawings = [c['id'] for c in silent if c.get('what') == DRAWING]
    if not got.get('truncated'):
        print(f'[pdf_compare: these {len(changes)} places are all that can be seen to differ, every other place of the '
          'pages was compared and is the same; no more comparing is needed.'
          + (f' Look with vision_analyze at {got["look"]} to say what the drawings at {drawings} show, before and after'
             if drawings else '') + ']')
    return got


"#,
        ),
        (
            "pdf_edit",
            r#"def pdf_edit(path, out_path, replace=None, texts=None, images=None, pages=None, font=None, frames=None):
    """Save a copy of a PDF with other texts, new texts or pictures over its pages. Lines and pictures
    of the pages stay as sharp as they were. Letters of any European language work: a font is built in.

    replace={old: new}: whole lines exactly as pdf_texts gives them, for example with their
    translation. A longer text takes the free space after the old one,
    then it is made narrower and smaller.
    texts=[{'page': 1, 'box': [left, top, right, bottom], 'text': '...', 'size': None, 'align': 'left',
    'angle': 0, 'color': '#000000', 'background': 'auto', 'bold': False}]: a text inside a box
    (fractions of the page from 0 to 1), broken into lines, as large as fits unless size is given.
    background 'auto' paints over what is there with the color of the page, also over letters drawn as
    outlines or in a picture; without it the page shows through. A color works too, such as '#ffffff'. 'angle' turns the text counterclockwise: 90 reads from the bottom to the top, as
    vertical dimensions do, 270 from the top to the bottom. For pages whose text is a picture or lines: find the boxes with vision_analyze.
    images=[{'page', 'box', 'path'}] puts a PNG or JPEG into a box, in proportion.
    pages=[3, 1] or '1-5' keeps only these pages, in this order.
    frames=[{'page', 'box', 'color': '#dc0000', 'name': '1'}] marks places with a frame and a short name.
    font: a .ttf file for scripts other than Latin, Cyrillic and Greek.
    Returns {'status': 'ok', 'path', 'page_count', 'replaced', 'added', 'not_found': [...],
    'condensed', 'too_long': [...], 'notes'?}: give 'too_long' texts a shorter wording.
    """
    if isinstance(pages, range):
        pages = list(pages)
    return _call('pdf_edit', {'path': path, 'out_path': out_path, 'replace': replace, 'texts': texts, 'images': images, 'pages': pages, 'font': font, 'frames': frames})


"#,
        ),
        (
            "pdf_write",
            r#"def pdf_write(path, content=None, title=None, blocks=None, page_size='A4', landscape=False, margin_cm=2.0, page_numbers=False, font=None):
    """Create a PDF from Markdown (content) or from the same blocks as docx_write takes.

    blocks: heading, paragraph, bullets, numbered, table {'headers': [...], 'rows': [[...]]}, image
    {'path', 'caption', 'width_cm'}, quote, code, rule, page_break; and {'type': 'pdf', 'path':
    'other.pdf', 'pages': '1-3'} puts pages of another PDF there: this is how files are joined.
    A font with Latin, Cyrillic and Greek letters is built in; font takes a .ttf file for others.
    Returns {'status': 'ok', 'path', 'page_count', 'blocks_written', 'images_written', 'notes'?}.
    """
    return _call('pdf_write', {'path': path, 'content': content, 'title': title, 'blocks': blocks, 'page_size': page_size, 'landscape': landscape, 'margin_cm': margin_cm, 'page_numbers': page_numbers, 'font': font})


"#,
        ),
        (
            "mail_read",
            r#"def mail_read(path, save_dir=None):
    """Read a letter saved from a mail program: Outlook .msg or .eml.

    Returns {'status': 'ok', 'subject', 'from', 'to': [...], 'cc'?, 'date', 'body',
    'attachments': [{'name', 'bytes', 'mime_type'?, 'inline'?, 'path'?}], 'attached_letters'?: [...]}.
    save_dir='folder' saves the attachments there and gives their 'path'. 'inline' marks pictures
    of the text itself, such as logos.
    """
    return _call('mail_read', {'path': path, 'save_dir': save_dir})


"#,
        ),
        (
            "dwg_read",
            r#"def dwg_read(path, layer=None, layout=None, search=None, max_items=5000, encoding=None):
    """Read what is written in an AutoCAD drawing (.dwg or .dxf), also inside blocks.

    Returns {'status': 'ok', 'version', 'units', 'layouts': [{'name', 'entities'}], 'layers': [...],
    'entities': {kind: count}, 'blocks': {name: count},
    'texts': [{'text', 'height', 'layer', 'layout', 'x', 'y', 'block'?}],
    'dimensions': [{'value', 'type', 'text'?, ...}], 'tables': [{'rows': [[str]], ...}],
    'inserts': [{'name', 'attributes': {tag: value}, ...}], 'truncated', 'notes'?}.
    Texts come line by line from the top of each layout. A table drawn with lines has no 'tables'
    entry: put it together from texts with close y (a row) and x (a column).
    layer, layout and search (part of a text, any case) limit the lists. encoding ('cp1251', 'gbk')
    corrects garbled texts of drawings that name a wrong code page.
    """
    return _call('dwg_read', {'path': path, 'layer': layer, 'layout': layout, 'search': search, 'max_items': max_items, 'encoding': encoding})


"#,
        ),
        (
            "pdf_extract_images",
            r#"def pdf_extract_images(path, pages=None, max_images=30, out_dir=None, output_dir=None, first_page=None, last_page=None, start_page=None, end_page=None, render=False, dpi=200, clip=None, figures=False):
    """Get page images (JPEG/PNG) from any PDF, scanned or vector, for vision_analyze.

    Takes the pictures inside the PDF (scans). Vector pages work too: pages with neither text nor a large picture (text drawn as
    outlines, as "Print to PDF" and CAD programs do) are drawn, marked with 'rendered': True.
    render=True draws all the pages as they look, for drawings, diagrams and layouts.
    clip=[left, top, right, bottom] draws only that part of the pages, in fractions from 0 to 1.
    figures=True gives each picture of the pages (chart, photo, diagram) as a separate file, to
    put into another document; charts drawn with lines need clip instead.

    Supports pages as a list of 1-based page numbers, range(...), or string range like '1-5',
    or alias kwargs first_page/last_page and start_page/end_page.
    Returns {'status': 'ok', 'page_count': int, 'images': [{'page': int, 'path': str, 'width': int, 'height': int, ...}]},
    or {'status': 'error', 'error': str} on failure.
    """
    if pages is None:
        lo = first_page if first_page is not None else start_page
        hi = last_page if last_page is not None else end_page
        if lo is not None or hi is not None:
            lo = int(lo) if lo is not None else 1
            hi = int(hi) if hi is not None else lo + int(max_images) - 1
            pages = list(range(lo, hi + 1))
    elif isinstance(pages, range):
        pages = list(pages)
    return _call('pdf_extract_images', {'path': path, 'pages': pages, 'max_images': max_images, 'out_dir': out_dir or output_dir, 'render': render, 'dpi': dpi, 'clip': clip, 'figures': figures})


"#,
        ),
        (
            "transcribe",
            r#"def transcribe(path, language=None, start=None, end=None):
    """Turn the speech of an audio or video file into text with times.

    Returns {'success': True, 'duration': float, 'times': 'exact' or 'approximate',
    'segments': [{'start': float, 'end': float, 'text': str}]}, times in seconds.
    """
    return _call('transcribe', {'path': path, 'language': language, 'start': start, 'end': end})


"#,
        ),
        (
            "video_frames",
            r#"def video_frames(path, times=None, every=None, out_dir=None, width=None, keep_similar=None):
    """Save frames of a video as JPEG pictures, a new one only when the screen has changed.

    Returns {'success': True, 'duration': float, 'frames': [{'time': float, 'until': float,
    'path': str}]}. The paths work in vision_analyze and docx_write as they are.
    out_dir: only when the user asks for the pictures themselves.
    """
    return _call('video_frames', {'path': path, 'times': times, 'every': every, 'out_dir': out_dir, 'width': width, 'keep_similar': keep_similar})


"#,
        ),
        (
            "http_request",
            r#"def http_request(url, method='GET', headers=None, body=None, body_b64=None, timeout=30):
    """Perform a policy-gated HTTP(S) request (SSRF/DNS-pin and blocklist enforced)."""
    return _call('http_request', {'url': url, 'method': method, 'headers': headers, 'body': body, 'body_b64': body_b64, 'timeout': timeout})


"#,
        ),
    ];
    let stubs: String = STUBS
        .iter()
        .filter(|(name, _)| {
            matches!(
                *name,
                "xlsx_read"
                    | "xlsx_write"
                    | "docx_read"
                    | "docx_write"
                    | "docx_edit"
                    | "pptx_read"
                    | "pptx_write"
                    | "pdf_read"
                    | "pdf_extract_images"
                    | "pdf_texts"
                    | "pdf_labels"
                    | "pdf_translate"
                    | "pdf_tables"
                    | "pdf_compare"
                    | "pdf_edit"
                    | "pdf_write"
                    | "mail_read"
                    | "dwg_read"
                    | "dwg_edit"
                    | "image_edit"
                    | "http_request"
            ) || tools.contains(name)
        })
        .map(|(_, source)| *source)
        .collect();
    format!("{UTILS}{stubs}")
}

/// The Python the subprocess kernel runs: the cell loop, and the `hermes_tools` module with
/// helpers and one function per tool the script may call.
fn build_kernel_source(connect_head: &str, tools: &[&str]) -> String {
    let tools_src = hermes_tools_source(tools);
    let tools_src_json =
        serde_json::to_string(&tools_src).expect("serialize hermes_tools Python source");
    let tools_file_json =
        serde_json::to_string(HERMES_TOOLS_FILE).expect("serialize hermes_tools filename");
    let exports = [
        "json_parse",
        "shell_quote",
        "retry",
        "xlsx_read",
        "xlsx_write",
        "docx_read",
        "docx_write",
        "docx_edit",
        "pptx_read",
        "pptx_write",
        "pdf_read",
        "pdf_extract_images",
        "pdf_labels",
        "pdf_translate",
        "pdf_tables",
        "pdf_compare",
        "pdf_texts",
        "pdf_edit",
        "pdf_write",
        "mail_read",
        "dwg_read",
        "dwg_edit",
        "image_edit",
        "http_request",
    ]
    .iter()
    .chain(tools.iter())
    .map(|name| format!("{name:?}"))
    .collect::<Vec<_>>()
    .join(", ");
    format!(
        "{connect_head}\n{KERNEL_BODY}\n_HERMES_TOOLS_FILE = {tools_file_json}\n_HERMES_TOOLS_SRC = {tools_src_json}\ntry:\n    import linecache as _linecache\n    _linecache.cache[_HERMES_TOOLS_FILE] = (len(_HERMES_TOOLS_SRC), None, _HERMES_TOOLS_SRC.splitlines(True), _HERMES_TOOLS_FILE)\nexcept Exception:\n    pass\nexec(compile(_HERMES_TOOLS_SRC, _HERMES_TOOLS_FILE, \"exec\"), globals())\n_EXPORTS = [{exports}]\n{KERNEL_TAIL}"
    )
}

#[cfg(unix)]
fn kernel_source(tools: &[&str]) -> String {
    build_kernel_source(KERNEL_FD3_CONNECT, tools)
}

#[cfg(any(windows, test))]
fn tcp_kernel_source(tools: &[&str]) -> String {
    build_kernel_source(KERNEL_TCP_CONNECT, tools)
}

#[cfg(unix)]
const KERNEL_FD3_CONNECT: &str = r#"
import contextlib, io, json, os, shlex, socket, sys, threading, time, traceback, types

_sock = socket.socket(fileno=3)
_reader = _sock.makefile("r", encoding="utf-8", newline="\n")
_LIMIT = 5000000
"#;

#[cfg(any(windows, test))]
const KERNEL_TCP_CONNECT: &str = r#"
import contextlib, io, json, os, shlex, socket, sys, threading, time, traceback, types

_port = int(os.environ.pop("_HERMES_KERNEL_PORT"))
_token = os.environ.pop("_HERMES_KERNEL_TOKEN")
_sock = socket.create_connection(("127.0.0.1", _port), timeout=10)
_sock.settimeout(None)
_sock.sendall((json.dumps({"type": "auth", "token": _token}) + "\n").encode("utf-8"))
del _port, _token
_reader = _sock.makefile("r", encoding="utf-8", newline="\n")
_LIMIT = 5000000
"#;

const KERNEL_BODY: &str = r#"
class _Capture(io.StringIO):
    def __init__(self, emit=None):
        super().__init__()
        self._emit = emit
        self._buf = ""
        self._last = 0.0

    def write(self, text):
        if self._emit and text:
            self._buf += text
            now = time.monotonic()
            if "\n" in self._buf or "\r" in self._buf or (len(self._buf) >= 120 and now - self._last >= 0.15):
                chunk = self._buf[-512:] if len(self._buf) > 512 else self._buf
                self._buf = ""
                if now - self._last >= 0.08 or "\n" in chunk:
                    self._last = now
                    try:
                        self._emit(chunk)
                    except Exception:
                        pass
        if self.tell() < _LIMIT:
            return super().write(text)
        return len(text)

    def flush_preview(self):
        if self._emit and self._buf:
            chunk = self._buf[-512:] if len(self._buf) > 512 else self._buf
            self._buf = ""
            try:
                self._emit(chunk)
            except Exception:
                pass


_SEND_LOCK = threading.Lock()
_CALL_LOCK = threading.Lock()


def _send(message):
    payload = (json.dumps(message, ensure_ascii=False) + "\n").encode("utf-8")
    with _SEND_LOCK:
        _sock.sendall(payload)


def _emit_output(text):
    _send({"type": "output", "text": text})


def _call(tool, args):
    with _CALL_LOCK:
        _send({"type": "call", "tool": tool, "args": args})
        line = _reader.readline()
        if not line or not line.strip():
            raise RuntimeError("the host closed the connection")
        try:
            parsed = json.loads(line)
        except ValueError as err:
            preview = line.strip()[:120]
            raise RuntimeError(f"invalid tool bridge reply for {tool}: {err} ({preview!r})")
        return parsed["value"]

"#;

const KERNEL_TAIL: &str = r#"
_module = types.ModuleType("hermes_tools", "Built-in Hermes tools and Office/PDF/HTTP helpers for execute_code.")
_module.__file__ = _HERMES_TOOLS_FILE
for _name in _EXPORTS:
    _obj = globals()[_name]
    if hasattr(_obj, "__module__"):
        try:
            _obj.__module__ = "hermes_tools"
        except Exception:
            pass
    setattr(_module, _name, _obj)
sys.modules["hermes_tools"] = _module

GLOBALS = {"__name__": "__main__", "__builtins__": __builtins__}
_paths = set()

for _line in _reader:
    _message = json.loads(_line)
    if _message.get("type") != "cell":
        continue
    _cwd = _message.get("cwd")
    try:
        os.chdir(_cwd)
        if _cwd not in _paths:
            _paths.add(_cwd)
            sys.path.insert(0, _cwd)
    except Exception:
        pass
    _out, _err = _Capture(_emit_output), _Capture(_emit_output)
    _status, _trace = "ok", ""
    try:
        with contextlib.redirect_stdout(_out), contextlib.redirect_stderr(_err):
            exec(compile(_message["code"], "<cell>", "exec"), GLOBALS)
    except SystemExit as _exit:
        _status, _trace = "exit", "SystemExit: " + repr(_exit.code)
    except BaseException:
        _status, _trace = "error", traceback.format_exc()
    _out.flush_preview()
    _err.flush_preview()
    _send({"type": "done", "status": _status, "stdout": _out.getvalue(),
           "stderr": _err.getvalue(), "traceback": _trace})
"#;

#[cfg(unix)]
struct UnixKernel {
    child: Child,
    pgid: i32,
    reader: BufReader<UnixOwnedReadHalf>,
    writer: UnixOwnedWriteHalf,
    /// What the kernel's processes wrote straight to the terminal's descriptors.
    raw: Arc<StdMutex<Vec<u8>>>,
    tools: Vec<&'static str>,
    cells: u64,
}

#[cfg(any(windows, test))]
struct TcpPythonKernel {
    child: Child,
    #[cfg(windows)]
    job: Arc<JobObject>,
    reader: BufReader<TcpOwnedReadHalf>,
    writer: TcpOwnedWriteHalf,
    /// What the kernel's processes wrote straight to stdout/stderr descriptors.
    #[cfg_attr(not(windows), allow(dead_code))]
    raw: Arc<StdMutex<Vec<u8>>>,
    tools: Vec<&'static str>,
    #[cfg_attr(not(windows), allow(dead_code))]
    cells: u64,
}

enum SessionKernel {
    #[cfg(unix)]
    Unix(Box<UnixKernel>),
    #[cfg(windows)]
    WindowsTcp(Box<TcpPythonKernel>),
    #[cfg(any(windows, feature = "embedded-python"))]
    Embedded(EmbeddedKernel),
    #[cfg(any(windows, feature = "embedded-python"))]
    EmbeddedProcess(Box<EmbeddedSubprocessKernel>),
}

impl SessionKernel {
    fn tools(&self) -> &[&'static str] {
        match self {
            #[cfg(unix)]
            Self::Unix(k) => &k.tools,
            #[cfg(windows)]
            Self::WindowsTcp(k) => &k.tools,
            #[cfg(any(windows, feature = "embedded-python"))]
            Self::Embedded(k) => &k.tools,
            #[cfg(any(windows, feature = "embedded-python"))]
            Self::EmbeddedProcess(k) => &k.tools,
        }
    }

    /// The memory limit this kernel runs under, in MB.
    fn memory_limit_mb(&self) -> Option<u64> {
        match self {
            #[cfg(any(windows, feature = "embedded-python"))]
            Self::EmbeddedProcess(k) => k.memory_bytes.map(|bytes| bytes / (1024 * 1024)),
            _ => None,
        }
    }

    fn increment_cells(&mut self) -> u64 {
        match self {
            #[cfg(unix)]
            Self::Unix(k) => {
                k.cells += 1;
                k.cells
            }
            #[cfg(windows)]
            Self::WindowsTcp(k) => {
                k.cells += 1;
                k.cells
            }
            #[cfg(any(windows, feature = "embedded-python"))]
            Self::Embedded(k) => {
                k.cells += 1;
                k.cells
            }
            #[cfg(any(windows, feature = "embedded-python"))]
            Self::EmbeddedProcess(k) => {
                k.cells += 1;
                k.cells
            }
        }
    }

    fn clear_raw(&self) {
        let raw = match self {
            #[cfg(unix)]
            Self::Unix(k) => Some(&k.raw),
            #[cfg(windows)]
            Self::WindowsTcp(k) => Some(&k.raw),
            #[cfg(any(windows, feature = "embedded-python"))]
            Self::Embedded(_) | Self::EmbeddedProcess(_) => None,
        };
        if let Some(raw) = raw {
            if let Ok(mut bytes) = raw.lock() {
                bytes.clear();
            }
        }
    }

    async fn take_raw_text(&self) -> String {
        let raw = match self {
            #[cfg(unix)]
            Self::Unix(k) => Some(&k.raw),
            #[cfg(windows)]
            Self::WindowsTcp(k) => Some(&k.raw),
            #[cfg(any(windows, feature = "embedded-python"))]
            Self::Embedded(_) | Self::EmbeddedProcess(_) => None,
        };
        if let Some(raw) = raw {
            // Let the reader catch up with what the processes wrote last.
            tokio::time::sleep(Duration::from_millis(30)).await;
            return raw
                .lock()
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default();
        }
        String::new()
    }
}

static KERNELS: LazyLock<Mutex<HashMap<String, SessionKernel>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
#[cfg(unix)]
static GROUPS: LazyLock<StdMutex<HashSet<i32>>> = LazyLock::new(|| StdMutex::new(HashSet::new()));
#[cfg(windows)]
static WIN_JOBS: LazyLock<StdMutex<Vec<Weak<JobObject>>>> =
    LazyLock::new(|| StdMutex::new(Vec::new()));

#[cfg(unix)]
fn kill_group(pgid: i32) {
    if let Some(pid) = rustix::process::Pid::from_raw(pgid) {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
}

/// Stop the group of a kernel that is let go, once: a group that was already stopped may have
/// given its number to somebody else.
#[cfg(unix)]
pub(crate) fn release_group(pgid: i32) {
    let held = GROUPS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&pgid);
    if held {
        kill_group(pgid);
    }
}

/// A cell that is dropped midway takes its kernel along, with whatever the cell had started.
#[cfg(unix)]
impl Drop for UnixKernel {
    fn drop(&mut self) {
        release_group(self.pgid);
    }
}

#[cfg(windows)]
impl Drop for TcpPythonKernel {
    fn drop(&mut self) {
        self.job.terminate();
    }
}

/// Stop every kernel this process started. Called when the process exits.
pub fn kill_all_kernels() {
    #[cfg(unix)]
    if let Ok(groups) = GROUPS.lock() {
        for pgid in groups.iter() {
            kill_group(*pgid);
        }
    }
    #[cfg(windows)]
    if let Ok(mut jobs) = WIN_JOBS.lock() {
        for weak in jobs.drain(..) {
            if let Some(job) = weak.upgrade() {
                job.terminate();
            }
        }
    }
}

/// End the kernel of a finished conversation (a subagent's).
pub(crate) async fn end_session(session: &str) {
    if let Some(kernel) = KERNELS.lock().await.remove(session) {
        discard_and_reap(kernel).await;
    }
}

async fn discard_and_reap(kernel: SessionKernel) {
    match kernel {
        #[cfg(unix)]
        SessionKernel::Unix(mut k) => {
            release_group(k.pgid);
            let _ = k.child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), k.child.wait()).await;
        }
        #[cfg(windows)]
        SessionKernel::WindowsTcp(mut k) => {
            k.job.terminate();
            let _ = k.child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), k.child.wait()).await;
        }
        #[cfg(any(windows, feature = "embedded-python"))]
        SessionKernel::Embedded(k) => {
            k.shutdown();
        }
        #[cfg(any(windows, feature = "embedded-python"))]
        SessionKernel::EmbeddedProcess(mut k) => {
            #[cfg(unix)]
            {
                release_group(k.pgid);
            }
            let _ = k.child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), k.child.wait()).await;
        }
    }
}

#[cfg(any(windows, feature = "embedded-python"))]
async fn spawn_embedded(
    tools: &[&'static str],
    directory: &Path,
    env: Vec<(String, String)>,
    profile_dir: Option<PathBuf>,
    limits: SandboxLimits,
) -> Result<SessionKernel, String> {
    if use_subprocess_worker() {
        if let Ok(exe) = std::env::current_exe() {
            let kernel =
                EmbeddedSubprocessKernel::spawn(&exe, tools, directory, env, profile_dir, limits)
                    .await?;
            #[cfg(unix)]
            if let Ok(mut groups) = GROUPS.lock() {
                groups.insert(kernel.pgid);
            }
            return Ok(SessionKernel::EmbeddedProcess(Box::new(kernel)));
        }
    }
    EmbeddedKernel::spawn_limited(tools, env, profile_dir, limits).map(SessionKernel::Embedded)
}

/// Memory of the embedded worker when `code_execution.max_memory_mb` is not set.
#[cfg(any(windows, feature = "embedded-python"))]
const DEFAULT_MAX_MEMORY_MB: u64 = 2048;

#[cfg(any(windows, feature = "embedded-python"))]
fn sandbox_limits(settings: &crate::terminal::TerminalSettings) -> SandboxLimits {
    let memory_mb = settings.code_max_memory_mb.unwrap_or(DEFAULT_MAX_MEMORY_MB);
    SandboxLimits {
        workspace_reads: settings.code_read_scope
            == Some(crate::terminal::CodeReadScope::Workspace),
        memory_bytes: (memory_mb > 0).then(|| memory_mb.saturating_mul(1024 * 1024)),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PythonEnginePolicy {
    Auto,
    Embedded,
    System,
}

fn parse_python_engine_policy(raw: &str) -> PythonEnginePolicy {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("embedded") || trimmed.eq_ignore_ascii_case("rustpython") {
        PythonEnginePolicy::Embedded
    } else if trimmed.eq_ignore_ascii_case("system") || trimmed.eq_ignore_ascii_case("cpython") {
        PythonEnginePolicy::System
    } else {
        PythonEnginePolicy::Auto
    }
}

/// Resolves the active Python engine policy with precedence:
/// 1. Non-empty `HERMES_PYTHON_ENGINE` in `env` (when provided)
/// 2. Non-empty `HERMES_PYTHON_ENGINE` in the process environment
/// 3. Non-empty `configured` (`code_execution.python_engine` or profile `.env`)
/// 4. [`PythonEnginePolicy::Auto`]
pub(crate) fn python_engine_policy(
    env: Option<&[(String, String)]>,
    configured: Option<&str>,
) -> PythonEnginePolicy {
    let from_env = env.and_then(|vars| {
        vars.iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("HERMES_PYTHON_ENGINE"))
            .map(|(_, value)| value.trim())
            .filter(|value| !value.is_empty())
    });
    if let Some(raw) = from_env {
        return parse_python_engine_policy(raw);
    }
    if let Ok(raw) = std::env::var("HERMES_PYTHON_ENGINE") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return parse_python_engine_policy(trimmed);
        }
    }
    if let Some(raw) = configured.map(str::trim).filter(|value| !value.is_empty()) {
        return parse_python_engine_policy(raw);
    }
    PythonEnginePolicy::Auto
}

#[cfg(windows)]
const STRICT_SYSTEM_PYTHON_MISSING_ERROR: &str = "No runnable system Python (python.exe/python3.exe) was found on PATH or in the active VIRTUAL_ENV / CONDA_PREFIX (Microsoft Store stubs under WindowsApps are ignored). Embedded RustPython fallback is disabled by HERMES_PYTHON_ENGINE=system (or code_execution.python_engine: system).";
#[cfg(not(windows))]
const STRICT_SYSTEM_PYTHON_MISSING_ERROR: &str = "No runnable system Python (python3) was found on PATH or in the active VIRTUAL_ENV / CONDA_PREFIX. Embedded RustPython fallback is disabled by HERMES_PYTHON_ENGINE=system (or code_execution.python_engine: system).";

#[cfg(not(any(windows, feature = "embedded-python")))]
const EMBEDDED_NOT_COMPILED_ERROR: &str = "Embedded RustPython is not compiled into this binary. Unset HERMES_PYTHON_ENGINE to use system python3, or rebuild with --features embedded-python.";
#[cfg(not(any(windows, feature = "embedded-python")))]
const AUTO_SYSTEM_PYTHON_MISSING_ERROR: &str =
    "No python3 was found on PATH (or in the active VIRTUAL_ENV / CONDA_PREFIX).";

#[derive(Debug, Eq, PartialEq)]
enum EngineSelection {
    System(PathBuf),
    #[cfg(any(windows, feature = "embedded-python"))]
    Embedded,
    Error(&'static str),
}

fn select_engine(env: &[(String, String)], configured: Option<&str>) -> EngineSelection {
    match python_engine_policy(Some(env), configured) {
        PythonEnginePolicy::Embedded => {
            #[cfg(any(windows, feature = "embedded-python"))]
            {
                EngineSelection::Embedded
            }
            #[cfg(not(any(windows, feature = "embedded-python")))]
            {
                EngineSelection::Error(EMBEDDED_NOT_COMPILED_ERROR)
            }
        }
        PythonEnginePolicy::System => match find_system_python(env) {
            Some(python) => EngineSelection::System(python),
            None => EngineSelection::Error(STRICT_SYSTEM_PYTHON_MISSING_ERROR),
        },
        PythonEnginePolicy::Auto => match find_system_python(env) {
            Some(python) => EngineSelection::System(python),
            None => {
                #[cfg(any(windows, feature = "embedded-python"))]
                {
                    EngineSelection::Embedded
                }
                #[cfg(not(any(windows, feature = "embedded-python")))]
                {
                    EngineSelection::Error(AUTO_SYSTEM_PYTHON_MISSING_ERROR)
                }
            }
        },
    }
}

/// Whether `execute_code` will use the embedded RustPython sandbox kernel for the given
/// environment (or the current process environment when `env` is `None`) and optional
/// `code_execution.python_engine` setting.
///
/// On Windows and on builds compiled with `--features embedded-python`, returns `true` when
/// `HERMES_PYTHON_ENGINE=embedded|rustpython` or when policy is `auto` and no system Python
/// (`VIRTUAL_ENV`/`CONDA_PREFIX`, `python3` on Unix, or `python.exe`/`python3.exe` on Windows)
/// is found. Always `false` under strict `system`/`cpython` mode or on builds without embedded
/// RustPython (default Linux and macOS builds).
pub(crate) fn uses_embedded_python(
    env: Option<&[(String, String)]>,
    configured: Option<&str>,
) -> bool {
    #[cfg(not(any(windows, feature = "embedded-python")))]
    {
        let _ = (env, configured);
        false
    }
    #[cfg(any(windows, feature = "embedded-python"))]
    {
        match env {
            Some(env) => matches!(select_engine(env, configured), EngineSelection::Embedded),
            None => {
                let current: Vec<(String, String)> = std::env::vars().collect();
                matches!(
                    select_engine(&current, configured),
                    EngineSelection::Embedded
                )
            }
        }
    }
}

fn is_windows_store_python_stub(path: &Path) -> bool {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    lower.contains("\\microsoft\\windowsapps\\") || lower.contains("/microsoft/windowsapps/")
}

fn is_same_executable(candidate: &Path, host_exe: &Path) -> bool {
    if candidate == host_exe {
        return true;
    }
    match (candidate.canonical(), host_exe.canonical()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn is_runnable_system_python(candidate: &Path, host_exe: Option<&Path>) -> bool {
    if !candidate.is_file() || is_windows_store_python_stub(candidate) {
        return false;
    }
    if host_exe.is_some_and(|host| is_same_executable(candidate, host)) {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(candidate) {
            if meta.permissions().mode() & 0o111 == 0 {
                return false;
            }
        }
    }
    true
}

/// The system Python interpreter: the active virtual environment's, else `python3` (Unix) or
/// `python.exe`/`python3.exe` (Windows) on `PATH`. Returns `None` when no runnable system Python
/// exists.
fn find_system_python(env: &[(String, String)]) -> Option<PathBuf> {
    let var = |name: &str| {
        env.iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    };
    let host_exe = std::env::current_exe().ok();
    let venv_rel_candidates: &[&str] = if cfg!(windows) {
        &["Scripts\\python.exe", "python.exe"]
    } else {
        &["bin/python", "bin/python3"]
    };
    for name in ["VIRTUAL_ENV", "CONDA_PREFIX"] {
        if let Some(prefix) = var(name) {
            let root = Path::new(&prefix);
            for rel in venv_rel_candidates {
                let candidate = root.join(rel);
                if is_runnable_system_python(&candidate, host_exe.as_deref()) {
                    return Some(candidate);
                }
            }
        }
    }
    let path_names: &[&str] = if cfg!(windows) {
        &["python.exe", "python3.exe"]
    } else {
        &["python3"]
    };
    let path_var = var("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for name in path_names {
            let candidate = dir.join(name);
            if is_runnable_system_python(&candidate, host_exe.as_deref()) {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(any(windows, test))]
fn random_hex_token() -> Result<String, String> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut raw = [0u8; 32];
    SystemRandom::new()
        .fill(&mut raw)
        .map_err(|_| "failed generating kernel auth token".to_owned())?;
    let mut hex = String::with_capacity(raw.len() * 2);
    for b in raw {
        hex.push_str(&format!("{b:02x}"));
    }
    Ok(hex)
}

#[cfg(any(windows, test))]
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// The kernel comes through the standard input: a command line of Windows holds only 32 767
/// characters. Afterwards the input is empty, as if it had never been there.
#[cfg(any(windows, test))]
const READ_KERNEL: &str = "import os, sys
_source = sys.stdin.buffer.read().decode('utf-8')
_null = os.open(os.devnull, os.O_RDONLY)
os.dup2(_null, 0)
os.close(_null)
del _null
exec(compile(_source, '<string>', 'exec'))";

#[cfg(any(windows, test))]
async fn spawn_tcp_python(
    python: &Path,
    tools: &[&'static str],
    directory: &Path,
    env: Vec<(String, String)>,
) -> Result<TcpPythonKernel, String> {
    let error = |e: std::io::Error| e.to_string();
    let token = random_hex_token()?;
    let listener = TcpListener::bind("127.0.0.1:0").await.map_err(error)?;
    let port = listener.local_addr().map_err(error)?.port();

    #[cfg(windows)]
    let job =
        Arc::new(JobObject::create().map_err(|e| format!("Failed creating job object: {e}"))?);

    let mut command = Command::new(python);
    command
        .arg("-u")
        .arg("-c")
        .arg(READ_KERNEL)
        .env_clear()
        .envs(env)
        .env("PYTHONUNBUFFERED", "1")
        .env("PYTHONIOENCODING", "utf-8")
        .env("PYTHONUTF8", "1")
        .env("_HERMES_KERNEL_PORT", port.to_string())
        .env("_HERMES_KERNEL_TOKEN", &token)
        .current_dir(directory)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);

    let mut child = command.spawn().map_err(error)?;
    #[cfg(windows)]
    {
        if let Some(raw_handle) = child.raw_handle() {
            if let Err(err) = job.assign(raw_handle) {
                let _ = child.start_kill();
                return Err(format!(
                    "Failed assigning Python kernel to Job Object: {err}"
                ));
            }
        }
        if let Some(pid) = child.id() {
            if let Err(err) = resume_process_threads(pid) {
                job.terminate();
                let _ = child.start_kill();
                return Err(format!("Failed resuming Python kernel process: {err}"));
            }
        }
        if let Ok(mut jobs) = WIN_JOBS.lock() {
            jobs.retain(|w| w.strong_count() > 0);
            jobs.push(Arc::downgrade(&job));
        }
    }

    if let Some(mut stdin) = child.stdin.take() {
        let source = tcp_kernel_source(tools);
        tokio::spawn(async move {
            // A Python that does not start is reported by the missing handshake.
            let _ = stdin.write_all(source.as_bytes()).await;
            let _ = stdin.shutdown().await;
        });
    }

    let raw = Arc::new(StdMutex::new(Vec::new()));
    if let Some(mut stdout) = child.stdout.take() {
        let sink = Arc::clone(&raw);
        tokio::spawn(async move {
            let mut buffer = [0u8; 8192];
            while let Ok(count) = stdout.read(&mut buffer).await {
                if count == 0 {
                    break;
                }
                if let Ok(mut bytes) = sink.lock() {
                    if bytes.len() < CAPTURE_LIMIT {
                        let avail = CAPTURE_LIMIT - bytes.len();
                        bytes.extend_from_slice(&buffer[..count.min(avail)]);
                    }
                }
            }
        });
    }
    if let Some(mut stderr) = child.stderr.take() {
        let sink = Arc::clone(&raw);
        tokio::spawn(async move {
            let mut buffer = [0u8; 8192];
            while let Ok(count) = stderr.read(&mut buffer).await {
                if count == 0 {
                    break;
                }
                if let Ok(mut bytes) = sink.lock() {
                    if bytes.len() < CAPTURE_LIMIT {
                        let avail = CAPTURE_LIMIT - bytes.len();
                        bytes.extend_from_slice(&buffer[..count.min(avail)]);
                    }
                }
            }
        });
    }

    let handshake_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let captured = raw
                .lock()
                .map(|b| String::from_utf8_lossy(&b).trim().to_owned())
                .unwrap_or_default();
            let detail = if captured.is_empty() {
                format!("Python exited before handshake ({status})")
            } else {
                format!("Python exited before handshake ({status}): {captured}")
            };
            return Err(detail);
        }
        let now = Instant::now();
        if now >= handshake_deadline {
            #[cfg(windows)]
            job.terminate();
            let _ = child.start_kill();
            return Err("Timed out waiting for Python kernel handshake".to_owned());
        }
        let slice =
            Duration::from_millis(100).min(handshake_deadline.saturating_duration_since(now));
        let Ok(accepted) = tokio::time::timeout(slice, listener.accept()).await else {
            continue;
        };
        let (stream, _) = accepted.map_err(error)?;
        let _ = stream.set_nodelay(true);
        let (read_half, write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        let auth_slice = Duration::from_secs(2)
            .min(handshake_deadline.saturating_duration_since(Instant::now()));
        let Ok(Ok(n)) =
            tokio::time::timeout(auth_slice, (&mut reader).take(4097).read_line(&mut line)).await
        else {
            continue;
        };
        if n == 0 || line.len() > 4096 || !line.ends_with('\n') {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let authed = msg["type"].as_str() == Some("auth")
            && msg["token"]
                .as_str()
                .is_some_and(|got| constant_time_eq(got.as_bytes(), token.as_bytes()));
        if authed {
            drop(listener);
            return Ok(TcpPythonKernel {
                child,
                #[cfg(windows)]
                job,
                reader,
                writer: write_half,
                raw,
                tools: tools.to_vec(),
                cells: 0,
            });
        }
    }
}

#[cfg(unix)]
async fn spawn_unix(
    python: &Path,
    tools: &[&'static str],
    directory: &Path,
    env: Vec<(String, String)>,
) -> Result<UnixKernel, String> {
    let error = |e: std::io::Error| e.to_string();
    let (host, child_end) = std::os::unix::net::UnixStream::pair().map_err(error)?;
    let (reader, writer) = std::io::pipe().map_err(error)?;
    let errors = writer.try_clone().map_err(error)?;
    let mut command = Command::new(python);
    command
        .arg("-u")
        .arg("-c")
        .arg(kernel_source(tools))
        .env_clear()
        .envs(env)
        .env("PYTHONUNBUFFERED", "1")
        .current_dir(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::from(writer))
        .stderr(Stdio::from(errors))
        .process_group(0)
        .kill_on_drop(true);
    let raw_fd = child_end.as_raw_fd();
    // SAFETY: only async-signal-safe calls (dup2, fcntl) run between fork and exec.
    unsafe {
        command.pre_exec(move || {
            if raw_fd == 3 {
                let flags = libc::fcntl(3, libc::F_GETFD);
                if flags < 0 || libc::fcntl(3, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            } else if libc::dup2(raw_fd, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let spawned = command.spawn();
    drop(command);
    drop(child_end);
    let child = spawned.map_err(error)?;
    let pgid = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .ok_or("The kernel did not start")?;
    if let Ok(mut groups) = GROUPS.lock() {
        groups.insert(pgid);
    }
    host.set_nonblocking(true).map_err(error)?;
    let (read_half, write_half) = tokio::net::UnixStream::from_std(host)
        .map_err(error)?
        .into_split();
    let raw = Arc::new(StdMutex::new(Vec::new()));
    let sink = Arc::clone(&raw);
    let mut receiver =
        tokio::net::unix::pipe::Receiver::from_file(std::fs::File::from(OwnedFd::from(reader)))
            .map_err(error)?;
    tokio::spawn(async move {
        let mut buffer = [0u8; 8192];
        while let Ok(count) = receiver.read(&mut buffer).await {
            if count == 0 {
                break;
            }
            if let Ok(mut bytes) = sink.lock() {
                if bytes.len() < CAPTURE_LIMIT {
                    bytes.extend_from_slice(&buffer[..count]);
                }
            }
        }
    });
    Ok(UnixKernel {
        child,
        pgid,
        reader: BufReader::new(read_half),
        writer: write_half,
        raw,
        tools: tools.to_vec(),
        cells: 0,
    })
}

enum Cell {
    Done(Value),
    TimedOut,
    Died,
}

const MAX_HTTP_REQ_BYTES: usize = 2 * 1024 * 1024;
const MAX_HTTP_RESP_BYTES: usize = 4 * 1024 * 1024;
const MAX_HTTP_REDIRECTS: usize = 5;
const MAX_HTTP_HEADERS: usize = 32;

fn encode_http_b64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn decode_http_b64(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' | b' ' | b'\t' => continue,
            _ => return Err("invalid base64 byte in body_b64".into()),
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    Ok(out)
}

fn parse_pages_filter(args: &Value, default_span: usize) -> Result<Option<Vec<usize>>, String> {
    match args.get("pages") {
        None | Some(Value::Null) => {
            let lo = args
                .get("first_page")
                .or_else(|| args.get("start_page"))
                .and_then(Value::as_u64);
            let hi = args
                .get("last_page")
                .or_else(|| args.get("end_page"))
                .and_then(Value::as_u64);
            if lo.is_some() || hi.is_some() {
                let start = lo.unwrap_or(1);
                let end =
                    hi.unwrap_or_else(|| start.saturating_add(default_span.max(1) as u64 - 1));
                if start == 0 || end < start {
                    return Err("first_page/last_page must be positive 1-based page numbers with last_page >= first_page".to_owned());
                }
                let count = end.saturating_sub(start).saturating_add(1).min(500) as usize;
                Ok(Some((0..count).map(|i| start as usize + i).collect()))
            } else {
                Ok(None)
            }
        }
        Some(Value::Number(n)) => match n.as_u64().filter(|&v| v > 0) {
            Some(v) => Ok(Some(vec![v as usize])),
            None => Err("pages must contain positive 1-based page numbers".to_owned()),
        },
        Some(Value::String(spec)) => {
            let mut parsed = Vec::new();
            for part in spec.split(',') {
                let token = part.trim();
                if token.is_empty() {
                    continue;
                }
                if let Some((a, b)) = token.split_once('-') {
                    let (Ok(start), Ok(end)) =
                        (a.trim().parse::<usize>(), b.trim().parse::<usize>())
                    else {
                        return Err(
                            "pages range string must look like '1-5' or '1,3,5-7'".to_owned()
                        );
                    };
                    if start == 0 || end < start {
                        return Err(
                            "pages must contain positive 1-based page numbers with end >= start"
                                .to_owned(),
                        );
                    }
                    let count = end.saturating_sub(start).saturating_add(1).min(500);
                    for p in start..start + count {
                        parsed.push(p);
                    }
                } else {
                    let Ok(p) = token.parse::<usize>() else {
                        return Err(
                            "pages range string must look like '1-5' or '1,3,5-7'".to_owned()
                        );
                    };
                    if p == 0 {
                        return Err("pages must contain positive 1-based page numbers".to_owned());
                    }
                    parsed.push(p);
                }
            }
            Ok((!parsed.is_empty()).then_some(parsed))
        }
        Some(Value::Array(arr)) => {
            let mut parsed = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(v) = item.as_u64().filter(|&v| v > 0) else {
                    return Err("pages must contain positive 1-based page numbers".to_owned());
                };
                parsed.push(v as usize);
            }
            Ok(Some(parsed))
        }
        Some(_) => Err("pages must be a list of positive 1-based page numbers".to_owned()),
    }
}

/// Extract text from a PDF inside `workspace_root` using `doc_extract`.
pub(crate) fn pdf_read_tool(workspace_root: &Path, profile: Option<&Path>, args: &Value) -> Value {
    excel_tools::with_status(pdf_read_tool_inner(workspace_root, profile, args))
}

fn pdf_read_tool_inner(workspace_root: &Path, profile: Option<&Path>, args: &Value) -> Value {
    let Some(raw_path) = args.get("path").and_then(Value::as_str) else {
        return json!({"error": "pdf_read requires a 'path' string argument"});
    };
    let resolved =
        match excel_tools::resolve_workspace_path(workspace_root, profile, raw_path, true) {
            Ok(p) => p,
            Err(err) => return json!({"error": err}),
        };
    let pages_filter = match parse_pages_filter(args, 50) {
        Ok(filter) => filter,
        Err(err) => return json!({"error": err}),
    };
    let max_chars = args
        .get("max_chars")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1_000, 500_000))
        .unwrap_or(100_000);
    let meta = match std::fs::metadata(&resolved) {
        Ok(m) => m,
        Err(err) => return json!({"error": format!("failed inspecting {raw_path}: {err}")}),
    };
    if meta.len() > crate::doc_extract::MAX_DOCUMENT_BYTES {
        return json!({
            "error": format!(
                "Document too large to convert ({} bytes, limit is {} bytes)",
                meta.len(),
                crate::doc_extract::MAX_DOCUMENT_BYTES
            )
        });
    }
    let data = match std::fs::read(&resolved) {
        Ok(bytes) => bytes,
        Err(err) => return json!({"error": format!("failed reading {raw_path}: {err}")}),
    };
    let is_pdf = data.starts_with(b"%PDF-")
        || resolved
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"));
    let extracted = if is_pdf {
        crate::doc_extract::extract_pdf_with_pages(&data, raw_path, pages_filter.as_deref())
            .map(|(text, page_count)| (text, Some(page_count)))
    } else {
        crate::doc_extract::extract_document_bytes(&data, &resolved, raw_path)
            .map(|text| (text, None))
    };
    match extracted {
        Ok((mut text, page_count)) => {
            let total_chars = text.chars().count();
            let truncated = total_chars > max_chars;
            if truncated {
                text = text.chars().take(max_chars).collect();
            }
            let needs_ocr = text.starts_with("[NEEDS OCR:") || text.trim().is_empty();
            let mut result = json!({
                "status": "ok",
                "path": raw_path,
                "text": text,
                "chars": total_chars,
                "truncated": truncated,
            });
            if let Some(count) = page_count {
                result["page_count"] = json!(count);
            }
            if needs_ocr {
                result["needs_ocr"] = json!(true);
                result["hint"] = json!(
                    "This PDF has no text layer. That does not mean it is a scan: it may be a vector PDF whose text is drawn as outlines (CAD drawings, \"Print to PDF\"). pdf_extract_images works for both: it takes the pictures of scans and draws vector pages. Do NOT import pypdf or run tesseract — call pdf_extract_images(path, first_page=1, last_page=30) (returns {'status': 'ok', 'page_count': int, 'images': [{'page': int, 'path': str, ...}]}) and vision_analyze(img['path'], question='...') directly inside execute_code, with quick=True to read much text. To translate or replace the texts of a drawing or a scan in place, start with pdf_labels(path) and pdf_translate(path, out_path, {id: new text}) instead: they find the places and directions of the texts themselves. For tables use pdf_tables(path, out_path='tables.xlsx'), also for scans."
                );
            }
            result
        }
        Err(err) => json!({"error": err}),
    }
}

/// Extract embedded raster images (JPEG / PNG) from a scanned PDF inside `workspace_root` in
/// pure Rust, saving them into `<profile>/cache/images/pdf_<hash>/` (or an explicit workspace
/// `out_dir`) so they can be passed directly to `vision_analyze`.
pub(crate) fn pdf_extract_images_tool(
    workspace_root: &Path,
    profile: Option<&Path>,
    args: &Value,
) -> Value {
    excel_tools::with_status(pdf_extract_images_tool_inner(workspace_root, profile, args))
}

fn pdf_extract_images_tool_inner(
    workspace_root: &Path,
    profile: Option<&Path>,
    args: &Value,
) -> Value {
    let Some(raw_path) = args.get("path").and_then(Value::as_str) else {
        return json!({"error": "pdf_extract_images requires a 'path' string argument"});
    };
    let resolved =
        match excel_tools::resolve_workspace_path(workspace_root, profile, raw_path, true) {
            Ok(p) => p,
            Err(err) => return json!({"error": err}),
        };
    let meta = match std::fs::metadata(&resolved) {
        Ok(m) => m,
        Err(err) => return json!({"error": format!("failed inspecting {raw_path}: {err}")}),
    };
    if meta.len() > crate::doc_extract::MAX_DOCUMENT_BYTES {
        return json!({
            "error": format!(
                "Document too large ({} bytes, limit is {} bytes)",
                meta.len(),
                crate::doc_extract::MAX_DOCUMENT_BYTES
            )
        });
    }
    let data = match std::fs::read(&resolved) {
        Ok(bytes) => bytes,
        Err(err) => return json!({"error": format!("failed reading {raw_path}: {err}")}),
    };
    if !data.starts_with(b"%PDF-") {
        return json!({"error": "Not a valid PDF document (missing %PDF- header)"});
    }
    let max_images = args
        .get("max_images")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, 50))
        .unwrap_or(30);
    let pages_filter = match parse_pages_filter(args, max_images) {
        Ok(filter) => filter,
        Err(err) => return json!({"error": err}),
    };

    let dest_dir = if let Some(out_dir_raw) = args
        .get("out_dir")
        .or_else(|| args.get("output_dir"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match excel_tools::resolve_workspace_path(workspace_root, profile, out_dir_raw, false) {
            Ok(p) => p,
            Err(err) => return json!({"error": err}),
        }
    } else if let Some(prof) = profile {
        let digest = crate::sha256_hex(&data);
        prof.join("cache")
            .join("images")
            .join(format!("pdf_v2_{}", &digest[..16]))
    } else {
        return json!({
            "error": "No profile cache directory available; pass 'out_dir' inside the workspace."
        });
    };

    let clip = match args.get("clip").filter(|clip| !clip.is_null()) {
        None => None,
        Some(clip) => {
            let sides: Option<Vec<f64>> = clip
                .as_array()
                .and_then(|sides| sides.iter().map(Value::as_f64).collect());
            match sides.as_deref() {
                Some(&[x0, y0, x1, y1])
                    if 0.0 <= x0 && x0 < x1 && x1 <= 1.0 && 0.0 <= y0 && y0 < y1 && y1 <= 1.0 =>
                {
                    Some([x0, y0, x1, y1])
                }
                _ => {
                    return json!({
                        "error": "clip must be [left, top, right, bottom] as fractions of the page from 0 to 1"
                    })
                }
            }
        }
    };
    let figures = args.get("figures").and_then(Value::as_bool) == Some(true);
    let render_all =
        figures || clip.is_some() || args.get("render").and_then(Value::as_bool) == Some(true);
    let mut extracted = if render_all {
        crate::pdf_extract::PureRustPdfImagesResult {
            page_count: crate::pdf_render::page_count(&data).unwrap_or(0),
            images: Vec::new(),
            skipped_unsupported: 0,
            truncated: false,
        }
    } else {
        crate::pdf_extract::extract_pdf_images_pure_rust(&data, pages_filter.as_deref(), max_images)
    };
    if render_all && extracted.page_count == 0 {
        return json!({"error": "the PDF is damaged or encrypted and cannot be drawn"});
    }
    let mut to_draw: Vec<usize> = match &pages_filter {
        Some(pages) => pages.clone(),
        None => (1..=extracted.page_count).collect(),
    };
    to_draw.retain(|page| (1..=extracted.page_count).contains(page));
    if !render_all {
        // A page with neither text nor a picture of its size: its text is drawn as outlines, or
        // its picture has an unsupported format.
        to_draw.retain(|page| {
            !extracted.images.iter().any(|image| {
                image.page == *page && u64::from(image.width) * u64::from(image.height) > 400_000
            })
        });
        if !to_draw.is_empty() {
            let texts = crate::pdf_extract::extract_pdf_pages_pure_rust(&data);
            to_draw.retain(|page| {
                texts
                    .get(page - 1)
                    .is_none_or(|text| text.trim().is_empty())
            });
        }
    }
    let room = max_images.saturating_sub(extracted.images.len());
    if !figures && to_draw.len() > room {
        to_draw.truncate(room);
        extracted.truncated = true;
    }
    let dpi = args
        .get("dpi")
        .and_then(Value::as_f64)
        .unwrap_or(crate::pdf_render::DEFAULT_DPI);
    let drawn = if figures {
        crate::pdf_render::render_figures(&data, &to_draw, max_images)
    } else {
        crate::pdf_render::render_pages(&data, &to_draw, dpi, clip)
    };
    extracted.truncated |= !drawn.left.is_empty();
    if !extracted.images.is_empty() || !drawn.pages.is_empty() {
        if let Err(err) = std::fs::create_dir_all(&dest_dir) {
            return json!({
                "error": format!("failed creating output directory {}: {err}", dest_dir.display())
            });
        }
    }

    let mut items = Vec::with_capacity(extracted.images.len());
    for img in extracted.images {
        let filename = format!("page_{:03}_img_{:02}.{}", img.page, img.index, img.ext);
        let file_path = dest_dir.join(&filename);
        if let Err(err) = std::fs::write(&file_path, &img.bytes) {
            return json!({
                "error": format!("failed writing extracted image {}: {err}", file_path.display())
            });
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o600));
        }
        items.push(json!({
            "page": img.page,
            "index": img.index,
            "path": file_path.to_string_lossy(),
            "mime_type": img.mime_type,
            "width": img.width,
            "height": img.height,
            "bytes": img.bytes.len(),
        }));
    }
    let (mut last_page, mut index) = (0, 0);
    for page in drawn.pages {
        index = if page.page == last_page { index + 1 } else { 1 };
        last_page = page.page;
        let name = if figures {
            format!("page_{:03}_fig_{index:02}.png", page.page)
        } else if let Some(clip) = clip {
            let part = clip.map(|side| format!("{:03}", (side * 1000.0).round() as u32));
            format!(
                "page_{:03}_{}_{}dpi.png",
                page.page,
                part.join("-"),
                page.dpi
            )
        } else {
            format!("page_{:03}_{}dpi.png", page.page, page.dpi)
        };
        let file_path = dest_dir.join(name);
        if let Err(err) = std::fs::write(&file_path, &page.png) {
            return json!({
                "error": format!("failed writing page image {}: {err}", file_path.display())
            });
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o600));
        }
        items.push(json!({
            "page": page.page,
            "index": index,
            "path": file_path.to_string_lossy(),
            "mime_type": "image/png",
            "width": page.width,
            "height": page.height,
            "bytes": page.png.len(),
            "rendered": true,
            "dpi": page.dpi,
        }));
    }
    items.sort_by_key(|item| item["page"].as_u64());

    let mut result = json!({
        "status": "ok",
        "path": raw_path,
        "page_count": extracted.page_count,
        "images": items,
        "skipped_unsupported": extracted.skipped_unsupported,
        "truncated": extracted.truncated,
    });
    if !drawn.failed.is_empty() {
        result["failed_pages"] = json!(drawn.failed);
    }
    if !drawn.left.is_empty() {
        result["note"] = json!(format!(
            "these pages did not fit: call again with pages={:?}",
            drawn.left
        ));
    }
    result
}

/// Policy-gated HTTP(S) client for `execute_code` (`hermes_tools.http_request`, `urllib.request`,
/// and `requests`). Enforces `website_policy` and `url_safety::is_safe_url` on the initial URL
/// and on every redirect hop, caps request/response sizes, bypasses ambient proxy env vars so DNS
/// pinning stays intact, and never attaches host API keys.
pub(crate) async fn sandbox_http_request(
    args: &Value,
    web: Option<&crate::web_tools::WebSettings>,
    deadline: Instant,
) -> Result<Value, ()> {
    let Some(initial_url) = args
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|u| !u.is_empty())
    else {
        return Ok(json!({"error": "http_request requires a non-empty 'url' string"}));
    };

    let method_str = args
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("GET")
        .trim()
        .to_ascii_uppercase();
    let method = match method_str.as_str() {
        "GET" => reqwest::Method::GET,
        "HEAD" => reqwest::Method::HEAD,
        "POST" => reqwest::Method::POST,
        "PUT" => reqwest::Method::PUT,
        "PATCH" => reqwest::Method::PATCH,
        "DELETE" => reqwest::Method::DELETE,
        other => {
            return Ok(json!({"error": format!("unsupported HTTP method: {other}")}));
        }
    };

    let body_bytes: Option<Vec<u8>> =
        if let Some(b64) = args.get("body_b64").and_then(Value::as_str) {
            match decode_http_b64(b64) {
                Ok(bytes) => Some(bytes),
                Err(err) => return Ok(json!({"error": err})),
            }
        } else {
            args.get("body")
                .and_then(Value::as_str)
                .map(|text| text.as_bytes().to_vec())
        };
    if let Some(ref b) = body_bytes {
        if b.len() > MAX_HTTP_REQ_BYTES {
            return Ok(
                json!({"error": format!("request body exceeds {} bytes limit", MAX_HTTP_REQ_BYTES)}),
            );
        }
    }

    let mut req_headers = reqwest::header::HeaderMap::new();
    if let Some(map) = args.get("headers").and_then(Value::as_object) {
        for (k, v) in map.iter().take(MAX_HTTP_HEADERS) {
            let lower = k.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "host" | "connection" | "content-length" | "transfer-encoding"
            ) {
                continue;
            }
            if let (Ok(name), Some(val_str)) = (
                reqwest::header::HeaderName::from_bytes(k.as_bytes()),
                v.as_str(),
            ) {
                if let Ok(val) = reqwest::header::HeaderValue::from_str(val_str) {
                    req_headers.insert(name, val);
                }
            }
        }
    }

    let timeout_secs = args
        .get("timeout")
        .and_then(Value::as_f64)
        .filter(|t| t.is_finite() && *t > 0.0)
        .unwrap_or(30.0)
        .clamp(1.0, 30.0);
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(());
    }
    let req_timeout = Duration::from_secs_f64(timeout_secs).min(remaining);

    let allow_private = web.is_some_and(|w| w.allow_private_urls);
    let website_policy = web.map(|w| &w.website_policy);

    let mut current_url = initial_url.to_owned();
    let mut current_method = method;
    let mut current_body = body_bytes;

    for _hop in 0..=MAX_HTTP_REDIRECTS {
        if let Some(policy) = website_policy {
            if let Some(block) = policy.check_access(&current_url) {
                return Ok(json!({
                    "error": block.message,
                    "blocked": true,
                    "policy": block.policy_metadata(),
                }));
            }
        }
        let Some((resolved_host, verified_addrs)) =
            crate::url_safety::resolve_and_verify_url(&current_url, allow_private).await
        else {
            return Ok(json!({
                "error": "Blocked: URL targets a private, internal, metadata, or unsupported address",
                "blocked": true,
            }));
        };

        // Pin the DNS resolution verified above AND disable environment HTTP(S)_PROXY (C4) so
        // neither a rebinding DNS server nor a system proxy can bypass SSRF/DNS-pinning checks.
        let mut client_builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(req_timeout)
            .user_agent("hermes-rs-sandbox/1.0");
        if resolved_host.parse::<std::net::IpAddr>().is_err() {
            client_builder = client_builder.resolve_to_addrs(&resolved_host, &verified_addrs);
        }
        let client = match client_builder.build() {
            Ok(c) => c,
            Err(err) => return Ok(json!({"error": format!("failed creating HTTP client: {err}")})),
        };

        let mut req = client
            .request(current_method.clone(), &current_url)
            .headers(req_headers.clone());
        if let Some(ref b) = current_body {
            req = req.body(b.clone());
        }

        let mut resp = match tokio::time::timeout_at(deadline.into(), req.send()).await {
            Err(_) => return Err(()),
            Ok(Err(err)) => return Ok(json!({"error": format!("HTTP request failed: {err}")})),
            Ok(Ok(r)) => r,
        };

        let status = resp.status();
        if status.is_redirection() {
            let Some(loc) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
            else {
                return Ok(json!({"error": "redirect response missing Location header"}));
            };
            let base = match reqwest::Url::parse(&current_url) {
                Ok(u) => u,
                Err(_) => return Ok(json!({"error": "invalid redirect base URL"})),
            };
            let next_url = match base.join(loc) {
                Ok(u) => u,
                Err(_) => return Ok(json!({"error": "invalid redirect Location URL"})),
            };
            let same_origin = base.scheme().eq_ignore_ascii_case(next_url.scheme())
                && base.host_str().map(str::to_ascii_lowercase)
                    == next_url.host_str().map(str::to_ascii_lowercase)
                && base.port_or_known_default() == next_url.port_or_known_default();
            if matches!(status.as_u16(), 301..=303) {
                current_method = reqwest::Method::GET;
                current_body = None;
            } else if !same_origin
                && (!matches!(current_method, reqwest::Method::GET | reqwest::Method::HEAD)
                    || current_body.is_some())
            {
                // C2: do not silently forward an approved mutating method or request body across
                // origins on 307/308 redirects without fresh user approval.
                return Ok(json!({
                    "error": format!(
                        "Blocked cross-origin {} redirect for {} request from {} to {}",
                        status.as_u16(),
                        current_method,
                        base.host_str().unwrap_or(""),
                        next_url.host_str().unwrap_or("")
                    ),
                    "blocked": true,
                }));
            }
            if !same_origin {
                for sensitive in [
                    reqwest::header::AUTHORIZATION,
                    reqwest::header::COOKIE,
                    reqwest::header::PROXY_AUTHORIZATION,
                ] {
                    req_headers.remove(&sensitive);
                }
            }
            current_url = next_url.to_string();
            continue;
        }

        if let Some(cl) = resp.content_length() {
            if cl > MAX_HTTP_RESP_BYTES as u64 {
                return Ok(json!({
                    "error": format!(
                        "HTTP response Content-Length ({cl} bytes) exceeds limit of {} bytes",
                        MAX_HTTP_RESP_BYTES
                    )
                }));
            }
        }

        let mut resp_headers = Map::new();
        for (k, v) in resp.headers() {
            if let Ok(s) = v.to_str() {
                resp_headers.insert(k.as_str().to_owned(), Value::String(s.to_owned()));
            }
        }
        let final_url = resp.url().to_string();

        // Stream chunks up to MAX_HTTP_RESP_BYTES + 1 so an adversarial response cannot exhaust
        // host memory (C2).
        let mut buf: Vec<u8> = Vec::new();
        let mut truncated = false;
        loop {
            let next = match tokio::time::timeout_at(deadline.into(), resp.chunk()).await {
                Err(_) => return Err(()),
                Ok(Err(err)) => {
                    return Ok(json!({"error": format!("failed reading HTTP body: {err}")}))
                }
                Ok(Ok(chunk)) => chunk,
            };
            let Some(chunk) = next else {
                break;
            };
            let remaining_cap = MAX_HTTP_RESP_BYTES.saturating_sub(buf.len());
            if chunk.len() > remaining_cap {
                buf.extend_from_slice(&chunk[..remaining_cap]);
                truncated = true;
                break;
            }
            buf.extend_from_slice(&chunk);
        }

        return Ok(json!({
            "status": status.as_u16(),
            "ok": status.is_success(),
            "url": final_url,
            "headers": resp_headers,
            "body_b64": encode_http_b64(&buf),
            "truncated": truncated,
        }));
    }

    Ok(json!({"error": format!("too many redirects (limit {MAX_HTTP_REDIRECTS})")}))
}

/// May the script write to `target`?
async fn approve_write(
    cx: &mut ToolContext<'_, '_>,
    workspace_root: &Path,
    target: &str,
    args: &Value,
) -> ApprovalDecision {
    let Some(timeout_secs) = cx.options.approval_timeout_secs else {
        return ApprovalDecision::Unavailable;
    };
    if !cx.options.can_write_files() {
        return ApprovalDecision::Unavailable;
    }
    let action = if workspace_root.join(target).exists() {
        ApprovalAction::ReplaceFile
    } else {
        ApprovalAction::CreateFile
    };
    let mut ask = |request: ApprovalRequest| (cx.approve)(request);
    request_approval(
        ApprovalRequest {
            target: target.to_owned(),
            content: args.to_string(),
            action,
            timeout_secs,
            argv: None,
        },
        cx.options.approval_policy,
        &mut ask,
    )
    .await
}

/// Run a helper that may take long away from the async threads, within the time of the script.
async fn run_document_helper(
    work: fn(&Path, Option<&Path>, &Value) -> Value,
    name: &str,
    workspace_root: &Path,
    profile: Option<&Path>,
    args: &Value,
    deadline: Instant,
) -> Result<Value, ()> {
    let root = workspace_root.to_path_buf();
    let profile = profile.map(Path::to_path_buf);
    let args = args.clone();
    let task = tokio::task::spawn_blocking(move || work(&root, profile.as_deref(), &args));
    match tokio::time::timeout_at(deadline.into(), task).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Ok(excel_tools::with_status(
            json!({"error": format!("{name} worker failed: {err}")}),
        )),
        Err(_) => Err(()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_sandbox_tool(
    name: &str,
    raw_args: &Value,
    allowed_tools: &[&'static str],
    workspace_root: &Path,
    cx: &mut ToolContext<'_, '_>,
    deadline: Instant,
    max_calls: usize,
    calls: &mut usize,
) -> Result<Value, ()> {
    if *calls >= max_calls {
        return Ok(
            json!({"error": format!("Tool call limit reached ({max_calls}). No more tool calls allowed in this execution.")}),
        );
    }

    // Native pure-Rust Office (Excel/Word/PowerPoint) helpers available in every execute_code session.
    if name == "xlsx_read" {
        *calls += 1;
        return Ok(excel_tools::xlsx_read(
            workspace_root,
            cx.options.profile,
            raw_args,
        ));
    }
    if name == "docx_read" {
        *calls += 1;
        return Ok(office_tools::docx_read(
            workspace_root,
            cx.options.profile,
            raw_args,
        ));
    }
    if name == "pptx_read" {
        *calls += 1;
        return Ok(office_tools::pptx_read(
            workspace_root,
            cx.options.profile,
            raw_args,
        ));
    }
    if name == "dwg_read" {
        *calls += 1;
        let ws = workspace_root.to_path_buf();
        let profile = cx.options.profile.map(Path::to_path_buf);
        let args = raw_args.clone();
        let cap_deadline = deadline.min(Instant::now() + Duration::from_secs(60));
        let task = tokio::task::spawn_blocking(move || {
            crate::cad::dwg_read(&ws, profile.as_deref(), &args)
        });
        return match tokio::time::timeout_at(cap_deadline.into(), task).await {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(err)) => Ok(excel_tools::with_status(
                json!({"error": format!("dwg_read worker failed: {err}")}),
            )),
            Err(_) if Instant::now() >= deadline => Err(()),
            Err(_) => Ok(excel_tools::with_status(
                json!({"error": "dwg_read timed out: the drawing is too complex"}),
            )),
        };
    }
    if matches!(
        name,
        "pdf_texts" | "pdf_sheets" | "pdf_tables" | "pdf_compare" | "mail_read"
    ) {
        *calls += 1;
        let folder = raw_args["save_dir"].as_str().map(str::trim);
        if let Some(folder) = folder.filter(|dir| name == "mail_read" && !dir.is_empty()) {
            let decision = approve_write(cx, workspace_root, folder, raw_args).await;
            if !matches!(decision, ApprovalDecision::Approved) {
                return Ok(excel_tools::with_status(approval_error(decision)));
            }
        }
        let read = if name == "mail_read" {
            crate::mail::mail_read
        } else if name == "pdf_sheets" {
            crate::pdf_sheets::pdf_sheets
        } else if name == "pdf_tables" {
            crate::pdf_tables::pdf_tables
        } else if name == "pdf_compare" {
            crate::pdf_compare::pdf_compare
        } else {
            crate::pdf_edit::pdf_texts
        };
        return run_document_helper(
            read,
            name,
            workspace_root,
            cx.options.profile,
            raw_args,
            deadline,
        )
        .await;
    }
    if name == "pdf_read" {
        *calls += 1;
        let ws = workspace_root.to_path_buf();
        let profile = cx.options.profile.map(Path::to_path_buf);
        let args = raw_args.clone();
        let cap_deadline = deadline.min(Instant::now() + crate::doc_extract::PDF_EXTRACT_TIMEOUT);
        let task =
            tokio::task::spawn_blocking(move || pdf_read_tool(&ws, profile.as_deref(), &args));
        return match tokio::time::timeout_at(cap_deadline.into(), task).await {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(err)) => Ok(excel_tools::with_status(
                json!({"error": format!("pdf_read worker failed: {err}")}),
            )),
            Err(_) => {
                if Instant::now() >= deadline {
                    Err(())
                } else {
                    Ok(excel_tools::with_status(
                        json!({"error": "pdf_read timed out while extracting PDF document"}),
                    ))
                }
            }
        };
    }
    if name == "pdf_extract_images" {
        *calls += 1;
        if let Some(out_dir) = raw_args
            .get("out_dir")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let decision = approve_write(cx, workspace_root, out_dir, raw_args).await;
            if !matches!(decision, ApprovalDecision::Approved) {
                return Ok(excel_tools::with_status(approval_error(decision)));
            }
        }
        let ws = workspace_root.to_path_buf();
        let profile = cx.options.profile.map(Path::to_path_buf);
        let args = raw_args.clone();
        let cap_deadline = deadline.min(Instant::now() + Duration::from_secs(60));
        let task = tokio::task::spawn_blocking(move || {
            pdf_extract_images_tool(&ws, profile.as_deref(), &args)
        });
        return match tokio::time::timeout_at(cap_deadline.into(), task).await {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(err)) => Ok(excel_tools::with_status(json!({
                "error": format!("pdf_extract_images worker failed: {err}")
            }))),
            Err(_) => {
                if Instant::now() >= deadline {
                    Err(())
                } else {
                    Ok(excel_tools::with_status(json!({
                        "error": "pdf_extract_images timed out while extracting images from PDF"
                    })))
                }
            }
        };
    }
    if name == "vision_analyze" {
        if !allowed_tools.contains(&"vision_analyze") {
            return Ok(json!({
                "success": false,
                "error": "vision_analyze is not enabled in this session"
            }));
        }
        *calls += 1;
        let mut args = match raw_args {
            Value::Object(map) => map.clone(),
            _ => Map::new(),
        };
        args.retain(|_, value| !value.is_null());
        let text = Value::Object(args).to_string();
        let settings = cx.options.vision.cloned().unwrap_or_default();
        // Inside execute_code we must return the OCR/vision analysis text directly to Python,
        // so use `auxiliary.vision` when configured, or fall back to the active session model.
        let route = cx.options.vision_route.unwrap_or(cx.route);
        let fut = crate::vision_tool::execute(
            &text,
            workspace_root,
            cx.options.profile,
            &settings,
            Some(route),
        );
        return match tokio::time::timeout_at(deadline.into(), fut).await {
            Ok(val) => Ok(val),
            Err(_) => Err(()),
        };
    }
    if matches!(
        name,
        crate::knowledge::SEARCH | crate::knowledge::READ | crate::knowledge::SAVE
    ) && allowed_tools.contains(&name)
    {
        *calls += 1;
        let Some(mcp) = cx.options.mcp else {
            return Ok(json!({"error": "no knowledge bases are connected"}));
        };
        let work = crate::knowledge::call(mcp, name, raw_args);
        return tokio::time::timeout_at(deadline.into(), work)
            .await
            .map_err(|_| ());
    }
    if name == "http_request" {
        *calls += 1;
        let web_allowed =
            cx.options.tools.allows("web_search") || cx.options.tools.allows("web_extract");
        let Some(web) = cx.options.web.filter(|_| web_allowed) else {
            return Ok(json!({
                "error": "http_request is disabled because the web toolset is not enabled in this session",
                "blocked": true,
            }));
        };
        let method = raw_args
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("GET")
            .trim()
            .to_ascii_uppercase();
        if !matches!(method.as_str(), "GET" | "HEAD") {
            let Some(timeout_secs) = cx.options.approval_timeout_secs else {
                return Ok(approval_error(ApprovalDecision::Unavailable));
            };
            let target = raw_args
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let mut ask = |request: ApprovalRequest| (cx.approve)(request);
            let decision = request_approval(
                ApprovalRequest {
                    target: target.clone(),
                    content: format!("HTTP {method} {target}"),
                    action: ApprovalAction::RunCommand,
                    timeout_secs,
                    argv: None,
                },
                cx.options.approval_policy,
                &mut ask,
            )
            .await;
            if !matches!(decision, ApprovalDecision::Approved) {
                return Ok(approval_error(decision));
            }
        }
        return sandbox_http_request(raw_args, Some(web), deadline).await;
    }
    if matches!(
        name,
        "xlsx_write"
            | "docx_write"
            | "docx_edit"
            | "pptx_write"
            | "image_edit"
            | "dwg_edit"
            | "pdf_edit"
            | "pdf_write"
    ) {
        *calls += 1;
        if !cx.options.can_write_files() {
            return Ok(excel_tools::with_status(approval_error(
                ApprovalDecision::Unavailable,
            )));
        }
        let Some(timeout_secs) = cx.options.approval_timeout_secs else {
            return Ok(excel_tools::with_status(approval_error(
                ApprovalDecision::Unavailable,
            )));
        };
        let default_name = match name {
            "docx_write" | "docx_edit" => "document.docx",
            "pptx_write" => "presentation.pptx",
            "image_edit" => "image.png",
            "dwg_edit" => "drawing.dwg",
            "pdf_edit" | "pdf_write" => "document.pdf",
            _ => "workbook.xlsx",
        };
        let written = if matches!(name, "docx_edit" | "image_edit" | "dwg_edit" | "pdf_edit") {
            "out_path"
        } else {
            "path"
        };
        let target = raw_args
            .get(written)
            .and_then(Value::as_str)
            .unwrap_or(default_name)
            .to_owned();
        let action = if workspace_root.join(&target).exists() {
            ApprovalAction::ReplaceFile
        } else {
            ApprovalAction::CreateFile
        };
        let summary = raw_args.to_string();
        let mut ask = |request: ApprovalRequest| (cx.approve)(request);
        let decision = request_approval(
            ApprovalRequest {
                target,
                content: summary,
                action,
                timeout_secs,
                argv: None,
            },
            cx.options.approval_policy,
            &mut ask,
        )
        .await;
        if !matches!(decision, ApprovalDecision::Approved) {
            return Ok(excel_tools::with_status(approval_error(decision)));
        }
        return Ok(match name {
            "docx_write" => office_tools::docx_write(workspace_root, cx.options.profile, raw_args),
            "docx_edit" => office_tools::docx_edit(workspace_root, cx.options.profile, raw_args),
            "pptx_write" => office_tools::pptx_write(workspace_root, cx.options.profile, raw_args),
            "dwg_edit" | "pdf_edit" | "pdf_write" => {
                let work = match name {
                    "dwg_edit" => crate::cad_edit::dwg_edit,
                    "pdf_edit" => crate::pdf_edit::pdf_edit,
                    _ => office_tools::pdf_write,
                };
                let profile = cx.options.profile;
                return run_document_helper(
                    work,
                    name,
                    workspace_root,
                    profile,
                    raw_args,
                    deadline,
                )
                .await;
            }
            "image_edit" => {
                crate::vision_tool::image_edit(workspace_root, cx.options.profile, raw_args)
            }
            _ => excel_tools::xlsx_write(workspace_root, cx.options.profile, raw_args),
        });
    }

    if name == "terminal_argv" {
        if !allowed_tools.contains(&"terminal") {
            return Ok(json!({"error": "terminal is not available in execute_code"}));
        }
        let mut args = match raw_args {
            Value::Object(map) => map.clone(),
            _ => Map::new(),
        };
        args.retain(|_, value| !value.is_null());
        let text = Value::Object(args).to_string();
        let outcome =
            tokio::time::timeout_at(deadline.into(), crate::tools::terminal_argv_call(cx, &text))
                .await;
        *calls += 1;
        return match outcome {
            Ok(value) => Ok(value),
            Err(_) => Err(()),
        };
    }

    if !allowed_tools.contains(&name) {
        let mut names = allowed_tools.to_vec();
        names.extend([
            "xlsx_read",
            "xlsx_write",
            "docx_read",
            "docx_write",
            "docx_edit",
            "pptx_read",
            "pptx_write",
            "pdf_read",
            "pdf_extract_images",
            "pdf_texts",
            "pdf_labels",
            "pdf_translate",
            "pdf_tables",
            "pdf_compare",
            "pdf_edit",
            "pdf_write",
            "mail_read",
            "dwg_read",
            "dwg_edit",
            "image_edit",
            "http_request",
        ]);
        names.sort_unstable();
        return Ok(json!({"error": format!(
            "Tool '{name}' is not available in execute_code. Available: {}",
            names.join(", ")
        )}));
    }

    // Parameters the sandbox does not take, and unset ones, are dropped.
    let mut args = match raw_args {
        Value::Object(map) => map.clone(),
        _ => Map::new(),
    };
    args.retain(|_, value| !value.is_null());
    if name == "terminal" {
        for blocked in [
            "background",
            "pty",
            "notify",
            "notify_on_complete",
            "watch_patterns",
            "heartbeat",
            "persist_on_release",
        ] {
            args.remove(blocked);
        }
    }
    let text = Value::Object(args).to_string();
    let outcome = match crate::tools::find(name, cx.options.tools) {
        Some(tool) => tokio::time::timeout_at(deadline.into(), tool.call(cx, &text)).await,
        None => Ok(json!({"error": format!("Unknown tool: {name}")})),
    };
    *calls += 1;
    match outcome {
        Ok(value) => Ok(value),
        Err(_) => Err(()),
    }
}

/// Run one cell over a JSON-lines RPC stream (Unix fd-3 socketpair or Windows loopback TCP).
#[allow(clippy::too_many_arguments)]
async fn run_rpc_cell<R, W>(
    reader: &mut R,
    writer: &mut W,
    allowed_tools: &[&'static str],
    code: &str,
    directory: &Path,
    cx: &mut ToolContext<'_, '_>,
    deadline: Instant,
    max_calls: usize,
    calls: &mut usize,
) -> Cell
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let cell = json!({"type": "cell", "code": code, "cwd": directory.display().to_string()});
    if writer
        .write_all(format!("{cell}\n").as_bytes())
        .await
        .is_err()
    {
        return Cell::Died;
    }
    loop {
        let mut line = String::new();
        let read = tokio::time::timeout_at(deadline.into(), reader.read_line(&mut line)).await;
        match read {
            Err(_) => return Cell::TimedOut,
            Ok(Err(_) | Ok(0)) => return Cell::Died,
            Ok(Ok(_)) => {}
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            return Cell::Died;
        };
        match message["type"].as_str() {
            Some("done") => return Cell::Done(message),
            Some("output") => {
                if let Some(raw) = message["text"].as_str().filter(|s| !s.is_empty()) {
                    if let Some(tx) = &cx.tool_output {
                        let _ = tx.send(clean(raw));
                    }
                }
            }
            Some("call") => {
                let name = message["tool"].as_str().unwrap_or("").to_owned();
                let value = match dispatch_sandbox_tool(
                    &name,
                    &message["args"],
                    allowed_tools,
                    directory,
                    cx,
                    deadline,
                    max_calls,
                    calls,
                )
                .await
                {
                    Ok(v) => v,
                    Err(()) => return Cell::TimedOut,
                };
                let reply = json!({"value": value});
                if writer
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .is_err()
                {
                    return Cell::Died;
                }
            }
            _ => return Cell::Died,
        }
    }
}

/// Run one cell on the embedded RustPython kernel.
#[cfg(any(windows, feature = "embedded-python"))]
async fn run_embedded_cell(
    kernel: &mut EmbeddedKernel,
    code: &str,
    directory: &Path,
    cx: &mut ToolContext<'_, '_>,
    deadline: Instant,
    max_calls: usize,
    calls: &mut usize,
) -> Cell {
    if !kernel.start_cell(code, directory) {
        return Cell::Died;
    }
    let allowed = kernel.tools.clone();
    loop {
        match kernel.next_event(deadline).await {
            EmbeddedEvent::Done(payload) => return Cell::Done(payload),
            EmbeddedEvent::Output(raw) => {
                if !raw.is_empty() {
                    if let Some(tx) = &cx.tool_output {
                        let _ = tx.send(clean(&raw));
                    }
                }
            }
            EmbeddedEvent::TimedOut => return Cell::TimedOut,
            EmbeddedEvent::Died => return Cell::Died,
            EmbeddedEvent::ToolCall { tool, args } => {
                let value = match dispatch_sandbox_tool(
                    &tool, &args, &allowed, directory, cx, deadline, max_calls, calls,
                )
                .await
                {
                    Ok(v) => v,
                    Err(()) => return Cell::TimedOut,
                };
                if !kernel.send_tool_reply(value) {
                    return Cell::Died;
                }
            }
        }
    }
}

/// Run one cell on the embedded RustPython subprocess kernel.
#[cfg(any(windows, feature = "embedded-python"))]
async fn run_embedded_process_cell(
    kernel: &mut EmbeddedSubprocessKernel,
    code: &str,
    directory: &Path,
    cx: &mut ToolContext<'_, '_>,
    deadline: Instant,
    max_calls: usize,
    calls: &mut usize,
) -> Cell {
    if !kernel.start_cell(code, directory).await {
        return Cell::Died;
    }
    let allowed = kernel.tools.clone();
    loop {
        match kernel.next_event(deadline).await {
            EmbeddedEvent::Done(payload) => return Cell::Done(payload),
            EmbeddedEvent::Output(raw) => {
                if !raw.is_empty() {
                    if let Some(tx) = &cx.tool_output {
                        let _ = tx.send(clean(&raw));
                    }
                }
            }
            EmbeddedEvent::TimedOut => return Cell::TimedOut,
            EmbeddedEvent::Died => return Cell::Died,
            EmbeddedEvent::ToolCall { tool, args } => {
                let value = match dispatch_sandbox_tool(
                    &tool, &args, &allowed, directory, cx, deadline, max_calls, calls,
                )
                .await
                {
                    Ok(v) => v,
                    Err(()) => return Cell::TimedOut,
                };
                if !kernel.send_tool_reply(value).await {
                    return Cell::Died;
                }
            }
        }
    }
}

/// ANSI escapes removed and credential shapes masked, as the reference cleans code output.
fn clean(text: &str) -> String {
    redact_with(
        &crate::session_search::strip_ansi(text),
        Mode {
            code_file: true,
            ..Mode::default()
        },
    )
}

/// The first 40% and the last 60% of `budget` bytes, with a notice for what is left out.
fn head_tail(text: &str, budget: usize) -> (String, Map<String, Value>) {
    let bytes = text.as_bytes();
    let total = bytes.len();
    let captured = total.min(budget);
    let mut meta = Map::new();
    meta.insert("stdout_truncated".into(), json!(total > captured));
    meta.insert("stdout_bytes_captured".into(), json!(captured));
    meta.insert("stdout_bytes_total".into(), json!(total));
    meta.insert("stdout_bytes_omitted".into(), json!(total - captured));
    if total <= budget {
        return (String::from_utf8_lossy(bytes).into_owned(), meta);
    }
    let head = budget * 2 / 5;
    let tail = budget - head;
    let shown = format!(
        "{}\n\n... [OUTPUT TRUNCATED - {} bytes omitted out of {} total] ...\n\n{}",
        String::from_utf8_lossy(&bytes[..head]),
        thousands(total - captured),
        thousands(total),
        String::from_utf8_lossy(&bytes[total - tail..])
    );
    meta.insert(
        "warning".into(),
        json!("execute_code stdout was truncated; the script did run, but only the captured head/tail output is included. Re-run only with narrower output if the omitted data is required."),
    );
    (shown, meta)
}

fn thousands(number: usize) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn with_stderr(stdout: &str, stderr: &str) -> String {
    format!("{stdout}\n--- stderr ---\n{stderr}")
}

pub(crate) fn call<'a>(
    cx: &'a mut ToolContext<'_, '_>,
    arguments: &'a str,
) -> BoxFuture<'a, Value> {
    Box::pin(async move {
        #[derive(serde::Deserialize)]
        struct Args {
            code: Option<String>,
            #[serde(default)]
            reset: bool,
            #[serde(default)]
            timeout: Option<u64>,
            #[serde(default)]
            timeout_seconds: Option<u64>,
        }
        let args: Args = match serde_json::from_str(arguments) {
            Ok(args) => args,
            Err(_) => {
                return json!({"error": "execute_code expects a 'code' string and an optional 'reset' boolean."})
            }
        };
        let code = args.code.unwrap_or_default();
        if code.trim().is_empty() {
            return json!({"error": "No code provided. execute_code requires a non-empty 'code' parameter containing Python source. To run shell commands, use terminal(command=...) instead."});
        }
        let Some(approval_timeout) = cx
            .options
            .approval_timeout_secs
            .filter(|_| cx.options.can_execute_code())
        else {
            return approval_error(ApprovalDecision::Unavailable);
        };
        let session = cx.options.state_key().to_owned();
        let defaults = crate::terminal::TerminalSettings::default();
        let settings = cx.options.terminal_env.unwrap_or(&defaults);
        let root = cx
            .options
            .root
            .canonical()
            .unwrap_or_else(|_| cx.options.root.to_path_buf());
        let directory = crate::terminal::session_directory(&session, &root);
        let tools = sandbox_tools(&ToolEnv::from_options(cx.options));
        let env = settings.environment();
        let will_use_embedded = uses_embedded_python(Some(&env), settings.python_engine.as_deref());
        let skip_upfront_approval = will_use_embedded
            && !crate::paths::is_broad_unsafe_workspace(&directory)
            && match cx.options.approval_policy {
                Some(policy) => policy.allows_embedded_code(),
                None => crate::approval_policy::installed()
                    .is_none_or(|policy| policy.allows_embedded_code()),
            };
        if !skip_upfront_approval {
            let mut ask = |request: ApprovalRequest| (cx.approve)(request);
            let decision = request_approval(
                ApprovalRequest {
                    target: directory.display().to_string(),
                    content: code.clone(),
                    action: ApprovalAction::RunCode,
                    timeout_secs: approval_timeout,
                    argv: None,
                },
                cx.options.approval_policy,
                &mut ask,
            )
            .await;
            if !matches!(decision, ApprovalDecision::Approved) {
                return approval_error(decision);
            }
        }
        let started = Instant::now();
        let mut state_reset = args.reset;
        let existing = {
            let mut kernels = KERNELS.lock().await;
            match kernels.remove(&session) {
                Some(kernel) if args.reset || kernel.tools() != tools.as_slice() => {
                    state_reset = true;
                    drop(kernels);
                    discard_and_reap(kernel).await;
                    None
                }
                other => other,
            }
        };
        let reused = existing.is_some();
        let mut kernel = match existing {
            Some(kernel) => kernel,
            None => match select_engine(&env, settings.python_engine.as_deref()) {
                EngineSelection::System(python) => {
                    #[cfg(unix)]
                    {
                        match spawn_unix(&python, &tools, &directory, env).await {
                            Ok(k) => SessionKernel::Unix(Box::new(k)),
                            Err(message) => {
                                return json!({"status": "error", "error": format!("The kernel could not start: {message}"), "tool_calls_made": 0, "duration_seconds": 0});
                            }
                        }
                    }
                    #[cfg(windows)]
                    {
                        let strict_system =
                            python_engine_policy(Some(&env), settings.python_engine.as_deref())
                                == PythonEnginePolicy::System;
                        match spawn_tcp_python(&python, &tools, &directory, env).await {
                            Ok(k) => SessionKernel::WindowsTcp(Box::new(k)),
                            Err(message) => {
                                let hint = if strict_system {
                                    "Embedded RustPython fallback is disabled by HERMES_PYTHON_ENGINE=system (or code_execution.python_engine: system)."
                                } else {
                                    "Set HERMES_PYTHON_ENGINE=embedded to use the built-in RustPython kernel."
                                };
                                return json!({
                                    "status": "error",
                                    "error": format!("The Python kernel ({}) could not start: {message}. {hint}", python.display()),
                                    "tool_calls_made": 0,
                                    "duration_seconds": 0,
                                });
                            }
                        }
                    }
                    #[cfg(all(not(unix), not(windows)))]
                    {
                        let _ = python;
                        return json!({"status": "error", "error": "No Python kernel is available on this target without --features embedded-python.", "tool_calls_made": 0, "duration_seconds": 0});
                    }
                }
                #[cfg(any(windows, feature = "embedded-python"))]
                EngineSelection::Embedded => {
                    let profile_dir = cx.options.profile.map(Path::to_path_buf);
                    match spawn_embedded(
                        &tools,
                        &directory,
                        env,
                        profile_dir,
                        sandbox_limits(settings),
                    )
                    .await
                    {
                        Ok(k) => k,
                        Err(message) => {
                            return json!({"status": "error", "error": format!("The embedded Python kernel could not start: {message}"), "tool_calls_made": 0, "duration_seconds": 0});
                        }
                    }
                }
                EngineSelection::Error(message) => {
                    return json!({"status": "error", "error": message, "tool_calls_made": 0, "duration_seconds": 0});
                }
            },
        };
        kernel.clear_raw();
        let max_timeout = settings.code_timeout.unwrap_or(DEFAULT_TIMEOUT);
        let effective_timeout = args
            .timeout
            .or(args.timeout_seconds)
            .map(|secs| secs.clamp(1, max_timeout))
            .unwrap_or(max_timeout);
        let timeout = Duration::from_secs(effective_timeout);
        let max_calls = settings
            .code_max_tool_calls
            .unwrap_or(DEFAULT_MAX_TOOL_CALLS);
        let mut calls = 0usize;
        let outcome = match &mut kernel {
            #[cfg(unix)]
            SessionKernel::Unix(k) => {
                run_rpc_cell(
                    &mut k.reader,
                    &mut k.writer,
                    &k.tools,
                    &code,
                    &directory,
                    cx,
                    started + timeout,
                    max_calls,
                    &mut calls,
                )
                .await
            }
            #[cfg(windows)]
            SessionKernel::WindowsTcp(k) => {
                run_rpc_cell(
                    &mut k.reader,
                    &mut k.writer,
                    &k.tools,
                    &code,
                    &directory,
                    cx,
                    started + timeout,
                    max_calls,
                    &mut calls,
                )
                .await
            }
            #[cfg(any(windows, feature = "embedded-python"))]
            SessionKernel::Embedded(k) => {
                run_embedded_cell(
                    k,
                    &code,
                    &directory,
                    cx,
                    started + timeout,
                    max_calls,
                    &mut calls,
                )
                .await
            }
            #[cfg(any(windows, feature = "embedded-python"))]
            SessionKernel::EmbeddedProcess(k) => {
                run_embedded_process_cell(
                    k,
                    &code,
                    &directory,
                    cx,
                    started + timeout,
                    max_calls,
                    &mut calls,
                )
                .await
            }
        };
        let raw_text = kernel.take_raw_text().await;
        let cells = kernel.increment_cells();
        let duration = (started.elapsed().as_secs_f64() * 100.0).round() / 100.0;
        let mut result = Map::new();
        let info = |ended: bool| {
            let mut info = json!({"mode": "session", "reused": reused, "execution_count": cells, "state_reset": state_reset});
            if ended {
                info["ended"] = json!(true);
            }
            info
        };
        match outcome {
            Cell::Done(payload) => {
                let stdout = format!("{}{}", payload["stdout"].as_str().unwrap_or(""), raw_text);
                let (shown, meta) = head_tail(&clean(&stdout), MAX_STDOUT_BYTES);
                let stderr = clean(payload["stderr"].as_str().unwrap_or(""));
                let stderr = head_tail(&stderr, MAX_STDERR_BYTES).0;
                result.insert("status".into(), json!("success"));
                result.insert("output".into(), json!(shown));
                result.insert("exit_code".into(), json!(0));
                result.insert("tool_calls_made".into(), json!(calls));
                result.insert("duration_seconds".into(), json!(duration));
                let status = payload["status"].as_str().unwrap_or("ok");
                result.insert("kernel".into(), info(status == "exit"));
                result.extend(meta);
                match status {
                    "error" => {
                        let trace = clean(payload["traceback"].as_str().unwrap_or(""));
                        result.insert("status".into(), json!("error"));
                        result.insert("exit_code".into(), json!(1));
                        result.insert(
                            "error".into(),
                            json!(if trace.is_empty() {
                                "Cell raised an exception.".to_owned()
                            } else {
                                trace.clone()
                            }),
                        );
                        result.insert(
                            "output".into(),
                            json!(if stderr.is_empty() && trace.is_empty() {
                                shown
                            } else {
                                with_stderr(&shown, &format!("{stderr}{trace}"))
                            }),
                        );
                    }
                    "exit" => {
                        if !stderr.is_empty() {
                            result.insert("output".into(), json!(with_stderr(&shown, &stderr)));
                        }
                    }
                    _ => {
                        if !stderr.is_empty() {
                            result.insert("output".into(), json!(with_stderr(&shown, &stderr)));
                        }
                    }
                }
                if status == "exit" {
                    discard_and_reap(kernel).await;
                } else {
                    KERNELS.lock().await.insert(session, kernel);
                }
            }
            Cell::TimedOut => {
                let message = format!(
                    "Cell timed out after {}s; the session kernel was killed and its state was lost. The next execute_code call starts a fresh kernel.",
                    timeout.as_secs()
                );
                let (shown, meta) = head_tail(&clean(&raw_text), MAX_STDOUT_BYTES);
                discard_and_reap(kernel).await;
                result.insert("status".into(), json!("timeout"));
                result.insert(
                    "output".into(),
                    json!(if shown.is_empty() {
                        format!("⏰ {message}")
                    } else {
                        format!("{shown}\n\n⏰ {message}")
                    }),
                );
                result.insert("exit_code".into(), json!(-1));
                result.insert("tool_calls_made".into(), json!(calls));
                result.insert("duration_seconds".into(), json!(duration));
                result.insert("kernel".into(), info(false));
                result.extend(meta);
                result.insert("error".into(), json!(message));
            }
            Cell::Died => {
                let detail = clean(raw_text.trim());
                let limit = kernel.memory_limit_mb();
                discard_and_reap(kernel).await;
                result.insert("status".into(), json!("error"));
                result.insert("output".into(), json!(""));
                result.insert("exit_code".into(), json!(-1));
                result.insert("tool_calls_made".into(), json!(calls));
                result.insert("duration_seconds".into(), json!(duration));
                result.insert("kernel".into(), info(false));
                result.insert(
                    "error".into(),
                    json!(format!(
                        "The session kernel died while running the cell{}{}",
                        if detail.is_empty() {
                            ".".to_owned()
                        } else {
                            format!(": {detail}")
                        },
                        limit.map_or_else(String::new, |mb| format!(
                            " It may have reached its memory limit of {mb} MB: process large data in parts. The next cell starts a new kernel without the earlier variables."
                        ))
                    )),
                );
            }
        }
        Value::Object(result)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_tools::FileWorkspace;
    use crate::memory_tool::MemoryTurn;
    use crate::providers::{OpenAiProvider, Provider};
    use crate::skills::SkillCatalog;
    use crate::stall_guards::IntentAckContinuation;
    use crate::todo_tool::TodoStore;
    use crate::tool_policy::ToolPolicy;
    use crate::turn::{ModelRoute, TurnOptions};
    use std::sync::{Arc, Mutex as StdMutex};

    fn test_turn_options<'a>(
        root: &'a Path,
        policy: &'a ToolPolicy,
        intent_ack: &'a IntentAckContinuation,
        approval_timeout_secs: Option<u32>,
    ) -> TurnOptions<'a> {
        TurnOptions {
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
            root,
            profile: None,
            session_id: None,
            single_query: false,
            max_turns: 4,
            approval_timeout_secs,
            terminal_approval_timeout_secs: approval_timeout_secs,
            terminal_local: false,
            compression: None,
            summarizer: None,
            compaction_guard: None,
            unfinished: None,
            keep_phone_numbers: false,
            stall_guards: true,
            intent_ack_continuation: intent_ack,
            terminal_env: None,
            clarify_timeout_secs: 0,
            tools: policy,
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
        }
    }

    #[tokio::test]
    async fn office_writes_in_execute_code_require_write_capability_and_approval() {
        let dir = tempfile::tempdir().unwrap();
        let skills = SkillCatalog::default();
        let policy = ToolPolicy::default();
        let intent_ack = IntentAckContinuation::default();
        let route = ModelRoute {
            provider: Provider::OpenAi(
                OpenAiProvider::new("http://127.0.0.1:1/v1", "test-key", Duration::from_secs(5))
                    .unwrap(),
            ),
            provider_name: "openai",
            model: "test-model".into(),
        };

        let cases = [
            (
                "docx_write",
                "out/report.docx",
                json!({"path": "out/report.docx", "content": "hello"}),
            ),
            (
                "docx_edit",
                "out/edited.docx",
                json!({"path": "in.docx", "out_path": "out/edited.docx", "find_replace": {"a": "b"}}),
            ),
            (
                "pptx_write",
                "out/deck.pptx",
                json!({"path": "out/deck.pptx", "slides": [{"title": "hi"}]}),
            ),
            (
                "pdf_write",
                "out/report.pdf",
                json!({"path": "out/report.pdf", "content": "hello"}),
            ),
            (
                "pdf_edit",
                "out/edited.pdf",
                json!({"path": "in.pdf", "out_path": "out/edited.pdf", "pages": [1]}),
            ),
            (
                "mail_read",
                "out/files",
                json!({"path": "in.eml", "save_dir": "out/files"}),
            ),
            (
                "xlsx_write",
                "out/book.xlsx",
                json!({"path": "out/book.xlsx", "sheets": {"S1": [["a", 1]]}}),
            ),
        ];

        for (tool_name, rel_path, payload) in cases {
            // 1. Without write capability (`approval_timeout_secs: None`), write is refused.
            {
                let options = test_turn_options(dir.path(), &policy, &intent_ack, None);
                let mut files = FileWorkspace::new(dir.path(), None);
                let mut memory_turn = MemoryTurn::default();
                let mut todo = TodoStore::default();
                let mut approve = |_: ApprovalRequest| -> BoxFuture<'_, ApprovalDecision> {
                    Box::pin(async { ApprovalDecision::Approved })
                };
                let mut cx = ToolContext {
                    options: &options,
                    skills: &skills,
                    files: &mut files,
                    memory_turn: &mut memory_turn,
                    todo: &mut todo,
                    approve: &mut approve,
                    route: &route,
                    fallbacks: &[],
                    tool_output: None,
                };
                let mut calls = 0;
                let res = dispatch_sandbox_tool(
                    tool_name,
                    &payload,
                    &SANDBOX_TOOLS,
                    dir.path(),
                    &mut cx,
                    Instant::now() + Duration::from_secs(10),
                    10,
                    &mut calls,
                )
                .await
                .unwrap();
                assert_eq!(res["status"], "approval_unavailable", "{tool_name}: {res}");
                assert!(!dir.path().join(rel_path).exists());
            }

            // 2. With write capability enabled, denied approval blocks creation.
            {
                let options = test_turn_options(dir.path(), &policy, &intent_ack, Some(5));
                let mut files = FileWorkspace::new(dir.path(), None);
                let mut memory_turn = MemoryTurn::default();
                let mut todo = TodoStore::default();
                let seen: Arc<StdMutex<Vec<ApprovalAction>>> = Arc::new(StdMutex::new(Vec::new()));
                let seen_cb = Arc::clone(&seen);
                let mut approve = move |req: ApprovalRequest| -> BoxFuture<'_, ApprovalDecision> {
                    seen_cb.lock().unwrap().push(req.action);
                    Box::pin(async { ApprovalDecision::Denied })
                };
                let mut cx = ToolContext {
                    options: &options,
                    skills: &skills,
                    files: &mut files,
                    memory_turn: &mut memory_turn,
                    todo: &mut todo,
                    approve: &mut approve,
                    route: &route,
                    fallbacks: &[],
                    tool_output: None,
                };
                let mut calls = 0;
                let res = dispatch_sandbox_tool(
                    tool_name,
                    &payload,
                    &SANDBOX_TOOLS,
                    dir.path(),
                    &mut cx,
                    Instant::now() + Duration::from_secs(10),
                    10,
                    &mut calls,
                )
                .await
                .unwrap();
                assert_eq!(res["status"], "approval_denied", "{tool_name}: {res}");
                assert_eq!(*seen.lock().unwrap(), vec![ApprovalAction::CreateFile]);
                assert!(!dir.path().join(rel_path).exists());
            }

            // 3. Approved first write requests CreateFile; overwriting requests ReplaceFile.
            {
                if tool_name == "docx_edit" {
                    let source = json!({"path": "in.docx", "content": "a"});
                    assert_eq!(
                        office_tools::docx_write(dir.path(), None, &source)["status"],
                        "ok"
                    );
                }
                let source = json!({"path": "in.pdf", "content": "a"});
                let written = office_tools::pdf_write(dir.path(), None, &source);
                assert_eq!(written["status"], "ok", "{written}");
                let letter = "Subject: a\r\nMIME-Version: 1.0\r\n\
                    Content-Type: multipart/mixed; boundary=b\r\n\r\n\
                    --b\r\nContent-Type: text/plain\r\n\r\ntext\r\n\
                    --b\r\nContent-Type: text/plain\r\n\
                    Content-Disposition: attachment; filename=a.txt\r\n\r\nfile\r\n--b--\r\n";
                std::fs::write(dir.path().join("in.eml"), letter).unwrap();
                let options = test_turn_options(dir.path(), &policy, &intent_ack, Some(5));
                let mut files = FileWorkspace::new(dir.path(), None);
                let mut memory_turn = MemoryTurn::default();
                let mut todo = TodoStore::default();
                let seen: Arc<StdMutex<Vec<ApprovalAction>>> = Arc::new(StdMutex::new(Vec::new()));
                let seen_cb = Arc::clone(&seen);
                let mut approve = move |req: ApprovalRequest| -> BoxFuture<'_, ApprovalDecision> {
                    seen_cb.lock().unwrap().push(req.action);
                    Box::pin(async { ApprovalDecision::Approved })
                };
                let mut cx = ToolContext {
                    options: &options,
                    skills: &skills,
                    files: &mut files,
                    memory_turn: &mut memory_turn,
                    todo: &mut todo,
                    approve: &mut approve,
                    route: &route,
                    fallbacks: &[],
                    tool_output: None,
                };
                let mut calls = 0;
                let first = dispatch_sandbox_tool(
                    tool_name,
                    &payload,
                    &SANDBOX_TOOLS,
                    dir.path(),
                    &mut cx,
                    Instant::now() + Duration::from_secs(10),
                    10,
                    &mut calls,
                )
                .await
                .unwrap();
                assert_eq!(first["status"], "ok", "{tool_name}: {first}");
                assert!(dir.path().join(rel_path).exists());

                let second = dispatch_sandbox_tool(
                    tool_name,
                    &payload,
                    &SANDBOX_TOOLS,
                    dir.path(),
                    &mut cx,
                    Instant::now() + Duration::from_secs(10),
                    10,
                    &mut calls,
                )
                .await
                .unwrap();
                assert_eq!(second["status"], "ok", "{tool_name}: {second}");
                assert_eq!(
                    *seen.lock().unwrap(),
                    vec![ApprovalAction::CreateFile, ApprovalAction::ReplaceFile]
                );
            }
        }
    }

    #[tokio::test]
    async fn sandbox_http_request_enforces_ssrf_redirects_and_website_blocklist() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let resp = if req.starts_with("GET /redirect-meta ") {
                    "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}"
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let deadline = Instant::now() + Duration::from_secs(10);

        // 1. Default settings block loopback SSRF.
        let blocked =
            sandbox_http_request(&json!({"url": format!("http://{addr}/ok")}), None, deadline)
                .await
                .unwrap();
        assert_eq!(blocked["blocked"], true, "{blocked}");

        // 2. Website blocklist blocks configured domain even when allow_private_urls is true.
        let blocked_web = crate::web_tools::WebSettings {
            allow_private_urls: true,
            website_policy: crate::website_policy::WebsitePolicy {
                enabled: true,
                rules: vec![crate::website_policy::WebsiteRule {
                    pattern: "blocked.example.com".into(),
                    source: "config".into(),
                }],
            },
            ..Default::default()
        };
        let policy_blocked = sandbox_http_request(
            &json!({"url": "https://blocked.example.com/secret"}),
            Some(&blocked_web),
            deadline,
        )
        .await
        .unwrap();
        assert_eq!(policy_blocked["blocked"], true, "{policy_blocked}");

        // 3. allow_private_urls=true permits loopback /ok...
        let priv_web = crate::web_tools::WebSettings {
            allow_private_urls: true,
            ..Default::default()
        };
        let ok_resp = sandbox_http_request(
            &json!({"url": format!("http://{addr}/ok")}),
            Some(&priv_web),
            deadline,
        )
        .await
        .unwrap();
        assert_eq!(ok_resp["status"], 200, "{ok_resp}");
        let body = decode_http_b64(ok_resp["body_b64"].as_str().unwrap()).unwrap();
        assert_eq!(body, b"{\"ok\":true}");

        // 4. ...but redirect to cloud metadata (169.254.169.254) MUST STILL BE BLOCKED!
        let redir_blocked = sandbox_http_request(
            &json!({"url": format!("http://{addr}/redirect-meta")}),
            Some(&priv_web),
            deadline,
        )
        .await
        .unwrap();
        assert_eq!(redir_blocked["blocked"], true, "{redir_blocked}");

        server.abort();
    }

    #[tokio::test]
    async fn dispatch_http_request_requires_web_config_and_approval_for_mutating_methods() {
        let dir = tempfile::tempdir().unwrap();
        let policy = ToolPolicy::default();
        let intent_ack = IntentAckContinuation::default();
        let skills = SkillCatalog::default();
        let route = ModelRoute {
            provider: Provider::OpenAi(
                OpenAiProvider::new("http://127.0.0.1:1/v1", "test-key", Duration::from_secs(5))
                    .unwrap(),
            ),
            provider_name: "openai",
            model: "test-model".into(),
        };

        // 1. When cx.options.web is None, http_request is disabled even for GET.
        {
            let options = test_turn_options(dir.path(), &policy, &intent_ack, Some(5));
            let mut files = FileWorkspace::new(dir.path(), None);
            let mut memory_turn = MemoryTurn::default();
            let mut todo = TodoStore::default();
            let mut approve = |_: ApprovalRequest| -> BoxFuture<'_, ApprovalDecision> {
                Box::pin(async { ApprovalDecision::Approved })
            };
            let mut cx = ToolContext {
                options: &options,
                skills: &skills,
                files: &mut files,
                memory_turn: &mut memory_turn,
                todo: &mut todo,
                approve: &mut approve,
                route: &route,
                fallbacks: &[],
                tool_output: None,
            };
            let mut calls = 0;
            let res = dispatch_sandbox_tool(
                "http_request",
                &json!({"url": "https://example.com/", "method": "GET"}),
                &SANDBOX_TOOLS,
                dir.path(),
                &mut cx,
                Instant::now() + Duration::from_secs(10),
                10,
                &mut calls,
            )
            .await
            .unwrap();
            assert_eq!(res["blocked"], true, "{res}");
        }

        // 1b. When cx.options.web is Some (as CLI/owner always pass) but the session ToolPolicy
        // disables the `web` toolset (e.g. `-t file,terminal`), http_request MUST still be blocked (C1).
        {
            let web = crate::web_tools::WebSettings::default();
            let no_web_cfg: serde_yaml::Value =
                serde_yaml::from_str("platform_toolsets:\n  cli: [file, terminal]\n").unwrap();
            let no_web_policy = ToolPolicy::from_config(&no_web_cfg);
            let mut options = test_turn_options(dir.path(), &no_web_policy, &intent_ack, Some(5));
            options.web = Some(&web);
            let mut files = FileWorkspace::new(dir.path(), None);
            let mut memory_turn = MemoryTurn::default();
            let mut todo = TodoStore::default();
            let mut approve = |_: ApprovalRequest| -> BoxFuture<'_, ApprovalDecision> {
                Box::pin(async { ApprovalDecision::Approved })
            };
            let mut cx = ToolContext {
                options: &options,
                skills: &skills,
                files: &mut files,
                memory_turn: &mut memory_turn,
                todo: &mut todo,
                approve: &mut approve,
                route: &route,
                fallbacks: &[],
                tool_output: None,
            };
            let mut calls = 0;
            let res = dispatch_sandbox_tool(
                "http_request",
                &json!({"url": "https://example.com/", "method": "GET"}),
                &SANDBOX_TOOLS,
                dir.path(),
                &mut cx,
                Instant::now() + Duration::from_secs(10),
                10,
                &mut calls,
            )
            .await
            .unwrap();
            assert_eq!(res["blocked"], true, "{res}");
        }

        // 2. When cx.options.web is Some and web toolset is enabled, POST requires approval and denies if rejected.
        {
            let web = crate::web_tools::WebSettings::default();
            let mut options = test_turn_options(dir.path(), &policy, &intent_ack, Some(5));
            options.web = Some(&web);
            let mut files = FileWorkspace::new(dir.path(), None);
            let mut memory_turn = MemoryTurn::default();
            let mut todo = TodoStore::default();
            let mut approve = |_: ApprovalRequest| -> BoxFuture<'_, ApprovalDecision> {
                Box::pin(async { ApprovalDecision::Denied })
            };
            let mut cx = ToolContext {
                options: &options,
                skills: &skills,
                files: &mut files,
                memory_turn: &mut memory_turn,
                todo: &mut todo,
                approve: &mut approve,
                route: &route,
                fallbacks: &[],
                tool_output: None,
            };
            let mut calls = 0;
            let res = dispatch_sandbox_tool(
                "http_request",
                &json!({"url": "https://example.com/upload", "method": "POST", "body": "data"}),
                &SANDBOX_TOOLS,
                dir.path(),
                &mut cx,
                Instant::now() + Duration::from_secs(10),
                10,
                &mut calls,
            )
            .await
            .unwrap();
            assert_eq!(res["status"], "approval_denied", "{res}");
        }
    }

    #[tokio::test]
    async fn sandbox_http_request_caps_content_length_and_streaming_body_size() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("GET /huge-cl ") {
                    let resp =
                        "HTTP/1.1 200 OK\r\nContent-Length: 50000000\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else {
                    // Chunked response exceeding MAX_HTTP_RESP_BYTES (4 MiB)
                    let header = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(header.as_bytes()).await;
                    let chunk = vec![b'A'; 65536];
                    let chunk_hdr = format!("{:x}\r\n", chunk.len());
                    for _ in 0..80 {
                        if sock.write_all(chunk_hdr.as_bytes()).await.is_err()
                            || sock.write_all(&chunk).await.is_err()
                            || sock.write_all(b"\r\n").await.is_err()
                        {
                            break;
                        }
                    }
                    let _ = sock.write_all(b"0\r\n\r\n").await;
                }
            }
        });

        let priv_web = crate::web_tools::WebSettings {
            allow_private_urls: true,
            ..Default::default()
        };
        let deadline = Instant::now() + Duration::from_secs(10);

        // 1. Oversized Content-Length rejected before reading body.
        let huge = sandbox_http_request(
            &json!({"url": format!("http://{addr}/huge-cl")}),
            Some(&priv_web),
            deadline,
        )
        .await
        .unwrap();
        assert!(
            huge["error"]
                .as_str()
                .is_some_and(|e| e.contains("Content-Length")),
            "{huge}"
        );

        // 2. Oversized chunked stream stops at MAX_HTTP_RESP_BYTES and marks truncated=true.
        let streamed = sandbox_http_request(
            &json!({"url": format!("http://{addr}/chunked-huge")}),
            Some(&priv_web),
            deadline,
        )
        .await
        .unwrap();
        assert_eq!(streamed["status"], 200, "{streamed}");
        assert_eq!(streamed["truncated"], true, "{streamed}");
        let body = decode_http_b64(streamed["body_b64"].as_str().unwrap()).unwrap();
        assert_eq!(body.len(), MAX_HTTP_RESP_BYTES);

        server.abort();
    }

    #[tokio::test]
    async fn sandbox_http_request_blocks_cross_origin_307_and_308_redirects_with_body() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_a = listener_a.local_addr().unwrap();
        let listener_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_b = listener_b.local_addr().unwrap();

        let b_hit = std::sync::Arc::new(AtomicBool::new(false));
        let b_hit_srv = std::sync::Arc::clone(&b_hit);
        let server_b = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener_b.accept().await {
                b_hit_srv.store(true, Ordering::SeqCst);
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
            }
        });

        let server_a = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener_a.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let resp = if req.starts_with("POST /redir307 ") {
                    format!(
                        "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{addr_b}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                } else if req.starts_with("POST /redir308 ") {
                    format!(
                        "HTTP/1.1 308 Permanent Redirect\r\nLocation: http://{addr_b}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                } else if req.starts_with("POST /same-origin ") {
                    format!(
                        "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{addr_a}/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndone"
                        .to_owned()
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let priv_web = crate::web_tools::WebSettings {
            allow_private_urls: true,
            ..Default::default()
        };
        let deadline = Instant::now() + Duration::from_secs(10);

        for path in ["/redir307", "/redir308"] {
            let res = sandbox_http_request(
                &json!({
                    "url": format!("http://{addr_a}{path}"),
                    "method": "POST",
                    "body": "sensitive-payload",
                }),
                Some(&priv_web),
                deadline,
            )
            .await
            .unwrap();
            assert_eq!(res["blocked"], true, "{path}: {res}");
        }
        assert!(
            !b_hit.load(Ordering::SeqCst),
            "cross-origin target must never receive redirected POST body"
        );

        // Same-origin 307 redirect still succeeds.
        let same = sandbox_http_request(
            &json!({
                "url": format!("http://{addr_a}/same-origin"),
                "method": "POST",
                "body": "ok-payload",
            }),
            Some(&priv_web),
            deadline,
        )
        .await
        .unwrap();
        assert_eq!(same["status"], 200, "{same}");

        server_a.abort();
        server_b.abort();
    }

    #[tokio::test]
    async fn terminal_argv_bridge_enforces_terminal_local_timeout_and_approval_policy() {
        // H1 + H2: exercise `dispatch_sandbox_tool("terminal_argv", ...)` end-to-end through
        // `tools::terminal_argv_call` -> `terminal::execute_argv` -> `ApprovalPolicy`.
        let dir = tempfile::tempdir().unwrap();
        let policy = crate::approval_policy::ApprovalPolicy::new(
            crate::approval_policy::ApprovalSettings::default(),
        );
        let tool_policy = ToolPolicy::default();
        let intent_ack = IntentAckContinuation::default();
        let skills = crate::skills::SkillCatalog::default();
        let route = ModelRoute {
            provider: Provider::OpenAi(
                OpenAiProvider::new("http://127.0.0.1:1/v1", "test-key", Duration::from_secs(5))
                    .unwrap(),
            ),
            provider_name: "openai",
            model: "test-model".into(),
        };
        let mut todo = TodoStore::default();
        let mut memory_turn = MemoryTurn::default();
        let mut files = FileWorkspace::new(dir.path(), None);

        // 1. `terminal_local = false` must return `backend_unavailable` just like `terminal`.
        let mut approve_deny = |_req: ApprovalRequest| -> BoxFuture<'_, ApprovalDecision> {
            Box::pin(async { ApprovalDecision::Denied })
        };
        let mut opts_remote = test_turn_options(dir.path(), &tool_policy, &intent_ack, Some(5));
        opts_remote.terminal_local = false;
        opts_remote.approval_policy = Some(&policy);
        let mut cx = ToolContext {
            options: &opts_remote,
            files: &mut files,
            skills: &skills,
            todo: &mut todo,
            memory_turn: &mut memory_turn,
            approve: &mut approve_deny,
            route: &route,
            fallbacks: &[],
            tool_output: None,
        };
        let mut calls = 0usize;
        let res_remote = dispatch_sandbox_tool(
            "terminal_argv",
            &json!({"argv": ["cmd.exe", "/c", "echo hi"]}),
            &["terminal"],
            dir.path(),
            &mut cx,
            Instant::now() + Duration::from_secs(10),
            10,
            &mut calls,
        )
        .await
        .unwrap();
        assert_eq!(res_remote["status"], "backend_unavailable", "{res_remote}");

        // 2. `terminal_approval_timeout_secs = None` must return `approval_unavailable`.
        let mut opts_no_timeout = test_turn_options(dir.path(), &tool_policy, &intent_ack, None);
        opts_no_timeout.terminal_local = true;
        opts_no_timeout.approval_policy = Some(&policy);
        let mut cx2 = ToolContext {
            options: &opts_no_timeout,
            files: &mut files,
            skills: &skills,
            todo: &mut todo,
            memory_turn: &mut memory_turn,
            approve: &mut approve_deny,
            route: &route,
            fallbacks: &[],
            tool_output: None,
        };
        let res_unavail = dispatch_sandbox_tool(
            "terminal_argv",
            &json!({"argv": ["cmd.exe", "/c", "echo hi"]}),
            &["terminal"],
            dir.path(),
            &mut cx2,
            Instant::now() + Duration::from_secs(10),
            10,
            &mut calls,
        )
        .await
        .unwrap();
        assert_eq!(
            res_unavail["status"], "approval_unavailable",
            "{res_unavail}"
        );

        // 3. On Windows, verify hardline `argv` is denied BEFORE calling `approve`, and `Ask`
        // forwards `req.argv` intact so downstream handlers never re-decide on Debug display text.
        #[cfg(target_os = "windows")]
        {
            use std::sync::atomic::{AtomicUsize, Ordering};
            let prompts = Arc::new(AtomicUsize::new(0));
            let p_ref = Arc::clone(&prompts);
            let mut check_approve = move |req: ApprovalRequest| -> BoxFuture<'_, ApprovalDecision> {
                p_ref.fetch_add(1, Ordering::SeqCst);
                assert!(req.argv.is_some(), "Ask request must preserve argv");
                Box::pin(async { ApprovalDecision::Denied })
            };
            let mut opts_win = test_turn_options(dir.path(), &tool_policy, &intent_ack, Some(5));
            opts_win.terminal_local = true;
            opts_win.approval_policy = Some(&policy);
            let mut cx3 = ToolContext {
                options: &opts_win,
                files: &mut files,
                skills: &skills,
                todo: &mut todo,
                memory_turn: &mut memory_turn,
                approve: &mut check_approve,
                route: &route,
                fallbacks: &[],
                tool_output: None,
            };
            let denied_hardline = dispatch_sandbox_tool(
                "terminal_argv",
                &json!({"argv": [r"C:\Windows\System32\format.com", "C:"]}),
                &["terminal"],
                dir.path(),
                &mut cx3,
                Instant::now() + Duration::from_secs(10),
                10,
                &mut calls,
            )
            .await
            .unwrap();
            assert_eq!(
                denied_hardline["status"], "approval_denied",
                "{denied_hardline}"
            );
            assert_eq!(prompts.load(Ordering::SeqCst), 0);

            let asked = dispatch_sandbox_tool(
                "terminal_argv",
                &json!({"argv": ["powershell", "ls\nRemove-Item -Recurse -Force C:\\x"]}),
                &["terminal"],
                dir.path(),
                &mut cx3,
                Instant::now() + Duration::from_secs(10),
                10,
                &mut calls,
            )
            .await
            .unwrap();
            assert_eq!(asked["status"], "approval_denied", "{asked}");
            assert_eq!(prompts.load(Ordering::SeqCst), 1);
        }
    }

    /// Runs this test again in a process of its own, where `HTTP_PROXY` names a trap: setting it
    /// here would reach every other test that makes a request.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sandbox_http_request_ignores_env_proxy_and_pins_dns() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        const TARGET: &str = "HSR_TEST_PROXY_TARGET";
        if let Ok(target) = std::env::var(TARGET) {
            let web = crate::web_tools::WebSettings {
                allow_private_urls: true,
                ..Default::default()
            };
            let reply = sandbox_http_request(
                &json!({"url": target, "method": "GET"}),
                Some(&web),
                Instant::now() + Duration::from_secs(10),
            )
            .await
            .unwrap();
            assert_eq!(reply["status"], 200, "{reply}");
            assert_eq!(reply["body_b64"], "ZGlyZWN0", "{reply}");
            return;
        }

        async fn answer_once(listener: TcpListener, body: &'static str, hit: Arc<AtomicBool>) {
            if let Ok((mut stream, _)) = listener.accept().await {
                hit.store(true, Ordering::SeqCst);
                let mut request = [0u8; 4096];
                let _ = stream.read(&mut request).await;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        }
        let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_url = format!("http://{}/ping", target.local_addr().unwrap());
        let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
        let target_hit = Arc::new(AtomicBool::new(false));
        let proxy_hit = Arc::new(AtomicBool::new(false));
        tokio::spawn(answer_once(target, "direct", Arc::clone(&target_hit)));
        tokio::spawn(answer_once(proxy, "proxied", Arc::clone(&proxy_hit)));

        let output = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "execute_code::tests::sandbox_http_request_ignores_env_proxy_and_pins_dns",
            ])
            .env(TARGET, target_url)
            .env("HTTP_PROXY", &proxy_url)
            .env("http_proxy", &proxy_url)
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        // Also proves that the child ran the test at all.
        assert!(target_hit.load(Ordering::SeqCst));
        assert!(!proxy_hit.load(Ordering::SeqCst));
    }

    #[test]
    fn uses_embedded_python_and_schema_reflect_engine_selection() {
        let embedded_schema = schema(&["read_file"], true);
        let embedded_desc = embedded_schema["function"]["description"].as_str().unwrap();
        assert!(embedded_desc.contains("Built-in RustPython"));
        assert!(embedded_desc.contains("RustPython sandbox limitations"));

        let cpython_schema = schema(&["read_file"], false);
        let cpython_desc = cpython_schema["function"]["description"].as_str().unwrap();
        assert!(!cpython_desc.contains("Built-in RustPython"));
        assert!(!cpython_desc.contains("RustPython sandbox limitations"));

        let env_embedded = vec![
            ("HERMES_PYTHON_ENGINE".to_owned(), "embedded".to_owned()),
            ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
        ];
        let env_rustpython = vec![
            ("HERMES_PYTHON_ENGINE".to_owned(), "RustPython".to_owned()),
            ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
        ];
        let env_no_path: Vec<(String, String)> = Vec::new();

        // Explicitly requesting embedded RustPython never silently falls back to system Python.
        assert_eq!(
            python_engine_policy(Some(&env_embedded), None),
            PythonEnginePolicy::Embedded
        );
        assert_eq!(
            python_engine_policy(Some(&env_rustpython), None),
            PythonEnginePolicy::Embedded
        );

        #[cfg(any(windows, feature = "embedded-python"))]
        {
            assert_eq!(
                select_engine(&env_embedded, None),
                EngineSelection::Embedded
            );
            assert_eq!(
                select_engine(&env_rustpython, None),
                EngineSelection::Embedded
            );
            assert!(uses_embedded_python(Some(&env_embedded), None));
            assert!(uses_embedded_python(Some(&env_rustpython), None));
            assert!(uses_embedded_python(Some(&env_no_path), None));
        }
        #[cfg(not(any(windows, feature = "embedded-python")))]
        {
            assert_eq!(
                select_engine(&env_embedded, None),
                EngineSelection::Error(EMBEDDED_NOT_COMPILED_ERROR)
            );
            assert_eq!(
                select_engine(&env_rustpython, None),
                EngineSelection::Error(EMBEDDED_NOT_COMPILED_ERROR)
            );
            assert!(!uses_embedded_python(Some(&env_embedded), None));
            assert!(!uses_embedded_python(Some(&env_rustpython), None));
            assert!(!uses_embedded_python(Some(&env_no_path), None));
        }

        assert!(is_windows_store_python_stub(Path::new(
            r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\python.exe"
        )));
        assert!(!is_windows_store_python_stub(Path::new(
            r"C:\Python312\python.exe"
        )));
    }

    #[test]
    fn strict_system_python_engine_fails_closed_without_embedded_fallback() {
        let empty_env: Vec<(String, String)> = Vec::new();
        let env_system = vec![("HERMES_PYTHON_ENGINE".to_owned(), " system ".to_owned())];
        let env_cpython = vec![("HERMES_PYTHON_ENGINE".to_owned(), "CPython".to_owned())];
        let env_auto = vec![("HERMES_PYTHON_ENGINE".to_owned(), "auto".to_owned())];

        assert_eq!(
            python_engine_policy(Some(&env_system), None),
            PythonEnginePolicy::System
        );
        assert_eq!(
            python_engine_policy(Some(&env_cpython), None),
            PythonEnginePolicy::System
        );
        assert_eq!(
            python_engine_policy(Some(&empty_env), Some("system")),
            PythonEnginePolicy::System
        );
        assert_eq!(
            python_engine_policy(Some(&env_auto), Some("system")),
            PythonEnginePolicy::Auto
        );

        // Strict system mode never falls back to embedded RustPython when no system Python exists.
        assert_eq!(
            select_engine(&env_system, None),
            EngineSelection::Error(STRICT_SYSTEM_PYTHON_MISSING_ERROR)
        );
        assert_eq!(
            select_engine(&env_cpython, None),
            EngineSelection::Error(STRICT_SYSTEM_PYTHON_MISSING_ERROR)
        );
        assert_eq!(
            select_engine(&empty_env, Some("system")),
            EngineSelection::Error(STRICT_SYSTEM_PYTHON_MISSING_ERROR)
        );
        assert!(!uses_embedded_python(Some(&env_system), None));
        assert!(!uses_embedded_python(Some(&env_cpython), None));
        assert!(!uses_embedded_python(Some(&empty_env), Some("system")));
    }

    #[test]
    fn the_kernel_fits_into_an_argument_of_linux() {
        let tools = ["read_file", "write_file", "vision_analyze", "terminal"];
        assert!(READ_KERNEL.len() < 1_000);
        // One argument may have 128 KiB.
        let size = tcp_kernel_source(&tools).len();
        assert!(size < 100 * 1024, "{size}");
        println!("kernel: {size} bytes");
    }

    #[tokio::test]
    async fn tcp_python_kernel_authenticates_scrubs_token_persists_state_and_bridges_tools() {
        let current_env: Vec<(String, String)> = std::env::vars()
            .filter(|(k, _)| !k.eq_ignore_ascii_case("HERMES_PYTHON_ENGINE"))
            .collect();
        let Some(python) = find_system_python(&current_env) else {
            // Host has no system Python installed; skip live CPython TCP kernel check.
            return;
        };

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().canonical().unwrap();
        std::fs::write(ws.join("note.txt"), "Привет из Windows TCP kernel!\n").unwrap();

        let mut kernel = spawn_tcp_python(&python, &["read_file"], &ws, current_env)
            .await
            .expect("TCP Python kernel should start and authenticate");

        let skills = SkillCatalog::default();
        let policy = ToolPolicy::default();
        let intent_ack = IntentAckContinuation::default();
        let route = ModelRoute {
            provider: Provider::OpenAi(
                OpenAiProvider::new("http://127.0.0.1:1/v1", "test-key", Duration::from_secs(5))
                    .unwrap(),
            ),
            provider_name: "openai",
            model: "test-model".into(),
        };
        let options = test_turn_options(&ws, &policy, &intent_ack, Some(5));
        let mut files = FileWorkspace::new(&ws, None);
        let mut memory_turn = MemoryTurn::default();
        let mut todo = TodoStore::default();
        let mut approve = |_: ApprovalRequest| -> BoxFuture<'_, ApprovalDecision> {
            Box::pin(async { ApprovalDecision::Approved })
        };
        let mut cx = ToolContext {
            options: &options,
            skills: &skills,
            files: &mut files,
            memory_turn: &mut memory_turn,
            todo: &mut todo,
            approve: &mut approve,
            route: &route,
            fallbacks: &[],
            tool_output: None,
        };

        let mut calls = 0usize;
        let cell1 = run_rpc_cell(
            &mut kernel.reader,
            &mut kernel.writer,
            &kernel.tools,
            "import os\nassert '_HERMES_KERNEL_TOKEN' not in os.environ\nassert '_HERMES_KERNEL_PORT' not in os.environ\nstate_val = 41\nprint('cell1-ok')",
            &ws,
            &mut cx,
            Instant::now() + Duration::from_secs(10),
            10,
            &mut calls,
        )
        .await;
        match cell1 {
            Cell::Done(payload) => {
                assert_eq!(payload["status"], "ok", "{payload:?}");
                assert_eq!(payload["stdout"], "cell1-ok\n");
            }
            _ => panic!("expected Cell::Done for cell 1"),
        }

        let cell2 = run_rpc_cell(
            &mut kernel.reader,
            &mut kernel.writer,
            &kernel.tools,
            "from hermes_tools import read_file\nres = read_file('note.txt')\nprint(state_val + 1, res['content'].strip())",
            &ws,
            &mut cx,
            Instant::now() + Duration::from_secs(10),
            10,
            &mut calls,
        )
        .await;
        match cell2 {
            Cell::Done(payload) => {
                assert_eq!(payload["status"], "ok", "{payload:?}");
                let out = payload["stdout"].as_str().unwrap_or("");
                assert!(out.contains("42"), "{out:?}");
                assert!(out.contains("Привет из Windows TCP kernel!"), "{out:?}");
                assert_eq!(calls, 1);
            }
            _ => panic!("expected Cell::Done for cell 2"),
        }

        let _ = kernel.child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(2), kernel.child.wait()).await;
    }

    #[tokio::test]
    async fn sandbox_pdf_extract_images_and_vision_analyze_perform_end_to_end_ocr() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // 1. Local mock vision-capable OpenAI server asserting image_url data URL reaches the model.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let saw_jpeg_data_url = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&saw_jpeg_data_url);
        let server = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                let mut expected_len = None;
                let mut header_end = None;
                loop {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&req[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        expected_len = v.trim().parse::<usize>().ok();
                                    }
                                }
                            }
                        }
                    }
                    if let (Some(he), Some(cl)) = (header_end, expected_len) {
                        if req.len() >= he + cl {
                            break;
                        }
                    }
                }
                let text = String::from_utf8_lossy(&req);
                if text.contains("data:image/jpeg;base64,") {
                    flag.store(true, Ordering::SeqCst);
                }
                let sse = "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"OCR: Invoice #42\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        // 2. Build a minimal 1-page scanned PDF containing an embedded JPEG XObject.
        let fake_jpeg = [
            0xFFu8, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46, 0x00, 0xFF, 0xD9,
        ];
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        let objs: Vec<(u32, Vec<u8>)> = vec![
            (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
            (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
            (
                3,
                b"<< /Type /Page /Parent 2 0 R /Resources << /XObject << /Im1 4 0 R >> >> >>"
                    .to_vec(),
            ),
            (4, {
                let mut v = format!(
                    "<< /Type /XObject /Subtype /Image /Width 32 /Height 32 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode /Length {} >>\nstream\n",
                    fake_jpeg.len()
                )
                .into_bytes();
                v.extend_from_slice(&fake_jpeg);
                v.extend_from_slice(b"\nendstream");
                v
            }),
        ];
        let mut offsets = vec![0usize; objs.len() + 1];
        for (id, body) in &objs {
            offsets[*id as usize] = pdf.len();
            pdf.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let xref_pos = pdf.len();
        pdf.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes(),
        );
        for off in &offsets[1..] {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
                objs.len() + 1
            )
            .as_bytes(),
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let ws = dir.path().join("ws");
        let profile = dir.path().join("profile");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(ws.join("scan.pdf"), &pdf).unwrap();

        let provider = OpenAiProvider::new(
            &format!("http://{addr}/v1"),
            "sk-test",
            Duration::from_secs(10),
        )
        .unwrap();
        let route = ModelRoute {
            provider: Provider::OpenAi(provider),
            provider_name: "custom",
            model: "vision-mock".into(),
        };
        let vision_settings = crate::vision_tool::VisionSettings::default();
        let policy = ToolPolicy::default();
        let intent = IntentAckContinuation::Auto;
        let opts = crate::turn::TurnOptions {
            profile: Some(&profile),
            vision: Some(&vision_settings),
            ..test_turn_options(&ws, &policy, &intent, None)
        };
        let skills = SkillCatalog::default();
        let mut files = FileWorkspace::new(&ws, Some(&profile));
        let mut memory_turn = MemoryTurn::default();
        let mut todo = TodoStore::default();
        let mut approve = |_req: ApprovalRequest| -> crate::tools::BoxFuture<'_, ApprovalDecision> {
            Box::pin(async { ApprovalDecision::Denied })
        };
        let mut cx = ToolContext {
            options: &opts,
            skills: &skills,
            files: &mut files,
            memory_turn: &mut memory_turn,
            todo: &mut todo,
            approve: &mut approve,
            route: &route,
            fallbacks: &[],
            tool_output: None,
        };

        let mut calls = 0usize;
        let deadline = Instant::now() + Duration::from_secs(10);

        // Step 1: pdf_extract_images writes into <profile>/cache/images/ without workspace approval.
        let extracted = dispatch_sandbox_tool(
            "pdf_extract_images",
            &json!({"path": "scan.pdf"}),
            &["read_file", "vision_analyze"],
            &ws,
            &mut cx,
            deadline,
            10,
            &mut calls,
        )
        .await
        .expect("pdf_extract_images");
        assert_eq!(extracted["status"], "ok", "{extracted:?}");
        let img_path = extracted["images"][0]["path"].as_str().expect("img path");
        assert!(img_path.ends_with(".jpg"), "{img_path}");

        // Step 2: vision_analyze reads the extracted cache image and queries the active vision route.
        let ocr = dispatch_sandbox_tool(
            "vision_analyze",
            &json!({"image_url": img_path, "question": "Extract all text verbatim"}),
            &["read_file", "vision_analyze"],
            &ws,
            &mut cx,
            deadline,
            10,
            &mut calls,
        )
        .await
        .expect("vision_analyze");
        assert_eq!(ocr["success"], true, "{ocr:?}");
        assert_eq!(ocr["analysis"], "OCR: Invoice #42");
        assert_eq!(ocr["model_used"], "vision-mock");
        assert_eq!(calls, 2);
        assert!(saw_jpeg_data_url.load(Ordering::SeqCst));
        let _ = server.await;
    }

    #[test]
    fn embedded_python_schema_gates_vision_analyze_on_availability() {
        let with_vision = schema(&["read_file", "vision_analyze"], true);
        let with_desc = with_vision["function"]["description"].as_str().unwrap();
        assert!(with_desc.contains("pdf_extract_images"));
        assert!(with_desc.contains("- vision_analyze("));
        assert!(with_desc.contains(
            "pdf_extract_images, pdf_texts, pdf_labels, pdf_translate, pdf_tables, pdf_compare, pdf_edit, pdf_write, mail_read, dwg_read, dwg_edit, image_edit, vision_analyze, http_request"
        ));

        let without_vision = schema(&["read_file"], true);
        let without_desc = without_vision["function"]["description"].as_str().unwrap();
        assert!(without_desc.contains("pdf_extract_images"));
        assert!(!without_desc.contains("- vision_analyze("));
        assert!(without_desc
            .contains("pdf_extract_images, pdf_texts, pdf_labels, pdf_translate, pdf_tables, pdf_compare, pdf_edit, pdf_write, mail_read, dwg_read, dwg_edit, image_edit, http_request"));
    }

    #[test]
    fn pdf_read_tool_adds_ocr_hint_for_scanned_pdf() {
        let dir = tempfile::tempdir().unwrap();
        let scanned_pdf =
            b"%PDF-1.4\n1 0 obj\n<< /Length 0 >>\nstream\n\nendstream\nendobj\n%%EOF\n";
        std::fs::write(dir.path().join("scan.pdf"), scanned_pdf).unwrap();

        let out = pdf_read_tool(dir.path(), None, &json!({"path": "scan.pdf"}));
        assert_eq!(out["status"], json!("ok"));
        assert_eq!(out["needs_ocr"], json!(true));
        let hint = out["hint"]
            .as_str()
            .expect("scanned pdf should return hint");
        assert!(hint.contains("pdf_extract_images"), "{hint}");
        assert!(hint.contains("vision_analyze"), "{hint}");

        let missing = pdf_read_tool(dir.path(), None, &json!({"path": "missing.pdf"}));
        assert_eq!(missing["status"], json!("error"), "{missing:?}");
        assert!(missing["error"].as_str().is_some());

        let missing_imgs =
            pdf_extract_images_tool(dir.path(), None, &json!({"path": "missing.pdf"}));
        assert_eq!(missing_imgs["status"], json!("error"), "{missing_imgs:?}");
        assert!(missing_imgs["error"].as_str().is_some());

        let bad_pages = pdf_extract_images_tool(
            dir.path(),
            None,
            &json!({"path": "scan.pdf", "pages": "bad-range"}),
        );
        assert_eq!(bad_pages["status"], json!("error"), "{bad_pages:?}");
        assert!(bad_pages["error"].as_str().is_some());
    }

    #[test]
    fn pdf_read_tool_filters_pages_and_reports_page_count() {
        let dir = tempfile::tempdir().unwrap();
        let s1 = "BT (Page One Alpha) Tj ET";
        let s2 = "BT (Page Two Beta) Tj ET";
        let pdf = format!(
            "%PDF-1.4\n\
1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n\
2 0 obj\n<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>\nendobj\n\
3 0 obj\n<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>\nendobj\n\
4 0 obj\n<< /Type /Page /Parent 2 0 R /Contents 6 0 R >>\nendobj\n\
5 0 obj\n<< /Length {} >>\nstream\n{s1}\nendstream\nendobj\n\
6 0 obj\n<< /Length {} >>\nstream\n{s2}\nendstream\nendobj\n\
%%EOF\n",
            s1.len(),
            s2.len()
        );
        std::fs::write(dir.path().join("two_text.pdf"), pdf.as_bytes()).unwrap();

        let p2 = pdf_read_tool(
            dir.path(),
            None,
            &json!({"path": "two_text.pdf", "pages": [2]}),
        );
        assert_eq!(p2["status"], json!("ok"), "{p2:?}");
        assert_eq!(p2["page_count"], json!(2));
        let text2 = p2["text"].as_str().unwrap_or("");
        assert!(text2.contains("Page Two Beta"), "{text2}");
        assert!(!text2.contains("Page One Alpha"), "{text2}");

        let range = pdf_read_tool(
            dir.path(),
            None,
            &json!({"path": "two_text.pdf", "pages": "1-2"}),
        );
        assert_eq!(range["status"], json!("ok"), "{range:?}");
        assert_eq!(range["page_count"], json!(2));
        let text_all = range["text"].as_str().unwrap_or("");
        assert!(text_all.contains("Page One Alpha"), "{text_all}");
        assert!(text_all.contains("Page Two Beta"), "{text_all}");

        let first_last = pdf_read_tool(
            dir.path(),
            None,
            &json!({"path": "two_text.pdf", "first_page": 2, "last_page": 2}),
        );
        assert_eq!(first_last["status"], json!("ok"), "{first_last:?}");
        assert!(first_last["text"]
            .as_str()
            .unwrap_or("")
            .contains("Page Two Beta"));

        let oor = pdf_read_tool(
            dir.path(),
            None,
            &json!({"path": "two_text.pdf", "pages": [99]}),
        );
        assert_eq!(oor["status"], json!("error"), "{oor:?}");
        assert!(oor["error"].as_str().unwrap_or("").contains("out of range"));
    }

    #[test]
    fn pdf_extract_images_accepts_first_last_page_and_string_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let profile = tempfile::tempdir().unwrap();

        let jpeg = vec![
            0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0xFF, 0xD9,
        ];
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        pdf.extend_from_slice(
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>\nendobj\n",
        );
        pdf.extend_from_slice(
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /Resources << /XObject << /Im1 5 0 R >> >> >>\nendobj\n",
        );
        pdf.extend_from_slice(
            b"4 0 obj\n<< /Type /Page /Parent 2 0 R /Resources << /XObject << /Im2 6 0 R >> >> >>\nendobj\n",
        );
        pdf.extend_from_slice(
            format!(
                "5 0 obj\n<< /Type /XObject /Subtype /Image /Width 32 /Height 32 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode /Length {} >>\nstream\n",
                jpeg.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(&jpeg);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        pdf.extend_from_slice(
            format!(
                "6 0 obj\n<< /Type /XObject /Subtype /Image /Width 32 /Height 32 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode /Length {} >>\nstream\n",
                jpeg.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(&jpeg);
        pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");
        std::fs::write(dir.path().join("two.pdf"), &pdf).unwrap();

        let r1 = pdf_extract_images_tool(
            dir.path(),
            Some(profile.path()),
            &json!({"path": "two.pdf", "first_page": 2, "last_page": 2}),
        );
        assert_eq!(r1["status"], json!("ok"), "{r1:?}");
        assert_eq!(r1["page_count"], json!(2));
        // The small picture, and the page itself, which has no text.
        assert_eq!(r1["images"].as_array().unwrap().len(), 2);
        assert_eq!(r1["images"][0]["page"], json!(2));
        assert_eq!(r1["images"][1]["page"], json!(2));
        assert_eq!(r1["images"][1]["rendered"], json!(true));
        assert!(r1["images"][0]["path"]
            .as_str()
            .unwrap()
            .contains("page_002_img_"));

        let r2 = pdf_extract_images_tool(
            dir.path(),
            Some(profile.path()),
            &json!({"path": "two.pdf", "start_page": 1, "end_page": 1}),
        );
        assert_eq!(r2["images"].as_array().unwrap().len(), 2);
        assert_eq!(r2["images"][0]["page"], json!(1));

        let r3 = pdf_extract_images_tool(
            dir.path(),
            Some(profile.path()),
            &json!({"path": "two.pdf", "pages": "1-2"}),
        );
        assert_eq!(r3["images"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn pdf_pages_without_text_and_pictures_are_drawn() {
        let dir = tempfile::tempdir().unwrap();
        let profile = tempfile::tempdir().unwrap();
        let data = crate::pdf_render::tests::vector_pdf(200, 100, &["0 0 9 9 re f"; 3]);
        std::fs::write(dir.path().join("v.pdf"), data).unwrap();
        let run = |args: Value| pdf_extract_images_tool(dir.path(), Some(profile.path()), &args);
        let all = run(json!({"path": "v.pdf", "dpi": 72}));
        assert_eq!(all["status"], "ok", "{all}");
        assert_eq!(all["images"].as_array().unwrap().len(), 3);
        assert_eq!(all["images"][2]["page"], 3);
        assert_eq!(all["images"][2]["width"], 200);
        assert!(Path::new(all["images"][2]["path"].as_str().unwrap()).is_file());
        assert_eq!(all["truncated"], false);
        let some = run(json!({"path": "v.pdf", "pages": [2, 3], "max_images": 1, "render": true}));
        assert_eq!(some["images"].as_array().unwrap().len(), 1);
        assert_eq!(some["images"][0]["page"], 2);
        let part = run(json!({"path": "v.pdf", "pages": [1], "dpi": 72, "clip": [0.5, 0, 1, 1]}));
        assert_eq!(part["images"][0]["width"], 100, "{part}");
        assert_eq!(
            run(json!({"path": "v.pdf", "clip": [0, 0, 5, 1]}))["status"],
            "error"
        );
        let none = run(json!({"path": "v.pdf", "figures": true}));
        assert_eq!(
            (&none["status"], &none["images"]),
            (&json!("ok"), &json!([]))
        );
        assert_eq!(some["truncated"], true);
    }

    #[tokio::test]
    async fn execute_code_accepts_optional_timeout_and_thread_safe_calls() {
        let current_env: Vec<(String, String)> = std::env::vars()
            .filter(|(k, _)| !k.eq_ignore_ascii_case("HERMES_PYTHON_ENGINE"))
            .collect();
        let Some(python) = find_system_python(&current_env) else {
            return;
        };

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().canonical().unwrap();
        for i in 0..4 {
            std::fs::write(ws.join(format!("f{i}.txt")), format!("payload-{i}\n")).unwrap();
        }

        // Verify concurrent ThreadPoolExecutor calls through `_call` never corrupt replies.
        let mut kernel = spawn_tcp_python(&python, &["read_file"], &ws, current_env)
            .await
            .expect("TCP Python kernel");
        let skills = SkillCatalog::default();
        let policy = ToolPolicy::default();
        let intent_ack = IntentAckContinuation::default();
        let route = ModelRoute {
            provider: Provider::OpenAi(
                OpenAiProvider::new("http://127.0.0.1:1/v1", "test-key", Duration::from_secs(5))
                    .unwrap(),
            ),
            provider_name: "openai",
            model: "test-model".into(),
        };
        let options = test_turn_options(&ws, &policy, &intent_ack, Some(5));
        let mut files = FileWorkspace::new(&ws, None);
        let mut memory_turn = MemoryTurn::default();
        let mut todo = TodoStore::default();
        let mut approve = |_: ApprovalRequest| -> BoxFuture<'_, ApprovalDecision> {
            Box::pin(async { ApprovalDecision::Approved })
        };
        let mut cx = ToolContext {
            options: &options,
            skills: &skills,
            files: &mut files,
            memory_turn: &mut memory_turn,
            todo: &mut todo,
            approve: &mut approve,
            route: &route,
            fallbacks: &[],
            tool_output: None,
        };
        let cell = r#"
from concurrent.futures import ThreadPoolExecutor
from hermes_tools import read_file
def fetch(i):
    return read_file(f"f{i}.txt")["content"].strip()
with ThreadPoolExecutor(max_workers=4) as pool:
    results = list(pool.map(fetch, range(4)))
print("|".join(results))
"#;
        let mut calls = 0usize;
        let out = run_rpc_cell(
            &mut kernel.reader,
            &mut kernel.writer,
            &kernel.tools,
            cell,
            &ws,
            &mut cx,
            Instant::now() + Duration::from_secs(15),
            16,
            &mut calls,
        )
        .await;
        let _ = kernel.child.kill().await;
        let payload = match out {
            Cell::Done(payload) => payload,
            _ => panic!("expected Cell::Done for concurrent cell"),
        };
        assert_eq!(payload["status"], json!("ok"), "{payload:?}");
        assert_eq!(calls, 4);
        let stdout = payload["stdout"].as_str().unwrap_or("");
        for i in 0..4 {
            assert!(stdout.contains(&format!("payload-{i}")), "{stdout}");
        }

        // Passing an optional `timeout` argument must no longer fail deserialization.
        let res = call(
            &mut cx,
            &json!({"code": "", "timeout": 120, "extra_hint": true}).to_string(),
        )
        .await;
        let err = res["error"].as_str().unwrap_or("");
        assert!(
            err.contains("No code provided"),
            "timeout/extra fields should deserialize cleanly, got: {res:?}"
        );
    }

    #[tokio::test]
    async fn hermes_tools_expose_docstrings_and_inspect_source_in_cpython() {
        let current_env: Vec<(String, String)> = std::env::vars()
            .filter(|(k, _)| !k.eq_ignore_ascii_case("HERMES_PYTHON_ENGINE"))
            .collect();
        let Some(python) = find_system_python(&current_env) else {
            return;
        };

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().canonical().unwrap();
        let mut kernel = spawn_tcp_python(&python, &["read_file"], &ws, current_env)
            .await
            .expect("spawn TCP Python kernel");

        let skills = SkillCatalog::default();
        let policy = ToolPolicy::default();
        let intent_ack = IntentAckContinuation::default();
        let route = ModelRoute {
            provider: Provider::OpenAi(
                OpenAiProvider::new("http://127.0.0.1:1/v1", "test-key", Duration::from_secs(5))
                    .unwrap(),
            ),
            provider_name: "openai",
            model: "test-model".into(),
        };
        let options = test_turn_options(&ws, &policy, &intent_ack, Some(5));
        let mut files = FileWorkspace::new(&ws, None);
        let mut memory_turn = MemoryTurn::default();
        let mut todo = TodoStore::default();
        let mut approve = |_: ApprovalRequest| -> BoxFuture<'_, ApprovalDecision> {
            Box::pin(async { ApprovalDecision::Approved })
        };
        let mut cx = ToolContext {
            options: &options,
            skills: &skills,
            files: &mut files,
            memory_turn: &mut memory_turn,
            todo: &mut todo,
            approve: &mut approve,
            route: &route,
            fallbacks: &[],
            tool_output: None,
        };
        let cell = r#"
import inspect
import hermes_tools

assert isinstance(hermes_tools.__doc__, str) and len(hermes_tools.__doc__) > 0
for name in [
    "pptx_write",
    "pptx_read",
    "docx_write",
    "docx_read",
    "xlsx_write",
    "xlsx_read",
    "pdf_read",
    "pdf_extract_images",
    "http_request",
    "read_file",
    "json_parse",
    "shell_quote",
    "retry",
]:
    fn = getattr(hermes_tools, name)
    assert isinstance(fn.__doc__, str) and len(fn.__doc__) > 0, name
    assert len(fn.__doc__[:20]) > 0, name
    doc = inspect.getdoc(fn)
    assert isinstance(doc, str) and len(doc) > 0, name
    sig = str(inspect.signature(fn))
    assert sig.startswith("(") and sig.endswith(")"), (name, sig)
    src = inspect.getsource(fn)
    assert src.startswith(f"def {name}("), (name, src[:60])

pptx_doc = hermes_tools.pptx_write.__doc__
for kw in ("slides", "bullets", "table", "theme"):
    assert kw in pptx_doc, (kw, pptx_doc)
print("CPYTHON_INSPECT_OK")
"#;
        let mut calls = 0usize;
        let out = run_rpc_cell(
            &mut kernel.reader,
            &mut kernel.writer,
            &kernel.tools,
            cell,
            &ws,
            &mut cx,
            Instant::now() + Duration::from_secs(15),
            4,
            &mut calls,
        )
        .await;
        let _ = kernel.child.kill().await;
        let payload = match out {
            Cell::Done(payload) => payload,
            _ => panic!("expected Cell::Done for inspect cell"),
        };
        assert_eq!(payload["status"], json!("ok"), "{payload:?}");
        assert!(
            payload["stdout"]
                .as_str()
                .unwrap_or("")
                .contains("CPYTHON_INSPECT_OK"),
            "{payload:?}"
        );
    }
}
