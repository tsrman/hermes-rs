//! Cross-platform clipboard text reader and writer for interactive copy/paste.
//!
//! Uses zero extra crate dependencies:
//! - Windows: direct Win32 `OpenClipboard` / `GetClipboardData` / `SetClipboardData(CF_UNICODETEXT)`
//! - macOS: `pbpaste` / `pbcopy`
//! - Linux / Unix: `wl-paste`/`wl-copy`, `xclip`, `xsel`, WSL `powershell.exe`, `termux-clipboard-*`
//! - SSH / remote TTY fallback on write: OSC 52 (`\x1b]52;c;<base64>\x07`)

#[cfg(unix)]
use std::io::{IsTerminal, Read, Write};
#[cfg(unix)]
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(test)]
use std::cell::RefCell;

#[cfg(unix)]
const CLIPBOARD_TIMEOUT: Duration = Duration::from_millis(1500);
#[cfg(unix)]
const MAX_CLIPBOARD_BYTES: usize = 4 * 1024 * 1024;
#[cfg(any(unix, windows))]
const MAX_CLIPBOARD_IMAGE_BYTES: usize = 20 * 1024 * 1024;
#[cfg(unix)]
const MAX_OSC52_BYTES: usize = 100 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClipboardRead {
    Text(String),
    Empty,
    Unavailable(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClipboardImage {
    pub extension: &'static str,
    pub mime_type: &'static str,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClipboardContent {
    Text(String),
    Image(ClipboardImage),
    Empty,
    Unavailable(String),
}

#[cfg(test)]
thread_local! {
    static TEST_OVERRIDE: RefCell<Option<ClipboardRead>> = const { RefCell::new(None) };
    static TEST_CONTENT_OVERRIDE: RefCell<Option<ClipboardContent>> = const { RefCell::new(None) };
    static TEST_WRITE_LOG: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

#[cfg(test)]
pub(crate) struct TestClipboardGuard {
    prev: Option<ClipboardRead>,
}

#[cfg(test)]
impl Drop for TestClipboardGuard {
    fn drop(&mut self) {
        TEST_OVERRIDE.with(|slot| *slot.borrow_mut() = self.prev.take());
    }
}

#[cfg(test)]
pub(crate) fn override_for_test(value: ClipboardRead) -> TestClipboardGuard {
    let prev = TEST_OVERRIDE.with(|slot| slot.borrow_mut().replace(value));
    TestClipboardGuard { prev }
}

#[cfg(test)]
pub(crate) struct TestClipboardContentGuard {
    prev: Option<ClipboardContent>,
}

#[cfg(test)]
impl Drop for TestClipboardContentGuard {
    fn drop(&mut self) {
        TEST_CONTENT_OVERRIDE.with(|slot| *slot.borrow_mut() = self.prev.take());
    }
}

#[cfg(test)]
pub(crate) fn override_content_for_test(value: ClipboardContent) -> TestClipboardContentGuard {
    let prev = TEST_CONTENT_OVERRIDE.with(|slot| slot.borrow_mut().replace(value));
    TestClipboardContentGuard { prev }
}

#[cfg(test)]
pub(crate) struct TestWriteCaptureGuard {
    prev: Option<Vec<String>>,
}

#[cfg(test)]
impl TestWriteCaptureGuard {
    pub(crate) fn writes(&self) -> Vec<String> {
        TEST_WRITE_LOG.with(|slot| slot.borrow().clone().unwrap_or_default())
    }
}

#[cfg(test)]
impl Drop for TestWriteCaptureGuard {
    fn drop(&mut self) {
        TEST_WRITE_LOG.with(|slot| *slot.borrow_mut() = self.prev.take());
    }
}

#[cfg(test)]
pub(crate) fn capture_writes_for_test() -> TestWriteCaptureGuard {
    let prev = TEST_WRITE_LOG.with(|slot| slot.borrow_mut().replace(Vec::new()));
    TestWriteCaptureGuard { prev }
}

/// Read plain UTF-8 text from the operating system clipboard.
pub fn read_text() -> ClipboardRead {
    #[cfg(test)]
    if let Some(mocked) = TEST_OVERRIDE.with(|slot| slot.borrow().clone()) {
        return mocked;
    }

    read_text_platform()
}

/// Read plain UTF-8 text or an image from the operating system clipboard.
pub fn read_content() -> ClipboardContent {
    #[cfg(test)]
    {
        if let Some(mocked) = TEST_CONTENT_OVERRIDE.with(|slot| slot.borrow().clone()) {
            return mocked;
        }
        if let Some(mocked) = TEST_OVERRIDE.with(|slot| slot.borrow().clone()) {
            return match mocked {
                ClipboardRead::Text(t) => ClipboardContent::Text(t),
                ClipboardRead::Empty => ClipboardContent::Empty,
                ClipboardRead::Unavailable(msg) => ClipboardContent::Unavailable(msg),
            };
        }
    }

    read_content_platform()
}

/// Write plain UTF-8 text to the operating system clipboard (with OSC 52 fallback on remote TTYs).
pub fn write_text(text: &str) -> Result<(), String> {
    #[cfg(test)]
    {
        let captured = TEST_WRITE_LOG.with(|slot| {
            if let Some(log) = slot.borrow_mut().as_mut() {
                log.push(text.to_owned());
                true
            } else {
                false
            }
        });
        if captured {
            return Ok(());
        }
    }

    write_text_platform(text)
}

#[cfg(windows)]
fn read_text_platform() -> ClipboardRead {
    use core::ffi::c_void;
    use std::ptr::null_mut;
    use std::time::Duration;

    const CF_UNICODETEXT: u32 = 13;
    const MAX_UTF16_UNITS: usize = 4 * 1024 * 1024;

    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(hwnd_new_owner: *mut c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn GetClipboardData(format: u32) -> *mut c_void;
        fn IsClipboardFormatAvailable(format: u32) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalLock(hmem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(hmem: *mut c_void) -> i32;
    }

    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                CloseClipboard();
            }
        }
    }

    struct GlobalLockGuard(*mut c_void);
    impl Drop for GlobalLockGuard {
        fn drop(&mut self) {
            unsafe {
                GlobalUnlock(self.0);
            }
        }
    }

    let mut opened = false;
    for _ in 0..5 {
        if unsafe { OpenClipboard(null_mut()) } != 0 {
            opened = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if !opened {
        return ClipboardRead::Unavailable("Clipboard is busy".into());
    }
    let _guard = ClipboardGuard;

    if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) } == 0 {
        return ClipboardRead::Empty;
    }

    let handle = unsafe { GetClipboardData(CF_UNICODETEXT) };
    if handle.is_null() {
        return ClipboardRead::Empty;
    }

    let ptr = unsafe { GlobalLock(handle) } as *const u16;
    if ptr.is_null() {
        return ClipboardRead::Unavailable("Failed to lock clipboard data".into());
    }
    let _lock_guard = GlobalLockGuard(handle);

    let mut len = 0usize;
    while len < MAX_UTF16_UNITS {
        if unsafe { *ptr.add(len) } == 0 {
            break;
        }
        len += 1;
    }
    if len == 0 {
        return ClipboardRead::Empty;
    }

    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
    let text = String::from_utf16_lossy(slice);
    if text.is_empty() {
        ClipboardRead::Empty
    } else {
        ClipboardRead::Text(text)
    }
}

#[cfg(windows)]
fn read_content_platform() -> ClipboardContent {
    use core::ffi::c_void;
    use std::ptr::null_mut;
    use std::time::Duration;

    const CF_DIB: u32 = 8;
    const CF_UNICODETEXT: u32 = 13;
    const CF_DIBV5: u32 = 17;
    const MAX_UTF16_UNITS: usize = 4 * 1024 * 1024;

    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(hwnd_new_owner: *mut c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn GetClipboardData(format: u32) -> *mut c_void;
        fn IsClipboardFormatAvailable(format: u32) -> i32;
        fn RegisterClipboardFormatW(name: *const u16) -> u32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalLock(hmem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(hmem: *mut c_void) -> i32;
        fn GlobalSize(hmem: *mut c_void) -> usize;
    }

    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                CloseClipboard();
            }
        }
    }

    struct GlobalLockGuard(*mut c_void);
    impl Drop for GlobalLockGuard {
        fn drop(&mut self) {
            unsafe {
                GlobalUnlock(self.0);
            }
        }
    }

    let read_format_bytes = |format: u32| -> Option<Vec<u8>> {
        if format == 0 || unsafe { IsClipboardFormatAvailable(format) } == 0 {
            return None;
        }
        let handle = unsafe { GetClipboardData(format) };
        if handle.is_null() {
            return None;
        }
        let size = unsafe { GlobalSize(handle) };
        if size == 0 || size > MAX_CLIPBOARD_IMAGE_BYTES {
            return None;
        }
        let ptr = unsafe { GlobalLock(handle) } as *const u8;
        if ptr.is_null() {
            return None;
        }
        let _lock = GlobalLockGuard(handle);
        Some(unsafe { std::slice::from_raw_parts(ptr, size) }.to_vec())
    };

    let mut opened = false;
    for _ in 0..5 {
        if unsafe { OpenClipboard(null_mut()) } != 0 {
            opened = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if !opened {
        return ClipboardContent::Unavailable("Clipboard is busy".into());
    }
    let _guard = ClipboardGuard;

    if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) } != 0 {
        let handle = unsafe { GetClipboardData(CF_UNICODETEXT) };
        if !handle.is_null() {
            let ptr = unsafe { GlobalLock(handle) } as *const u16;
            if !ptr.is_null() {
                let _lock_guard = GlobalLockGuard(handle);
                let mut len = 0usize;
                while len < MAX_UTF16_UNITS {
                    if unsafe { *ptr.add(len) } == 0 {
                        break;
                    }
                    len += 1;
                }
                if len > 0 {
                    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
                    let text = String::from_utf16_lossy(slice);
                    if !text.is_empty() {
                        return ClipboardContent::Text(text);
                    }
                }
            }
        }
    }

    // Check native encoded image formats first (PNG, JPEG, GIF, WebP).
    for name in ["PNG", "image/png", "JFIF", "GIF", "image/webp"] {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let fmt = unsafe { RegisterClipboardFormatW(wide.as_ptr()) };
        if let Some(bytes) = read_format_bytes(fmt) {
            if let Some((extension, mime_type)) =
                hermes_runtime::mcp_media::detect_image_format(&bytes)
            {
                return ClipboardContent::Image(ClipboardImage {
                    extension,
                    mime_type,
                    bytes,
                });
            }
        }
    }

    // Fall back to CF_DIBV5 / CF_DIB (Snipping Tool, Win+Shift+S, PrtScn, Paint).
    if let Some(dib) = read_format_bytes(CF_DIBV5).or_else(|| read_format_bytes(CF_DIB)) {
        match hermes_runtime::mcp_media::dib_to_png(&dib) {
            Ok(bytes) => {
                return ClipboardContent::Image(ClipboardImage {
                    extension: "png",
                    mime_type: "image/png",
                    bytes,
                });
            }
            Err(err) => return ClipboardContent::Unavailable(err),
        }
    }

    ClipboardContent::Empty
}

#[cfg(target_os = "macos")]
fn read_text_platform() -> ClipboardRead {
    let mut cmd = Command::new("pbpaste");
    if std::env::var_os("LANG").is_none() && std::env::var_os("LC_CTYPE").is_none() {
        cmd.env("LC_CTYPE", "UTF-8");
    }
    match run_clipboard_command(&mut cmd) {
        CmdResult::Output(text) if !text.is_empty() => ClipboardRead::Text(text),
        CmdResult::Output(_) | CmdResult::Failed => ClipboardRead::Empty,
        CmdResult::NotFound => {
            ClipboardRead::Unavailable("Clipboard unavailable (`pbpaste` not found)".into())
        }
    }
}

#[cfg(target_os = "macos")]
fn read_content_platform() -> ClipboardContent {
    match read_text_platform() {
        ClipboardRead::Text(text) => return ClipboardContent::Text(text),
        ClipboardRead::Unavailable(msg) => {
            // Still try image tools if pbpaste was missing.
            if let Some(img) = read_macos_image() {
                return ClipboardContent::Image(img);
            }
            return ClipboardContent::Unavailable(msg);
        }
        ClipboardRead::Empty => {}
    }

    match read_macos_image() {
        Some(img) => ClipboardContent::Image(img),
        None => ClipboardContent::Empty,
    }
}

#[cfg(target_os = "macos")]
fn read_macos_image() -> Option<ClipboardImage> {
    // 1. Prefer `pngpaste -` if installed.
    let mut cmd = Command::new("pngpaste");
    cmd.arg("-");
    if let CmdBytesResult::Output(bytes) =
        run_clipboard_bytes_command(&mut cmd, MAX_CLIPBOARD_IMAGE_BYTES)
    {
        if let Some((extension, mime_type)) = hermes_runtime::mcp_media::detect_image_format(&bytes)
        {
            return Some(ClipboardImage {
                extension,
                mime_type,
                bytes,
            });
        }
    }

    // 2. Fallback to built-in `osascript` writing into a private temporary file.
    let pid = std::process::id();
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = std::env::temp_dir().join(format!("hsr-clip-{pid}-{ts}.img"));
    let path_str = tmp_path.to_str()?;

    for class in ["«class PNGf»", "JPEG picture", "GIF picture"] {
        let script = format!(
            "set fp to open for access POSIX file \"{path_str}\" with write permission\n\
             try\n\
               set eof of fp to 0\n\
               write (the clipboard as {class}) to fp\n\
               close access fp\n\
             on error\n\
               close access fp\n\
               error \"no image\"\n\
             end try"
        );
        let mut osa = Command::new("osascript");
        osa.arg("-e").arg(script);
        let ok = matches!(run_clipboard_command(&mut osa), CmdResult::Output(_));
        let bytes = if ok {
            std::fs::read(&tmp_path).ok()
        } else {
            None
        };
        let _ = std::fs::remove_file(&tmp_path);
        if let Some(bytes) = bytes {
            if bytes.len() <= MAX_CLIPBOARD_IMAGE_BYTES {
                if let Some((extension, mime_type)) =
                    hermes_runtime::mcp_media::detect_image_format(&bytes)
                {
                    return Some(ClipboardImage {
                        extension,
                        mime_type,
                        bytes,
                    });
                }
            }
        }
    }
    None
}

#[cfg(all(unix, not(target_os = "macos")))]
fn read_text_platform() -> ClipboardRead {
    let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let has_x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
    let is_wsl =
        std::env::var_os("WSL_DISTRO_NAME").is_some() || std::env::var_os("WSL_INTEROP").is_some();

    let mut candidates: Vec<(&str, &[&str], bool)> = Vec::new();
    if has_wayland {
        candidates.push(("wl-paste", &["--no-newline"], false));
    }
    if has_x11 {
        candidates.push(("xclip", &["-o", "-selection", "clipboard"], false));
        candidates.push(("xsel", &["--clipboard", "--output"], false));
    }
    if !has_wayland && !has_x11 {
        candidates.push(("wl-paste", &["--no-newline"], false));
        candidates.push(("xclip", &["-o", "-selection", "clipboard"], false));
        candidates.push(("xsel", &["--clipboard", "--output"], false));
    }
    if is_wsl {
        candidates.push((
            "powershell.exe",
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; Get-Clipboard -Raw",
            ],
            true,
        ));
    }
    candidates.push(("termux-clipboard-get", &[], false));

    let mut saw_tool = false;
    for (program, args, strip_single_trailing_newline) in candidates {
        let mut cmd = Command::new(program);
        cmd.args(args);
        match run_clipboard_command(&mut cmd) {
            CmdResult::Output(mut text) => {
                saw_tool = true;
                if strip_single_trailing_newline {
                    if let Some(stripped) = text.strip_suffix("\r\n") {
                        text = stripped.to_owned();
                    } else if let Some(stripped) = text.strip_suffix('\n') {
                        text = stripped.to_owned();
                    }
                }
                if !text.is_empty() {
                    return ClipboardRead::Text(text);
                }
            }
            CmdResult::Failed => {
                saw_tool = true;
            }
            CmdResult::NotFound => {}
        }
    }

    if saw_tool {
        ClipboardRead::Empty
    } else {
        ClipboardRead::Unavailable(
            "Clipboard unavailable (install wl-paste or xclip, or use terminal paste)".into(),
        )
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn read_content_platform() -> ClipboardContent {
    const TEXT_MIMES: &[&str] = &[
        "text/plain;charset=utf-8",
        "UTF8_STRING",
        "text/plain",
        "STRING",
        "TEXT",
    ];
    const IMAGE_MIMES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];

    fn pick_mime<'a>(targets: &str, preferred: &'a [&'a str]) -> Option<&'a str> {
        preferred.iter().copied().find(|want| {
            targets
                .lines()
                .any(|line| line.trim().eq_ignore_ascii_case(want))
        })
    }

    let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let has_x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
    let is_wsl =
        std::env::var_os("WSL_DISTRO_NAME").is_some() || std::env::var_os("WSL_INTEROP").is_some();

    let mut saw_tool = false;

    // 1. Wayland: always inspect `--list-types` first so image clipboards are never decoded as
    //    garbled UTF-8 text.
    if has_wayland {
        let mut list_cmd = Command::new("wl-paste");
        list_cmd.arg("--list-types");
        match run_clipboard_command(&mut list_cmd) {
            CmdResult::Output(targets) => {
                saw_tool = true;
                if let Some(mime) = pick_mime(&targets, TEXT_MIMES) {
                    let mut cmd = Command::new("wl-paste");
                    cmd.args(["--no-newline", "--type", mime]);
                    if let CmdResult::Output(text) = run_clipboard_command(&mut cmd) {
                        if !text.is_empty() {
                            return ClipboardContent::Text(text);
                        }
                    }
                } else if let Some(mime) = pick_mime(&targets, IMAGE_MIMES) {
                    let mut cmd = Command::new("wl-paste");
                    cmd.args(["--no-newline", "--type", mime]);
                    if let CmdBytesResult::Output(bytes) =
                        run_clipboard_bytes_command(&mut cmd, MAX_CLIPBOARD_IMAGE_BYTES)
                    {
                        if let Some((extension, mime_type)) =
                            hermes_runtime::mcp_media::detect_image_format(&bytes)
                        {
                            return ClipboardContent::Image(ClipboardImage {
                                extension,
                                mime_type,
                                bytes,
                            });
                        }
                    }
                }
            }
            CmdResult::Failed => {
                saw_tool = true;
            }
            CmdResult::NotFound => {}
        }
    }

    // 2. X11 (also works over `ssh -X` / `-Y`): inspect `TARGETS` first.
    if has_x11 {
        let mut targets_cmd = Command::new("xclip");
        targets_cmd.args(["-o", "-selection", "clipboard", "-t", "TARGETS"]);
        match run_clipboard_command(&mut targets_cmd) {
            CmdResult::Output(targets) => {
                saw_tool = true;
                if pick_mime(&targets, TEXT_MIMES).is_some() {
                    let mut cmd = Command::new("xclip");
                    cmd.args(["-o", "-selection", "clipboard"]);
                    if let CmdResult::Output(text) = run_clipboard_command(&mut cmd) {
                        if !text.is_empty() {
                            return ClipboardContent::Text(text);
                        }
                    }
                } else if let Some(mime) = pick_mime(&targets, IMAGE_MIMES) {
                    let mut cmd = Command::new("xclip");
                    cmd.args(["-o", "-selection", "clipboard", "-t", mime]);
                    if let CmdBytesResult::Output(bytes) =
                        run_clipboard_bytes_command(&mut cmd, MAX_CLIPBOARD_IMAGE_BYTES)
                    {
                        if let Some((extension, mime_type)) =
                            hermes_runtime::mcp_media::detect_image_format(&bytes)
                        {
                            return ClipboardContent::Image(ClipboardImage {
                                extension,
                                mime_type,
                                bytes,
                            });
                        }
                    }
                }
            }
            CmdResult::Failed => {
                saw_tool = true;
            }
            CmdResult::NotFound => {
                let mut xsel = Command::new("xsel");
                xsel.args(["--clipboard", "--output"]);
                match run_clipboard_command(&mut xsel) {
                    CmdResult::Output(text) => {
                        saw_tool = true;
                        if !text.is_empty() {
                            return ClipboardContent::Text(text);
                        }
                    }
                    CmdResult::Failed => {
                        saw_tool = true;
                    }
                    CmdResult::NotFound => {}
                }
            }
        }
    }

    // 3. WSL fallback via Windows PowerShell (text first, then image as base64 PNG).
    if is_wsl {
        let mut text_cmd = Command::new("powershell.exe");
        text_cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; Get-Clipboard -Raw",
        ]);
        match run_clipboard_command(&mut text_cmd) {
            CmdResult::Output(mut text) => {
                saw_tool = true;
                if let Some(stripped) = text.strip_suffix("\r\n") {
                    text = stripped.to_owned();
                } else if let Some(stripped) = text.strip_suffix('\n') {
                    text = stripped.to_owned();
                }
                if !text.is_empty() {
                    return ClipboardContent::Text(text);
                }
            }
            CmdResult::Failed => {
                saw_tool = true;
            }
            CmdResult::NotFound => {}
        }

        let mut img_cmd = Command::new("powershell.exe");
        img_cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Add-Type -AssemblyName System.Windows.Forms; Add-Type -AssemblyName System.Drawing; $img = [System.Windows.Forms.Clipboard]::GetImage(); if ($null -ne $img) { $ms = New-Object System.IO.MemoryStream; $img.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png); [Convert]::ToBase64String($ms.ToArray()) }",
        ]);
        if let CmdBytesResult::Output(raw_b64) =
            run_clipboard_bytes_command(&mut img_cmd, MAX_CLIPBOARD_IMAGE_BYTES * 4 / 3 + 1024)
        {
            saw_tool = true;
            let trimmed = String::from_utf8_lossy(&raw_b64);
            let trimmed = trimmed.trim();
            if !trimmed.is_empty() {
                if let Ok(bytes) = hermes_runtime::mcp_media::decode_base64_lenient_bytes(trimmed) {
                    if bytes.len() <= MAX_CLIPBOARD_IMAGE_BYTES {
                        if let Some((extension, mime_type)) =
                            hermes_runtime::mcp_media::detect_image_format(&bytes)
                        {
                            return ClipboardContent::Image(ClipboardImage {
                                extension,
                                mime_type,
                                bytes,
                            });
                        }
                    }
                }
            }
        }
    }

    // 4. Termux fallback (text).
    let mut termux = Command::new("termux-clipboard-get");
    match run_clipboard_command(&mut termux) {
        CmdResult::Output(text) => {
            saw_tool = true;
            if !text.is_empty() {
                return ClipboardContent::Text(text);
            }
        }
        CmdResult::Failed => {
            saw_tool = true;
        }
        CmdResult::NotFound => {}
    }

    if saw_tool {
        ClipboardContent::Empty
    } else {
        ClipboardContent::Unavailable(
            "Clipboard unavailable (install wl-paste or xclip, or paste data:image/...;base64,...)"
                .into(),
        )
    }
}

#[cfg(not(any(unix, windows)))]
fn read_text_platform() -> ClipboardRead {
    ClipboardRead::Unavailable("Clipboard paste is not supported on this platform".into())
}

#[cfg(not(any(unix, windows)))]
fn read_content_platform() -> ClipboardContent {
    ClipboardContent::Unavailable("Clipboard paste is not supported on this platform".into())
}

#[cfg(unix)]
enum CmdResult {
    Output(String),
    Failed,
    NotFound,
}

#[cfg(unix)]
enum CmdBytesResult {
    Output(Vec<u8>),
    TooLarge,
    Failed,
    NotFound,
}

#[cfg(unix)]
fn run_clipboard_bytes_command(cmd: &mut Command, max_bytes: usize) -> CmdBytesResult {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return CmdBytesResult::NotFound,
        Err(_) => return CmdBytesResult::Failed,
    };

    let stdout = child.stdout.take();
    let cap = max_bytes.saturating_add(1) as u64;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(out) = stdout {
            let _ = out.take(cap).read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + CLIPBOARD_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let bytes = reader.join().unwrap_or_default();
    if bytes.len() > max_bytes {
        return CmdBytesResult::TooLarge;
    }
    match status {
        Some(st) if st.success() => CmdBytesResult::Output(bytes),
        _ => CmdBytesResult::Failed,
    }
}

#[cfg(unix)]
fn run_clipboard_command(cmd: &mut Command) -> CmdResult {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return CmdResult::NotFound,
        Err(_) => return CmdResult::Failed,
    };

    let stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(out) = stdout {
            let _ = out.take(MAX_CLIPBOARD_BYTES as u64).read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + CLIPBOARD_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let bytes = reader.join().unwrap_or_default();
    match status {
        Some(st) if st.success() => CmdResult::Output(String::from_utf8_lossy(&bytes).into_owned()),
        _ => CmdResult::Failed,
    }
}

#[cfg(windows)]
fn write_text_platform(text: &str) -> Result<(), String> {
    use core::ffi::c_void;
    use std::ptr::null_mut;
    use std::time::Duration;

    const CF_UNICODETEXT: u32 = 13;
    const GMEM_MOVEABLE: u32 = 0x0002;

    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(hwnd_new_owner: *mut c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(format: u32, hmem: *mut c_void) -> *mut c_void;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> *mut c_void;
        fn GlobalFree(hmem: *mut c_void) -> *mut c_void;
        fn GlobalLock(hmem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(hmem: *mut c_void) -> i32;
    }

    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                CloseClipboard();
            }
        }
    }

    let mut opened = false;
    for _ in 0..5 {
        if unsafe { OpenClipboard(null_mut()) } != 0 {
            opened = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if !opened {
        return Err("Clipboard is busy".into());
    }
    let _guard = ClipboardGuard;

    if unsafe { EmptyClipboard() } == 0 {
        return Err("Failed to clear clipboard".into());
    }

    let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = utf16.len() * std::mem::size_of::<u16>();
    let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) };
    if hmem.is_null() {
        return Err("Failed to allocate clipboard memory".into());
    }

    let dst = unsafe { GlobalLock(hmem) } as *mut u16;
    if dst.is_null() {
        unsafe {
            GlobalFree(hmem);
        }
        return Err("Failed to lock clipboard memory".into());
    }
    unsafe {
        std::ptr::copy_nonoverlapping(utf16.as_ptr(), dst, utf16.len());
        GlobalUnlock(hmem);
    }

    if unsafe { SetClipboardData(CF_UNICODETEXT, hmem) }.is_null() {
        unsafe {
            GlobalFree(hmem);
        }
        return Err("Failed to write clipboard data".into());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn write_text_platform(text: &str) -> Result<(), String> {
    let mut cmd = Command::new("pbcopy");
    if std::env::var_os("LANG").is_none() && std::env::var_os("LC_CTYPE").is_none() {
        cmd.env("LC_CTYPE", "UTF-8");
    }
    match run_clipboard_write_command(&mut cmd, text) {
        CmdResult::Output(_) => Ok(()),
        CmdResult::Failed | CmdResult::NotFound => {
            write_osc52_fallback(text, "Clipboard unavailable (`pbcopy` failed)".into())
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn write_text_platform(text: &str) -> Result<(), String> {
    let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let has_x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
    let is_wsl =
        std::env::var_os("WSL_DISTRO_NAME").is_some() || std::env::var_os("WSL_INTEROP").is_some();

    let mut candidates: Vec<(&str, &[&str])> = Vec::new();
    if has_wayland {
        candidates.push(("wl-copy", &[]));
    }
    if has_x11 {
        candidates.push(("xclip", &["-i", "-selection", "clipboard"]));
        candidates.push(("xsel", &["--clipboard", "--input"]));
    }
    if !has_wayland && !has_x11 {
        candidates.push(("wl-copy", &[]));
        candidates.push(("xclip", &["-i", "-selection", "clipboard"]));
        candidates.push(("xsel", &["--clipboard", "--input"]));
    }
    if is_wsl {
        candidates.push((
            "powershell.exe",
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "[Console]::InputEncoding = [System.Text.Encoding]::UTF8; [System.Console]::In.ReadToEnd() | Set-Clipboard",
            ],
        ));
    }
    candidates.push(("termux-clipboard-set", &[]));

    for (program, args) in candidates {
        let mut cmd = Command::new(program);
        cmd.args(args);
        if matches!(
            run_clipboard_write_command(&mut cmd, text),
            CmdResult::Output(_)
        ) {
            return Ok(());
        }
    }

    write_osc52_fallback(
        text,
        "Clipboard unavailable (install wl-copy or xclip)".into(),
    )
}

#[cfg(not(any(unix, windows)))]
fn write_text_platform(_text: &str) -> Result<(), String> {
    Err("Clipboard copy is not supported on this platform".into())
}

#[cfg(unix)]
fn run_clipboard_write_command(cmd: &mut Command, text: &str) -> CmdResult {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return CmdResult::NotFound,
        Err(_) => return CmdResult::Failed,
    };

    let bytes = text.as_bytes().to_vec();
    let writer = child.stdin.take().map(|mut stdin| {
        std::thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
            let _ = stdin.flush();
        })
    });

    let deadline = Instant::now() + CLIPBOARD_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    if let Some(handle) = writer {
        let _ = handle.join();
    }

    match status {
        Some(st) if st.success() => CmdResult::Output(String::new()),
        _ => CmdResult::Failed,
    }
}

#[cfg(unix)]
fn write_osc52_fallback(text: &str, fallback_err: String) -> Result<(), String> {
    let mut stdout = std::io::stdout();
    if !stdout.is_terminal() || text.len() > MAX_OSC52_BYTES {
        return Err(fallback_err);
    }
    let encoded = encode_base64(text.as_bytes());
    write!(stdout, "\x1b]52;c;{encoded}\x07")
        .and_then(|_| stdout.flush())
        .map_err(|_| fallback_err)
}

#[cfg(any(unix, test))]
fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_encodes_ascii_and_utf8() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64("Привет".as_bytes()), "0J/RgNC40LLQtdGC");
    }
}
