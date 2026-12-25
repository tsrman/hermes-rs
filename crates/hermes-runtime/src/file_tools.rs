use crate::paths::PathExt;
use std::collections::HashMap;
use std::future::Future;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use ring::digest::{digest, SHA256};

use crate::redact::{is_secret_file_arg, redact_file_read};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod directory;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod linux;
mod search;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod windows;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use linux as platform;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
use windows as platform;

pub(crate) use search::{search_schema, SEARCH_FILES};

const READ_LIMIT: u64 = 10_000_000;
const WRITE_LIMIT: usize = 1_048_576;
const MAX_DIR_ENTRIES: usize = 500;
pub(crate) const WRITE_FILE: &str = "write_file";
pub(crate) const PATCH: &str = "patch";

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ApprovalRequest {
    pub target: String,
    pub content: String,
    pub action: ApprovalAction,
    pub timeout_secs: u32,
    /// Original unescaped `argv` for direct `CreateProcessW` launches (`terminal_argv`); inspected
    /// by `ApprovalPolicy::{decide, explain, remember, remember_always}` instead of the human
    /// display `content` so downstream handlers never diverge from the initial decision (B1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argv: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ApprovalAction {
    CreateFile,
    ReplaceFile,
    RunCommand,
    /// Python source for `execute_code`; `target` is the directory it runs in.
    RunCode,
    /// Changes to skills: `content` describes every operation.
    ManageSkills,
    /// Invocation of an MCP tool on a server with `approval: writes|ask`.
    McpCall,
    /// Questions for the person: `content` holds them as JSON and the reply is `Answered`.
    Clarify,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ApprovalDecision {
    Approved,
    Denied,
    TimedOut,
    Unavailable,
    /// The reply to `Clarify`: `{"answers": {...}, "outcome": ...}` as JSON.
    Answered(String),
}

pub(crate) struct FileWorkspace<'a> {
    root: &'a Path,
    /// Protected profile roots (active profile store plus sibling `~/.hermes` / `~/.hsr` homes).
    protected_profiles: Vec<PathBuf>,
    /// Exact selected profile directory, whose `cache/spillover` and `cache/documents`
    /// subtrees are readable (read-only) by `read_file` for spilled MCP results and blobs,
    /// and whose `cache/scratch` subtree is readable and writable for temporary files.
    cache_home: Option<PathBuf>,
    observed: HashMap<PathBuf, Observation>,
    /// Misses per file, so a model that keeps retrying a patch is told to stop.
    patch_failures: HashMap<PathBuf, u32>,
    /// The last search and how many times in a row it ran.
    search_repeat: (Option<String>, u32),
    limits: crate::terminal::OutputLimits,
}

struct Observation {
    hash: [u8; 32],
    ranges: Vec<(usize, usize)>,
    complete: bool,
}

impl Observation {
    fn new(hash: [u8; 32]) -> Self {
        Self {
            hash,
            ranges: Vec::new(),
            complete: false,
        }
    }

    fn add(&mut self, start: usize, end: usize, lines: usize) {
        if self.complete {
            return;
        }
        self.ranges.push((start, end));
        self.ranges.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (start, end) in self.ranges.drain(..) {
            if let Some(last) = merged.last_mut().filter(|last| last.1 >= start) {
                last.1 = last.1.max(end);
            } else {
                merged.push((start, end));
            }
        }
        self.complete = merged.as_slice() == [(0, lines)];
        self.ranges = merged;
    }
}

enum ReadStage {
    Done(Value),
    Extract {
        path: String,
        resolved: PathBuf,
        raw_bytes: Vec<u8>,
        offset: u64,
        limit: u64,
        tail: Option<u64>,
    },
    Utf8 {
        path: String,
        resolved: PathBuf,
        raw_bytes: Vec<u8>,
        offset: u64,
        limit: u64,
        tail: Option<u64>,
    },
}

impl<'a> FileWorkspace<'a> {
    pub(crate) fn new(root: &'a Path, profile: Option<&Path>) -> Self {
        let cache_home = profile.map(|path| path.canonical().unwrap_or_else(|_| path.to_owned()));
        let protected_profiles = collect_protected_profiles(cache_home.as_deref());
        Self {
            root,
            protected_profiles,
            cache_home,
            observed: HashMap::new(),
            patch_failures: HashMap::new(),
            search_repeat: (None, 0),
            limits: crate::terminal::OutputLimits::default(),
        }
    }

    /// How much of a read the model sees (`tool_output.*`, `file_read_max_chars`).
    pub(crate) fn with_limits(mut self, limits: crate::terminal::OutputLimits) -> Self {
        self.limits = limits;
        self
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn read(&mut self, arguments: &str) -> Value {
        match self.read_inner(arguments) {
            Ok(value) => value,
            Err(error) => json!({"error": error}),
        }
    }

    /// Async `read_file` entry point for live turns and gateway runs: offloads document extraction
    /// (PDF/DOCX/XLSX/PPTX/SQLite/ipynb) onto `spawn_blocking` with a timeout so the async
    /// executor stays responsive and turn/gateway cancellation interrupts extraction cleanly.
    pub(crate) async fn read_async(&mut self, arguments: &str) -> Value {
        match self.read_async_inner(arguments).await {
            Ok(value) => value,
            Err(error) => json!({"error": error}),
        }
    }

    fn read_inner(&mut self, arguments: &str) -> Result<Value, String> {
        match self.prepare_read(arguments)? {
            ReadStage::Done(val) => Ok(val),
            ReadStage::Extract {
                path,
                resolved,
                raw_bytes,
                offset,
                limit,
                tail,
            } => {
                let extracted =
                    crate::doc_extract::extract_document_bytes(&raw_bytes, &resolved, &path);
                self.finish_extracted_read(
                    &path, &resolved, raw_bytes, offset, limit, tail, extracted,
                )
            }
            ReadStage::Utf8 {
                path,
                resolved,
                raw_bytes,
                offset,
                limit,
                tail,
            } => self.finish_utf8_read(&path, &resolved, raw_bytes, offset, limit, tail),
        }
    }

    async fn read_async_inner(&mut self, arguments: &str) -> Result<Value, String> {
        match self.prepare_read(arguments)? {
            ReadStage::Done(val) => Ok(val),
            ReadStage::Extract {
                path,
                resolved,
                raw_bytes,
                offset,
                limit,
                tail,
            } => {
                let path_owned = path.clone();
                let resolved_owned = resolved.clone();
                let bytes_for_worker = raw_bytes.clone();
                let task = tokio::task::spawn_blocking(move || {
                    crate::doc_extract::extract_document_bytes(
                        &bytes_for_worker,
                        &resolved_owned,
                        &path_owned,
                    )
                });
                let extracted =
                    match tokio::time::timeout(crate::doc_extract::PDF_EXTRACT_TIMEOUT, task).await
                    {
                        Ok(Ok(res)) => res,
                        Ok(Err(err)) => Err(format!("document extraction worker failed: {err}")),
                        Err(_) => Err("document extraction timed out".to_owned()),
                    };
                self.finish_extracted_read(
                    &path, &resolved, raw_bytes, offset, limit, tail, extracted,
                )
            }
            ReadStage::Utf8 {
                path,
                resolved,
                raw_bytes,
                offset,
                limit,
                tail,
            } => self.finish_utf8_read(&path, &resolved, raw_bytes, offset, limit, tail),
        }
    }

    fn prepare_read(&mut self, arguments: &str) -> Result<ReadStage, String> {
        let args: Value = serde_json::from_str(arguments).map_err(|_| "Invalid tool arguments")?;
        let path = args["path"].as_str().ok_or("Missing path")?.to_owned();
        let offset = args
            .get("offset")
            .map_or(Some(1), Value::as_u64)
            .filter(|value| *value > 0)
            .ok_or("Invalid offset")?;
        let limit = args
            .get("limit")
            .map_or(Some(2000), Value::as_u64)
            .filter(|value| *value > 0)
            .ok_or("Invalid limit")?
            .min(self.limits.max_lines as u64);
        let tail = match args.get("tail") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .filter(|v| *v > 0)
                    .ok_or("Invalid tail")?
                    .min(self.limits.max_lines as u64),
            ),
        };
        let (root, resolved) = match self.resolve_read(&path) {
            Ok(found) => found,
            Err(error) if error.contains("No such file") => {
                // A path that does not exist: name similar files inside the workspace or scratch dir.
                if let Some((scratch_root, candidate)) = self.resolve_scratch_target(&path, false) {
                    self.check_scratch_path(&scratch_root, &candidate)?;
                    return Ok(ReadStage::Done(similar_files(&path, &candidate)));
                }
                let candidate = self
                    .root
                    .canonical()
                    .map_err(|e| e.to_string())?
                    .join(&path);
                self.check_path(
                    &self.root.canonical().map_err(|e| e.to_string())?,
                    &candidate,
                )?;
                return Ok(ReadStage::Done(similar_files(&path, &candidate)));
            }
            Err(error) => return Err(error),
        };
        if resolved.is_dir() {
            return Ok(ReadStage::Done(
                self.list_directory(&path, &root, &resolved)?,
            ));
        }
        let file = match open_read(&root, &resolved) {
            Ok(file) => file,
            Err(_) if !resolved.exists() && resolved.symlink_metadata().is_err() => {
                return Ok(ReadStage::Done(similar_files(&path, &resolved)));
            }
            Err(error) => return Err(error),
        };
        let extractable = crate::doc_extract::is_extractable_document(&resolved);
        let max_read = if extractable {
            crate::doc_extract::MAX_DOCUMENT_BYTES
        } else {
            READ_LIMIT
        };
        let metadata = file.metadata().map_err(|error| error.to_string())?;
        if !metadata.is_file() || metadata.len() > max_read {
            return Err(format!(
                "File must be a regular file no larger than {} MB",
                max_read / 1_000_000
            ));
        }
        let mut raw_bytes = Vec::new();
        file.take(max_read + 1)
            .read_to_end(&mut raw_bytes)
            .map_err(|error| error.to_string())?;
        if raw_bytes.len() as u64 > max_read {
            return Err(format!(
                "File must be a regular file no larger than {} MB",
                max_read / 1_000_000
            ));
        }
        if let Some(mime) = detect_image_mime(&raw_bytes) {
            let b64 = crate::providers::oauth::base64_encode(&raw_bytes);
            let data_url = format!("data:{mime};base64,{b64}");
            return Ok(ReadStage::Done(json!({
                "is_image": true,
                "is_binary": true,
                "mime_type": mime,
                "file_size": raw_bytes.len(),
                "path": path,
                "note": format!("Image loaded ({mime}, {} bytes) and attached for vision inspection.", raw_bytes.len()),
                "_hermes_multimodal_images": [{
                    "data_url": data_url,
                    "media_type": mime,
                    "label": format!("Image from read_file({path})")
                }]
            })));
        }
        if extractable {
            return Ok(ReadStage::Extract {
                path,
                resolved,
                raw_bytes,
                offset,
                limit,
                tail,
            });
        }
        Ok(ReadStage::Utf8 {
            path,
            resolved,
            raw_bytes,
            offset,
            limit,
            tail,
        })
    }

    fn list_directory(&self, path: &str, root: &Path, resolved: &Path) -> Result<Value, String> {
        let read_dir = std::fs::read_dir(resolved).map_err(|error| error.to_string())?;
        let mut entries = Vec::new();
        for item in read_dir {
            let Ok(entry) = item else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            let candidate = entry.path();
            let Ok(canonical) = candidate.canonical() else {
                continue;
            };
            let allowed = if self.is_scratch_root(root) {
                self.check_scratch_path(root, &canonical).is_ok()
            } else {
                self.check_path(root, &canonical).is_ok()
            };
            if !allowed {
                continue;
            }
            if canonical.is_dir() {
                entries.push(format!("{name}/"));
            } else {
                entries.push(name);
            }
        }
        entries.sort();
        let total_entries = entries.len();
        let truncated = total_entries > MAX_DIR_ENTRIES;
        if truncated {
            entries.truncate(MAX_DIR_ENTRIES);
        }
        let content = entries.join("\n");
        let mut obj = serde_json::Map::new();
        obj.insert("is_directory".into(), json!(true));
        obj.insert("path".into(), json!(path));
        obj.insert("entries".into(), json!(entries));
        obj.insert("total_entries".into(), json!(total_entries));
        obj.insert("truncated".into(), json!(truncated));
        obj.insert("content".into(), json!(content));
        if truncated {
            obj.insert(
                "hint".into(),
                json!(format!(
                    "Directory has {total_entries} entries; showing first {MAX_DIR_ENTRIES}. Use search_files for targeted filtering."
                )),
            );
        }
        Ok(Value::Object(obj))
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_extracted_read(
        &mut self,
        path: &str,
        resolved: &Path,
        raw_bytes: Vec<u8>,
        offset: u64,
        limit: u64,
        tail: Option<u64>,
        extracted: Result<String, String>,
    ) -> Result<Value, String> {
        match extracted {
            Ok(extracted) => {
                let observe = !crate::doc_extract::is_binary_document(resolved);
                self.paginate_text_result(
                    path,
                    resolved,
                    &extracted,
                    PageSlice {
                        size: raw_bytes.len(),
                        offset,
                        limit,
                        tail,
                        observe,
                        extracted_document: true,
                    },
                )
            }
            Err(err) if crate::doc_extract::is_binary_document(resolved) => {
                let ext = crate::doc_extract::lower_extension(resolved);
                Err(format!(
                    "Cannot read '{path}' ({ext}): document extraction failed — {err}. Use terminal utilities to inspect or convert the file."
                ))
            }
            Err(_) => self.finish_utf8_read(path, resolved, raw_bytes, offset, limit, tail),
        }
    }

    fn finish_utf8_read(
        &mut self,
        path: &str,
        resolved: &Path,
        raw_bytes: Vec<u8>,
        offset: u64,
        limit: u64,
        tail: Option<u64>,
    ) -> Result<Value, String> {
        if raw_bytes.starts_with(b"AC10") {
            return Err(format!(
                "'{path}' is an AutoCAD drawing. Read its texts, dimensions, tables and blocks in `execute_code` with `from hermes_tools import dwg_read`."
            ));
        }
        let data = String::from_utf8(raw_bytes)
            .map_err(|_| "File must be UTF-8 text no larger than 10 MB".to_owned())?;
        if data.contains('\0') {
            return Err("File must be UTF-8 text no larger than 10 MB".into());
        }
        self.paginate_text_result(
            path,
            resolved,
            &data,
            PageSlice {
                size: data.len(),
                offset,
                limit,
                tail,
                observe: true,
                extracted_document: false,
            },
        )
    }

    fn paginate_text_result(
        &mut self,
        path: &str,
        resolved: &Path,
        data: &str,
        page: PageSlice,
    ) -> Result<Value, String> {
        let PageSlice {
            size,
            offset,
            limit,
            tail,
            observe,
            extracted_document,
        } = page;
        if data.is_empty() && !extracted_document {
            return Ok(
                json!({"content": "", "total_lines": 0, "file_size": 0, "hint": "File is empty (0 bytes)."}),
            );
        }
        let mut raw_lines: Vec<&str> = data.split('\n').collect();
        if data.ends_with('\n') || data.is_empty() {
            raw_lines.pop();
        }
        let total = raw_lines.len();
        let (offset, limit, start, end, tail_active) = if let Some(tail_n) = tail {
            let take = usize::try_from(tail_n).unwrap_or(usize::MAX).min(total);
            let start = total.saturating_sub(take);
            let eff_offset = (start as u64).saturating_add(1);
            (eff_offset, tail_n, start, total, true)
        } else {
            let start = usize::try_from(offset - 1).unwrap_or(usize::MAX).min(total);
            let end = start.saturating_add(limit as usize).min(total);
            (offset, limit, start, end, false)
        };
        // A leading BOM belongs to the first line only, and is not shown when line 1 is displayed.
        if start == 0 {
            if let Some(first) = raw_lines.first_mut() {
                *first = first.strip_prefix('\u{feff}').unwrap_or(first);
            }
        }
        let lines = raw_lines;
        let end_line = offset.saturating_add(limit) - 1;
        if !tail_active && offset as usize > total && total > 0 {
            return Ok(
                json!({"content": "", "total_lines": total, "file_size": size, "hint": format!(
                "Note: offset {offset} is beyond the end of the file ({total} lines total). Retry with offset <= {total}.")}),
            );
        }
        let max_line = self.limits.max_line_length;
        let mut clipped_lines = false;
        let mut content = lines[start..end]
            .iter()
            .enumerate()
            .map(|(index, line)| {
                let line = if line.chars().count() > max_line {
                    clipped_lines = true;
                    format!(
                        "{}... [truncated]",
                        line.chars().take(max_line).collect::<String>()
                    )
                } else {
                    (*line).to_owned()
                };
                format!("{}|{}", start + index + 1, line)
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut truncated = if tail_active {
            start > 0
        } else {
            total as u64 > end_line
        };
        let mut hint = if tail_active && start > 0 {
            Some(format!(
                "Showing last {} of {total} lines (lines {offset}-{total}). Use offset=1 to read from the beginning.",
                end.saturating_sub(start)
            ))
        } else if !tail_active && total as u64 > end_line {
            Some(format!(
                "Use offset={} to continue reading (showing {offset}-{end_line} of {total} lines)",
                end_line + 1
            ))
        } else {
            None
        };
        let mut extra = serde_json::Map::new();
        // A read is capped at a character budget, trimmed to the last whole line.
        let max_chars = self.limits.file_read_max_chars;
        if content.chars().count() > max_chars {
            let mut kept: Vec<&str> = Vec::new();
            let mut running = 0;
            for line in content.split('\n') {
                let addition = line.chars().count() + usize::from(!kept.is_empty());
                if running + addition > max_chars {
                    break;
                }
                kept.push(line);
                running += addition;
            }
            let first_clamped = kept.is_empty();
            let trimmed = if first_clamped {
                content
                    .split('\n')
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(max_chars)
                    .collect::<String>()
            } else {
                kept.join("\n")
            };
            let lines_kept = if first_clamped { 1 } else { kept.len() };
            let next_offset = offset as usize + lines_kept;
            let mut text = format!(
                "Output truncated at the 100,000-char read budget after {lines_kept} line(s) (showing lines {offset}-{} of {total}). Use offset={next_offset} to continue.",
                next_offset - 1
            );
            if first_clamped {
                extra.insert("truncated_lines".into(), json!(true));
                text.push_str(" Note: the first line alone exceeded the budget and was clamped mid-line; its remainder is not retrievable via offset.");
            }
            content = trimmed;
            truncated = true;
            hint = Some(text);
            extra.insert("truncated_by".into(), json!("bytes"));
            extra.insert("next_offset".into(), json!(next_offset));
        } else if clipped_lines {
            extra.insert("truncated_lines".into(), json!(true));
        }
        // File content reaches the model with credentials masked by a sentinel it cannot write
        // back as a usable key; a file known to hold credentials gets every pass.
        let homes: Vec<&Path> = self
            .protected_profiles
            .iter()
            .map(PathBuf::as_path)
            .collect();
        let content = redact_file_read(&content, is_secret_file_arg(path, &homes));
        if observe && data.len() <= WRITE_LIMIT {
            let hash = fingerprint(data.as_bytes());
            let observation = self
                .observed
                .entry(resolved.to_path_buf())
                .or_insert_with(|| Observation::new(hash));
            if observation.hash != hash {
                *observation = Observation::new(hash);
            }
            // A page trimmed by the character budget only covers the lines kept.
            let seen_end = extra
                .get("next_offset")
                .and_then(Value::as_u64)
                .map_or(end, |next| (next as usize - 1).min(end));
            observation.add(start, seen_end, total);
        }
        let mut result = serde_json::Map::new();
        result.insert("content".into(), json!(content));
        result.insert("total_lines".into(), json!(total));
        result.insert("file_size".into(), json!(size));
        result.insert("truncated".into(), json!(truncated));
        if extracted_document {
            result.insert("extracted_document".into(), json!(true));
        }
        if let Some(hint) = hint {
            result.insert("hint".into(), json!(hint));
        }
        for (key, value) in extra {
            result.insert(key, value);
        }
        result.insert("is_binary".into(), json!(false));
        result.insert("is_image".into(), json!(false));
        result.insert("not_found".into(), json!(false));
        Ok(Value::Object(result))
    }

    pub(crate) fn resolve(&self, path: &str) -> Result<(PathBuf, PathBuf), String> {
        let root = self.root.canonical().map_err(|error| error.to_string())?;
        let requested = root.join(path);
        self.check_path(&root, &requested)?;
        let resolved = requested.canonical().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                // Windows words this differently; the read tool keys its "File not found" answer on it.
                "No such file or directory (os error 2)".to_owned()
            } else {
                error.to_string()
            }
        })?;
        self.check_path(&root, &resolved)?;
        Ok((root, resolved))
    }

    /// Resolve a path for `read_file`: workspace files plus read-only access to the selected
    /// profile's `cache/spillover` and `cache/documents` directories, and read-write access to
    /// `cache/scratch`.
    fn resolve_read(&self, path: &str) -> Result<(PathBuf, PathBuf), String> {
        if let Some(found) = self.resolve_cache_read(path) {
            return Ok(found);
        }
        if let Some((scratch_root, candidate)) = self.resolve_scratch_target(path, false) {
            self.check_scratch_path(&scratch_root, &candidate)?;
            let resolved = candidate.canonical().map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    "No such file or directory (os error 2)".to_owned()
                } else {
                    error.to_string()
                }
            })?;
            self.check_scratch_path(&scratch_root, &resolved)?;
            return Ok((scratch_root, resolved));
        }
        self.resolve(path)
    }

    fn resolve_cache_read(&self, path: &str) -> Option<(PathBuf, PathBuf)> {
        let requested = Path::new(path);
        if !requested.is_absolute() {
            return None;
        }
        if requested
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            return None;
        }
        let home = self.cache_home.as_ref()?;
        let cache = home.join("cache");
        let resolved = requested.canonical().ok()?;
        for subdir in ["spillover", "documents"] {
            let Ok(allowed) = cache.join(subdir).canonical() else {
                continue;
            };
            if let Ok(rel) = resolved.strip_prefix(&allowed) {
                if !rel.as_os_str().is_empty() && !rel.components().any(protected_component) {
                    return Some((allowed, resolved));
                }
            }
        }
        None
    }

    fn is_scratch_root(&self, root: &Path) -> bool {
        let Some(home) = self.cache_home.as_ref() else {
            return false;
        };
        let Ok(home_canon) = home.canonical() else {
            return false;
        };
        let expected = home_canon.join("cache").join("scratch");
        root.canonical().is_ok_and(|r| r == expected)
    }

    /// If `path` is an absolute path targeting the active profile's `cache/scratch` tree
    /// (without `..` traversal or symlink escapes), return `(canonical_scratch_root, target)`.
    fn resolve_scratch_target(&self, path: &str, create_root: bool) -> Option<(PathBuf, PathBuf)> {
        let requested = Path::new(path);
        if !requested.is_absolute() {
            return None;
        }
        if requested
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            return None;
        }
        let home = self.cache_home.as_ref()?;
        let home_canon = home.canonical().ok()?;
        let expected_scratch = home_canon.join("cache").join("scratch");

        // Canonicalize the deepest existing ancestor of `requested`, preserving any missing tail
        // components so writes into new subdirectories (e.g. `cache/scratch/sub/file.py`) work
        // while still detecting symlink escapes in existing parents.
        let mut prefix = requested.to_path_buf();
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        let base_canon = loop {
            match prefix.canonical() {
                Ok(canon) => break canon,
                Err(_) => {
                    let name = prefix.file_name()?.to_os_string();
                    tail.push(name);
                    if !prefix.pop() {
                        return None;
                    }
                }
            }
        };
        tail.reverse();
        let mut candidate = base_canon;
        for part in tail {
            candidate.push(part);
        }
        if candidate.strip_prefix(&expected_scratch).is_err() {
            return None;
        }
        if create_root && !expected_scratch.exists() {
            std::fs::create_dir_all(&expected_scratch).ok()?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(
                    &expected_scratch,
                    std::fs::Permissions::from_mode(0o700),
                );
            }
        }
        let scratch_canon = expected_scratch.canonical().ok()?;
        if scratch_canon != expected_scratch {
            return None;
        }
        Some((scratch_canon, candidate))
    }

    fn check_scratch_path(&self, scratch_root: &Path, path: &Path) -> Result<(), String> {
        let relative = path
            .strip_prefix(scratch_root)
            .map_err(|_| "Path is outside the working directory")?;
        if relative.components().any(protected_component)
            || has_protected_subpath(relative)
            || is_home_credential_file(path, home_directory().as_deref())
        {
            return Err(
                "Path belongs to a protected profile, credential store or repository metadata"
                    .into(),
            );
        }
        Ok(())
    }

    fn check_path(&self, root: &Path, path: &Path) -> Result<(), String> {
        let relative = path
            .strip_prefix(root)
            .map_err(|_| "Path is outside the working directory")?;
        if self
            .protected_profiles
            .iter()
            .any(|profile| path.starts_with(profile))
            || relative.components().any(protected_component)
            || has_protected_subpath(relative)
            || has_protected_subpath(path)
            || is_home_credential_file(path, home_directory().as_deref())
        {
            return Err(
                "Path belongs to a protected profile, credential store or repository metadata"
                    .into(),
            );
        }
        Ok(())
    }

    pub(crate) async fn edit<A, F>(
        &mut self,
        tool: &str,
        arguments: &str,
        timeout_secs: Option<u32>,
        policy: Option<&crate::approval_policy::ApprovalPolicy>,
        approve: &mut A,
    ) -> Value
    where
        A: FnMut(ApprovalRequest) -> F,
        F: Future<Output = ApprovalDecision>,
    {
        let Some(seconds) = timeout_secs else {
            return approval_error(ApprovalDecision::Unavailable);
        };
        let plan = if tool == PATCH {
            match self.prepare_patch(arguments) {
                Ok(Prepared::Plan(plan)) => *plan,
                Ok(Prepared::Done(answer)) => return answer,
                Err(error) => return json!({"error": error}),
            }
        } else {
            match self.prepare_write(arguments) {
                Ok(plan) => plan,
                Err(error) => return json!({"error": error}),
            }
        };
        let Some(target) = plan.target.path.to_str() else {
            return json!({"error": "The target path must be UTF-8 to display it for approval"});
        };
        let created = plan.target.directories_to_create();
        let request = ApprovalRequest {
            target: if created.is_empty() {
                target.to_owned()
            } else {
                format!("{target} (creates directories: {})", created.join(", "))
            },
            content: plan.content.clone(),
            action: if plan.before.is_some() {
                ApprovalAction::ReplaceFile
            } else {
                ApprovalAction::CreateFile
            },
            timeout_secs: seconds,
            argv: None,
        };
        let decision = request_approval(request, policy, approve).await;
        if !matches!(decision, ApprovalDecision::Approved) {
            return approval_error(decision);
        }
        match plan.target.commit(&plan.content, plan.before) {
            Ok(()) => {
                let mut observation = Observation::new(fingerprint(plan.content.as_bytes()));
                observation.complete = true;
                self.observed.insert(plan.target.path.clone(), observation);
                if let Some((notes, diff, lint)) = plan.patch {
                    let resolved = plan.target.path.display().to_string();
                    let mut result = serde_json::Map::new();
                    result.insert("success".into(), json!(true));
                    if !notes.is_empty() {
                        result.insert("note".into(), json!(notes.join("\n")));
                    }
                    result.insert("diff".into(), json!(diff));
                    result.insert("files_modified".into(), json!([resolved]));
                    result.insert("lint".into(), lint);
                    result.insert("resolved_path".into(), json!(resolved));
                    Value::Object(result)
                } else {
                    let resolved = plan.target.path.display().to_string();
                    let mut result = serde_json::Map::new();
                    result.insert("bytes_written".into(), json!(plan.content.len()));
                    result.insert("dirs_created".into(), json!(!created.is_empty()));
                    result.insert("verified".into(), json!(true));
                    if let Some(lint) = plan.lint {
                        result.insert("lint".into(), lint);
                    }
                    result.insert("resolved_path".into(), json!(resolved));
                    result.insert("files_modified".into(), json!([resolved]));
                    Value::Object(result)
                }
            }
            Err(error) => json!({"error": error}),
        }
    }

    fn prepare_write(&self, arguments: &str) -> Result<platform::WritePlan, String> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Arguments {
            path: String,
            content: String,
        }
        let args: Arguments = serde_json::from_str(arguments)
            .map_err(|_| "write_file expects a path and UTF-8 text content")?;
        if args.content.len() > WRITE_LIMIT || args.content.contains('\0') {
            return Err("write_file accepts text up to 1 MiB".into());
        }
        let target = self.write_target(&args.path)?;
        let previous = target.read_version()?;
        let before = previous.as_ref().map(|(stamp, _)| *stamp);
        let lint = crate::syntax_lint::lint_delta(
            &args.path,
            previous.as_ref().map(|(_, text)| text.as_str()),
            &args.content,
        );
        if let Some(stamp) = before {
            if !self
                .observed
                .get(&target.path)
                .is_some_and(|read| read.complete && read.hash == stamp.content)
            {
                return Err(
                    "Read the entire current file before replacing it with write_file".into(),
                );
            }
        }
        Ok(platform::WritePlan {
            lint: Some(lint),
            target,
            content: args.content,
            before,
            patch: None,
        })
    }

    fn write_target(&self, path: &str) -> Result<platform::Target, String> {
        let (root, target) =
            if let Some((scratch_root, scratch_target)) = self.resolve_scratch_target(path, true) {
                self.check_scratch_path(&scratch_root, &scratch_target)?;
                (scratch_root, scratch_target)
            } else {
                let root = self.root.canonical().map_err(|error| error.to_string())?;
                let target = root.join(path);
                self.check_path(&root, &target)?;
                (root, target)
            };
        if [
            "/etc",
            "/boot",
            "/usr/lib/systemd",
            "/dev",
            "/proc",
            "/sys",
            "/run",
            "/System",
            "/Library/LaunchDaemons",
        ]
        .iter()
        .any(|directory| target.starts_with(directory))
            || is_protected_windows_system_path(&target)
        {
            return Err("Refusing to write to a protected system path".into());
        }
        if crate::doc_extract::is_sqlite_sidecar(&target) {
            return Err(format!(
                "Refusing to write plain text to binary SQLite sidecar '{path}'. Use `execute_code` (built-in `sqlite3`) or the `sqlite3` CLI via `terminal`."
            ));
        }
        if target.exists() && crate::doc_extract::is_binary_document(&target) {
            return Err(format!(
                "Refusing to overwrite existing binary document '{path}' with plain text. Use `execute_code` (`from hermes_tools import xlsx_write, docx_write, docx_edit, pptx_write` or built-in `sqlite3`) or appropriate utilities via `terminal` to modify it."
            ));
        }
        platform::Target::open(&root, &target)
    }

    /// A patch: the plan for the write, or a finished answer (a miss, or an edit that is already
    /// in the file).
    fn prepare_patch(&mut self, arguments: &str) -> Result<Prepared, String> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Arguments {
            mode: Option<String>,
            path: String,
            old_string: Option<String>,
            new_string: Option<String>,
            #[serde(default)]
            replace_all: bool,
        }
        let args: Arguments = serde_json::from_str(arguments)
            .map_err(|_| "patch expects path, old_string, and new_string")?;
        if args.mode.as_deref().is_some_and(|mode| mode != "replace") {
            return Err(format!("Unknown mode: {}", args.mode.unwrap_or_default()));
        }
        let (Some(old), Some(new)) = (args.old_string.as_deref(), args.new_string.as_deref())
        else {
            return Err("old_string and new_string required".into());
        };
        if new.contains('\0') {
            return Err("patch requires UTF-8 replacement text".into());
        }
        let target = self.write_target(&args.path)?;
        let (before, raw) = target
            .read_version()?
            .ok_or("Failed to read file: the file to patch does not exist")?;
        // Match and diff on BOM-stripped text; the BOM is written back.
        let (had_bom, original) = match raw.strip_prefix('\u{feff}') {
            Some(rest) => (true, rest.to_owned()),
            None => (false, raw.clone()),
        };
        let mut notes: Vec<String> = Vec::new();
        let found =
            crate::fuzzy::find_and_replace(&original, old, new, args.replace_all, &mut notes);
        if found.error.is_some() || found.count == 0 {
            return Ok(Prepared::Done(self.patch_miss(PatchMissArgs {
                path: &target.path,
                shown: &args.path,
                content: &original,
                old,
                new,
                count: found.count,
                error: found.error,
            })));
        }
        // Models send bare-LF strings; keep the file's line endings.
        let mut content = found.content;
        let head: String = original.chars().take(4096).collect();
        let ending = if head.contains("\r\n") {
            Some("\r\n")
        } else if head.contains('\n') {
            Some("\n")
        } else {
            None
        };
        if let Some(ending) = ending {
            let lf = content.replace("\r\n", "\n").replace('\r', "\n");
            content = if ending == "\r\n" {
                lf.replace('\n', "\r\n")
            } else {
                lf
            };
        }
        if let Some(note) = crate::fuzzy::boundary_note(found.strategy) {
            notes.push(note);
        }
        let written = if had_bom {
            format!("\u{feff}{content}")
        } else {
            content.clone()
        };
        if written.len() > WRITE_LIMIT {
            return Err("The patched file would exceed 1 MiB".into());
        }
        let lint = crate::syntax_lint::lint_delta(&args.path, Some(&original), &content);
        let path_text = target.path.display().to_string();
        let diff = crate::difflib::unified_diff(
            &original,
            &content,
            &format!("a/{path_text}"),
            &format!("b/{path_text}"),
        );
        self.patch_failures.remove(&target.path);
        Ok(Prepared::Plan(Box::new(platform::WritePlan {
            lint: None,
            target,
            content: written,
            before: Some(before),
            patch: Some((notes, diff, lint)),
        })))
    }

    /// The answer for a patch that matched nothing: an already-applied edit is a no-op success;
    /// otherwise the error carries a "Did you mean" snippet and, after repeated misses, a hint.
    fn patch_miss(&mut self, args: PatchMissArgs<'_>) -> Value {
        let PatchMissArgs {
            path,
            shown,
            content,
            old,
            new,
            count,
            error,
        } = args;
        if crate::fuzzy::is_already_applied(content, old, new) {
            return json!({"success": true, "no_change": true, "note": format!(
                "File already contains the target text — the edit appears to be already applied to {}. No write performed; do not re-send this patch.",
                path.display())});
        }
        let mut message = error.unwrap_or_else(|| {
            format!("Could not find match for old_string in {}", path.display())
        });
        message.push_str(&crate::fuzzy::no_match_hint(&message, count, old, content));
        let mut result = json!({"success": false, "error": message});
        if message.contains("Could not find") {
            let failures = self.patch_failures.entry(path.to_owned()).or_insert(0);
            *failures += 1;
            if *failures >= 3 {
                result["_hint"] = json!(format!(
                    "This is failure #{failures} patching {shown:?}. Stop retrying with variations of the same old_string. Either: (1) re-read the file fresh to verify current content, (2) use a longer / more unique old_string with surrounding context lines, or (3) re-read the file in full, then use write_file to replace it if the targeted region is hard to anchor."
                ));
            } else if !message.contains("Did you mean one of these sections?") {
                result["_hint"] = json!("old_string not found. Use read_file to verify the current content, or search_files to locate the text.");
            }
        }
        result
    }
}

/// Parameters for paginating a text/document read result.
struct PageSlice {
    size: usize,
    offset: u64,
    limit: u64,
    tail: Option<u64>,
    observe: bool,
    extracted_document: bool,
}

/// Parameters describing a failed patch match.
struct PatchMissArgs<'a> {
    path: &'a Path,
    shown: &'a str,
    content: &'a str,
    old: &'a str,
    new: &'a str,
    count: usize,
    error: Option<String>,
}

/// What preparing a patch produced.
enum Prepared {
    Plan(Box<platform::WritePlan>),
    Done(Value),
}

/// "File not found" with up to five similar names from the same directory, best first.
fn similar_files(path: &str, resolved: &Path) -> Value {
    let name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_lowercase();
    let stem = |text: &str| {
        Path::new(text)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_lowercase()
    };
    let extension = |text: &str| {
        Path::new(text)
            .extension()
            .and_then(|s| s.to_str())
            .map(|e| format!(".{}", e.to_lowercase()))
            .unwrap_or_default()
    };
    let (basename, ext) = (stem(&name), extension(&name));
    let directory = Path::new(path)
        .parent()
        .map(Path::to_owned)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("."));
    let mut listing: Vec<String> = resolved
        .parent()
        .and_then(|dir| std::fs::read_dir(dir).ok())
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    listing.sort();
    listing.truncate(50);
    let mut scored: Vec<(u32, String)> = Vec::new();
    for entry in listing.iter().filter(|e| !e.is_empty()) {
        let lower = entry.to_lowercase();
        let mut score = if lower == name {
            100
        } else if stem(entry) == basename {
            90
        } else if lower.starts_with(&name) || name.starts_with(&lower) {
            70
        } else if lower.contains(&name) {
            60
        } else if name.contains(&lower) && lower.chars().count() > 2 {
            40
        } else if !ext.is_empty() && extension(entry) == ext {
            let common = name
                .chars()
                .collect::<std::collections::HashSet<_>>()
                .intersection(&lower.chars().collect())
                .count();
            if common as f64 >= name.chars().count().max(lower.chars().count()) as f64 * 0.4 {
                30
            } else {
                0
            }
        } else {
            0
        };
        if score == 0 && crate::difflib::ratio(&name, &lower) >= 0.8 {
            score = 50;
        }
        if score > 0 {
            scored.push((score, directory.join(entry).display().to_string()));
        }
    }
    scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    let similar: Vec<String> = scored.into_iter().take(5).map(|(_, p)| p).collect();
    let mut result = json!({"error": format!("File not found: {path}"), "not_found": true});
    if !similar.is_empty() {
        result["similar_files"] = json!(similar);
    }
    result
}

fn open_read(root: &Path, path: &Path) -> Result<std::fs::File, String> {
    platform::Target::open(root, path)?.read_file()
}

fn is_protected_windows_system_path(target: &Path) -> bool {
    #[cfg(windows)]
    {
        let raw = target.to_string_lossy().to_ascii_lowercase();
        let trimmed = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
        let normalized = trimmed.replace('/', r"\");
        let after_drive = normalized
            .as_bytes()
            .get(1)
            .filter(|&&b| b == b':')
            .map(|_| &normalized[2..])
            .unwrap_or(&normalized);
        [
            r"\windows",
            r"\program files",
            r"\program files (x86)",
            r"\programdata",
        ]
        .iter()
        .any(|prefix| {
            after_drive == *prefix
                || after_drive
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('\\'))
        })
    }
    #[cfg(not(windows))]
    {
        let _ = target;
        false
    }
}

fn collect_protected_profiles(active: Option<&Path>) -> Vec<PathBuf> {
    let mut protected_profiles = Vec::new();
    let mut push_profile = |path: PathBuf| {
        let store = match path.parent() {
            Some(parent) if parent.ends_with("profiles") => {
                parent.parent().unwrap_or(&path).to_owned()
            }
            _ => path,
        };
        if let Ok(canon) = store.canonical() {
            if !protected_profiles.contains(&canon) {
                protected_profiles.push(canon);
            }
        }
        if !protected_profiles.contains(&store) {
            protected_profiles.push(store);
        }
    };
    if let Some(active) = active {
        push_profile(active.to_owned());
    }
    // Protect sibling Hermes/HSR profile homes even when the workspace is `$HOME`.
    for var in ["HERMES_HOME", "HSR_HOME"] {
        if let Some(val) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            push_profile(PathBuf::from(val));
        }
    }
    if let Some(home) = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
    {
        let home = PathBuf::from(home);
        push_profile(home.join(".hermes"));
        push_profile(home.join(".hsr"));
    }
    protected_profiles
}

/// Shared workspace path guard used by both `file_tools` and Office (`xlsx`/`docx`/`pptx`) tools:
/// rejects paths outside `root`, the active profile store (even outside default locations),
/// sibling profile stores (`~/.hsr`, `~/.hermes`, `HERMES_HOME`, `HSR_HOME`), sensitive metadata
/// components (`.git`, `.ssh`, `.aws`, `.env`, `vault`, etc.), and protected OS system paths.
pub(crate) fn check_protected_workspace_path(
    root: &Path,
    path: &Path,
    profile: Option<&Path>,
) -> Result<(), String> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| "Path is outside the working directory")?;
    let active = profile.map(|p| p.canonical().unwrap_or_else(|_| p.to_owned()));
    let protected_profiles = collect_protected_profiles(active.as_deref());
    if protected_profiles
        .iter()
        .any(|profile| path.starts_with(profile))
        || relative.components().any(protected_component)
        || has_protected_subpath(relative)
        || has_protected_subpath(path)
    {
        return Err(
            "Path belongs to a protected profile, credential store or repository metadata".into(),
        );
    }
    if [
        "/etc",
        "/boot",
        "/usr/lib/systemd",
        "/dev",
        "/proc",
        "/sys",
        "/run",
        "/System",
        "/Library/LaunchDaemons",
    ]
    .iter()
    .any(|directory| path.starts_with(directory))
        || is_protected_windows_system_path(path)
    {
        return Err("Refusing to access a protected system path".into());
    }
    Ok(())
}

/// Read-path guard for embedded Python (`sandbox_open`, `sqlite_open`): blocks reading active or
/// sibling Hermes/HSR profile stores (except read-only `<profile>/skills/` and the active profile's
/// cached documents), `.env`/credential
/// files, `.ssh`/`.aws` stores, and shell rc files even via symlinks.
#[cfg_attr(not(any(windows, feature = "embedded-python")), allow(dead_code))]
pub(crate) fn check_protected_read_path(
    target: &Path,
    profile: Option<&Path>,
) -> Result<(), String> {
    let canon = target.canonical().unwrap_or_else(|_| target.to_path_buf());
    let active = profile.map(|p| p.canonical().unwrap_or_else(|_| p.to_owned()));
    let protected_profiles = collect_protected_profiles(active.as_deref());
    let in_profile_skills = protected_profiles
        .iter()
        .any(|prof| canon.starts_with(prof.join("skills")));
    // Documents and long tool results the active profile keeps for its own tools (`read_file`).
    let in_profile_cache = active.as_ref().is_some_and(|prof| {
        ["documents", "spillover"]
            .iter()
            .any(|dir| canon.starts_with(prof.join("cache").join(dir)))
    });

    if !in_profile_skills && !in_profile_cache {
        if protected_profiles
            .iter()
            .any(|prof| canon.starts_with(prof))
        {
            return Err("Refusing to read protected profile or credential store".into());
        }
        if canon.components().any(protected_component)
            || target.components().any(protected_component)
            || canon.components().any(protected_sandbox_credential_file)
            || target.components().any(protected_sandbox_credential_file)
            || has_protected_subpath(&canon)
            || has_protected_subpath(target)
        {
            return Err("Refusing to read protected secret or credential path".into());
        }
    } else if canon
        .file_name()
        .is_some_and(|n| protected_component(Component::Normal(n)))
        || target
            .file_name()
            .is_some_and(|n| protected_component(Component::Normal(n)))
    {
        return Err("Refusing to read protected secret file".into());
    }

    let profile_refs: Vec<&Path> = protected_profiles.iter().map(PathBuf::as_path).collect();
    let canon_str = canon.display().to_string();
    let normalized_str = normalize_ntfs_path_for_secret_check(&canon);
    if crate::redact::is_secret_file_arg(&canon_str, &profile_refs)
        || crate::redact::is_secret_file_arg(&normalized_str, &profile_refs)
    {
        return Err("Refusing to read secret or credential file".into());
    }
    Ok(())
}

fn home_directory() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())?;
    let home = PathBuf::from(home);
    Some(home.canonicalize().unwrap_or(home))
}

/// The reference's `HOME_CREDENTIAL_FILES`: single-file credential stores, which are the person's
/// own only in the home directory. A project's `.npmrc` or `.netrc` stays an ordinary file.
fn is_home_credential_file(path: &Path, home: Option<&Path>) -> bool {
    path.parent().is_some_and(|parent| home == Some(parent))
        && path
            .components()
            .next_back()
            .is_some_and(protected_sandbox_credential_file)
}

/// Reject moving or removing a directory that holds a Hermes/HSR profile store, and moving one when
/// that would strip a secret in it of its protection. `.env`, `.git` or `.kube` are recognized by
/// their own name and stay protected wherever their parent goes, so a project with a `.git` can be
/// renamed; `.config/gh` is recognized by its parent too, so `.config` cannot (C4, C5, H6).
#[cfg_attr(not(any(windows, feature = "embedded-python")), allow(dead_code))]
pub(crate) fn check_not_ancestor_of_protected_profile(
    target: &Path,
    destination: Option<&Path>,
    profile: Option<&Path>,
) -> Result<(), String> {
    let canon = target.canonical().unwrap_or_else(|_| target.to_path_buf());
    let active = profile.map(|p| p.canonical().unwrap_or_else(|_| p.to_owned()));
    let protected_profiles = collect_protected_profiles(active.as_deref());
    if protected_profiles
        .iter()
        .any(|prof| prof.starts_with(&canon))
    {
        return Err("Refusing to move or remove a directory containing a protected profile".into());
    }
    let Some(destination) = destination else {
        return Ok(());
    };
    match std::fs::symlink_metadata(&canon) {
        Ok(meta) if meta.is_dir() => check_move_keeps_protection(&canon, destination),
        _ => Ok(()),
    }
}

#[cfg_attr(not(any(windows, feature = "embedded-python")), allow(dead_code))]
fn is_protected_entry(path: &Path) -> bool {
    path.components().any(protected_component)
        || path.components().any(protected_sandbox_credential_file)
        || has_protected_subpath(path)
        || crate::redact::is_secret_file_arg(&path.display().to_string(), &[])
        || crate::redact::is_secret_file_arg(&normalize_ntfs_path_for_secret_check(path), &[])
}

#[cfg_attr(not(any(windows, feature = "embedded-python")), allow(dead_code))]
fn check_move_keeps_protection(source: &Path, destination: &Path) -> Result<(), String> {
    // The longest name that identifies a secret has three parts (`.local/share/keyrings`). Deeper
    // entries are identified without the directory being moved, so they need no look.
    const MAX_DEPTH: usize = 3;
    const MAX_WALK_ENTRIES: usize = 50_000;
    let mut stack = vec![(source.to_path_buf(), destination.to_path_buf(), 1usize)];
    let mut visited = 0usize;
    while let Some((from, to, depth)) = stack.pop() {
        // Fail closed if a subdirectory is unreadable (`os.chmod(dir, 0)` before `os.rename`).
        let entries = std::fs::read_dir(&from).map_err(|_| {
            "Refusing to move a directory with unreadable subdirectories".to_owned()
        })?;
        for entry in entries {
            let entry = entry
                .map_err(|_| "Refusing to move a directory with unreadable entries".to_owned())?;
            visited += 1;
            if visited > MAX_WALK_ENTRIES {
                return Err(
                    "Refusing to move a directory too large to verify for protected secrets".into(),
                );
            }
            let old = entry.path();
            let new = to.join(entry.file_name());
            if is_protected_entry(&old) && !is_protected_entry(&new) {
                return Err(
                    "Refusing to move a directory containing protected secret or credential files"
                        .into(),
                );
            }
            let kind = entry
                .file_type()
                .map_err(|_| "Refusing to move a directory with unreadable entries".to_owned())?;
            if kind.is_dir() && depth < MAX_DEPTH {
                stack.push((old, new, depth + 1));
            }
        }
    }
    Ok(())
}

fn strip_ntfs_component_suffix(raw: &str) -> &str {
    // Strip NTFS Alternate Data Streams (e.g. `.env::$DATA`, `auth.json:stream`) and trailing
    // spaces/dots that Windows silently trims when resolving paths.
    let without_ads = raw.split(':').next().unwrap_or(raw);
    without_ads.trim_end_matches([' ', '.'])
}

#[cfg_attr(not(any(windows, feature = "embedded-python")), allow(dead_code))]
fn normalize_ntfs_path_for_secret_check(path: &Path) -> String {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let raw = seg.to_string_lossy();
                let cleaned = strip_ntfs_component_suffix(&raw);
                out.push(if cleaned.is_empty() {
                    raw.as_ref()
                } else {
                    cleaned
                });
            }
            other => out.push(other.as_os_str()),
        }
    }
    out.display().to_string()
}

fn has_protected_subpath(path: &Path) -> bool {
    let segs: Vec<String> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(os) => {
                let raw = os.to_string_lossy().to_ascii_lowercase();
                Some(strip_ntfs_component_suffix(&raw).to_owned())
            }
            _ => None,
        })
        .collect();
    for win in segs.windows(2) {
        let a = win[0].as_str();
        let b = win[1].as_str();
        if (a == ".config"
            && matches!(
                b,
                "gh" | "gcloud"
                    | "helm"
                    | "doctl"
                    | "hub"
                    | "pip"
                    | "sops"
                    | "rclone"
                    | "aws"
                    | "docker"
                    | "kube"
            ))
            || (a == ".docker" && (matches!(b, "config.json" | "contexts") || b.ends_with(".pem")))
            || (a == ".claude" && b == ".credentials.json")
            || (a == ".codex" && b == "auth.json")
            || (a == ".m2" && b == "settings.xml")
            || (a == ".cargo" && matches!(b, "credentials" | "credentials.toml"))
            || (a == ".gem" && b == "credentials")
        {
            return true;
        }
    }
    for win in segs.windows(3) {
        // Linux keyrings + Windows Roaming credential stores (C5).
        if (win[0] == ".local" && win[1] == "share" && win[2] == "keyrings")
            || (win[0] == "appdata"
                && win[1] == "roaming"
                && matches!(win[2].as_str(), "gcloud" | "github cli" | "gnupg"))
        {
            return true;
        }
    }
    false
}

/// Credential files blocked for direct reads/renames inside the embedded Python sandbox (C5, H2,
/// H3), kept separate from `protected_component` so normal `read_file` redaction tests on project
/// `.netrc`/`.npmrc` continue to work without breaking project workflows.
fn protected_sandbox_credential_file(component: Component<'_>) -> bool {
    let raw = component.as_os_str().to_string_lossy().to_ascii_lowercase();
    let name = strip_ntfs_component_suffix(&raw);
    matches!(
        name,
        ".git-credentials"
            | ".netrc"
            | "_netrc"
            | ".pgpass"
            | ".my.cnf"
            | ".npmrc"
            | ".pypirc"
            | ".yarnrc"
            | ".yarnrc.yml"
    )
}

fn protected_component(component: Component<'_>) -> bool {
    let raw = component.as_os_str().to_string_lossy().to_ascii_lowercase();
    let name = strip_ntfs_component_suffix(&raw);
    (name != ".env.example" && (name == ".env" || name.starts_with(".env.")))
        || matches!(
            name,
            ".envrc"
                | ".git"
                | ".ssh"
                | ".aws"
                | ".kube"
                | ".gnupg"
                | ".azure"
                | ".boto"
                | ".gcloud"
                | ".password-store"
                | ".pki"
                | ".vault-token"
                | ".terraform.d"
                | ".s3cfg"
                | ".bash_history"
                | ".zsh_history"
                | ".hermes"
                | ".hsr"
                | "vault"
                | "mcp-tokens"
                | "browser-profile"
        )
}

pub(crate) fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn fingerprint(bytes: &[u8]) -> [u8; 32] {
    digest(&SHA256, bytes)
        .as_ref()
        .try_into()
        .expect("SHA-256 length")
}

pub(crate) fn approval_error(decision: ApprovalDecision) -> Value {
    let (status, error) = match decision {
        ApprovalDecision::Denied => ("approval_denied", "The user declined this action."),
        ApprovalDecision::TimedOut => ("approval_timeout", "Approval timed out."),
        ApprovalDecision::Unavailable
        | ApprovalDecision::Approved
        | ApprovalDecision::Answered(_) => (
            "approval_unavailable",
            "This action requires an interactive terminal and explicit approval.",
        ),
    };
    json!({"status": status, "error": error})
}

pub(crate) async fn request_approval<A, F>(
    request: ApprovalRequest,
    policy: Option<&crate::approval_policy::ApprovalPolicy>,
    approve: &mut A,
) -> ApprovalDecision
where
    A: FnMut(ApprovalRequest) -> F + ?Sized,
    F: Future<Output = ApprovalDecision>,
{
    // What the rules already decide costs the person nothing, so it is settled before the clock
    // for their answer starts (the first check of a command can take a moment).
    let effective = match policy {
        Some(policy) => Some(policy),
        None => crate::approval_policy::installed(),
    };
    if let Some(policy) = effective {
        match policy.decide(&request) {
            crate::approval_policy::Verdict::Allow => return ApprovalDecision::Approved,
            crate::approval_policy::Verdict::Deny => return ApprovalDecision::Denied,
            crate::approval_policy::Verdict::Ask => {}
        }
    }
    tokio::time::timeout(
        Duration::from_secs(u64::from(request.timeout_secs)),
        approve(request),
    )
    .await
    .unwrap_or(ApprovalDecision::TimedOut)
}

pub(crate) fn write_schema() -> Value {
    json!({"type": "function", "function":
        serde_json::from_str::<Value>(include_str!("schemas/write_file.json")).unwrap_or_default()})
}

pub(crate) fn patch_schema() -> Value {
    json!({"type": "function", "function":
        serde_json::from_str::<Value>(include_str!("schemas/patch.json")).unwrap_or_default()})
}

#[cfg(test)]
mod tests {
    use super::Observation;

    #[test]
    fn paginated_reads_cover_a_file_only_without_gaps() {
        let mut observation = Observation::new([0; 32]);
        observation.add(2, 4, 4);
        observation.add(0, 1, 4);
        assert!(!observation.complete);
        observation.add(1, 2, 4);
        assert!(observation.complete);
    }

    #[tokio::test]
    async fn patch_matches_loosely_and_reports_a_diff() {
        use super::{ApprovalDecision, ApprovalRequest, FileWorkspace, PATCH};
        use serde_json::json;

        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("a.json");
        std::fs::write(&file, "{\n  \"a\": 1,\n  \"b\": 2\n}\n").unwrap();
        let mut workspace = FileWorkspace::new(directory.path(), None);
        let mut approve = |_: ApprovalRequest| async { ApprovalDecision::Approved };
        let patch = |arguments: serde_json::Value| {
            let arguments = arguments.to_string();
            (arguments, ())
        };
        // Indentation differs from the file: the fuzzy chain still lands the edit.
        let (arguments, ()) =
            patch(json!({"path": "a.json", "old_string": "\"a\": 1,", "new_string": "\"a\": 10,"}));
        let result = workspace
            .edit(PATCH, &arguments, Some(5), None, &mut approve)
            .await;
        assert_eq!(result["success"], true, "{result}");
        assert!(result["diff"]
            .as_str()
            .unwrap()
            .contains("-  \"a\": 1,\n+  \"a\": 10,"));
        assert_eq!(result["lint"]["status"], "ok");
        // An edit that breaks the syntax is flagged, not refused.
        let (arguments, ()) =
            patch(json!({"path": "a.json", "old_string": "\"b\": 2", "new_string": "\"b\": ,"}));
        let broken = workspace
            .edit(PATCH, &arguments, Some(5), None, &mut approve)
            .await;
        assert_eq!(broken["lint"]["status"], "error");
        // A re-sent edit is a no-op, and a miss gets the reference's hint.
        std::fs::write(directory.path().join("b.txt"), "alpha beta gamma delta\n").unwrap();
        let (arguments, ()) = patch(
            json!({"path": "b.txt", "old_string": "completely different words", "new_string": "beta gamma"}),
        );
        let again = workspace
            .edit(PATCH, &arguments, Some(5), None, &mut approve)
            .await;
        assert_eq!(again["no_change"], true, "{again}");
        let (arguments, ()) =
            patch(json!({"path": "a.json", "old_string": "zzz not here", "new_string": "q"}));
        let miss = workspace
            .edit(PATCH, &arguments, Some(5), None, &mut approve)
            .await;
        assert!(miss["error"]
            .as_str()
            .unwrap()
            .starts_with("Could not find a match"));
        assert!(miss["_hint"]
            .as_str()
            .unwrap()
            .starts_with("old_string not found"));
    }

    #[test]
    fn search_follows_the_reference_layout_and_ignore_files() {
        use super::FileWorkspace;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("src/sub")).unwrap();
        std::fs::write(root.join(".gitignore"), "*.log\nbuild/\n").unwrap();
        std::fs::write(root.join("ignored.log"), "alpha log\n").unwrap();
        std::fs::create_dir_all(root.join("build")).unwrap();
        std::fs::write(root.join("build/out.txt"), "alpha build\n").unwrap();
        std::fs::write(root.join("src/a.txt"), "alpha 1\nbeta\nalpha 2\n").unwrap();
        std::fs::write(root.join("src/sub/b.txt"), "alpha 3\nalpha 4\nalpha 5\n").unwrap();
        let mut workspace = FileWorkspace::new(root, None);
        let few = workspace.search(r#"{"pattern": "alpha 1"}"#);
        assert_eq!(few["matches"][0]["path"], "src/a.txt");
        assert!(few.get("truncated").is_none());
        // Five matches or more are grouped by path; ignored files and directories are skipped.
        let many = workspace.search(r#"{"pattern": "alpha"}"#);
        assert_eq!(many["total_count"], 5);
        let text = many["matches_text"].as_str().unwrap();
        assert!(
            text.starts_with("src/a.txt\n  1: alpha 1\n  3: alpha 2\nsrc/sub/b.txt\n  1: alpha 3"),
            "{text}"
        );
        assert!(!text.contains("log") && !text.contains("build"));
        // A page that stops short says how to continue; the same search again warns, then stops.
        let page = workspace.search(r#"{"pattern": "alpha", "limit": 2}"#);
        assert_eq!(page["truncated"], true);
        assert!(page["_hint"].as_str().unwrap().contains("offset=2"));
        let _ = workspace.search(r#"{"pattern": "alpha", "limit": 2}"#);
        let third = workspace.search(r#"{"pattern": "alpha", "limit": 2}"#);
        assert!(third["_warning"].as_str().unwrap().contains("3 times"));
        let fourth = workspace.search(r#"{"pattern": "alpha", "limit": 2}"#);
        assert_eq!(fourth["guardrail_refusal"], true);
    }

    #[tokio::test]
    async fn write_file_creates_directories_and_accepts_large_text() {
        use super::{ApprovalDecision, ApprovalRequest, FileWorkspace, WRITE_FILE};
        use serde_json::json;

        let directory = tempfile::tempdir().unwrap();
        let mut workspace = FileWorkspace::new(directory.path(), None);
        let shown = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = std::sync::Arc::clone(&shown);
        let mut approve = move |request: ApprovalRequest| {
            recorder.lock().unwrap().push(request.target.clone());
            async { ApprovalDecision::Approved }
        };
        let big = "x".repeat(300_000);
        let arguments = json!({"path": "new/deep/file.json", "content": "{\"a\": 1}"}).to_string();
        let result = workspace
            .edit(WRITE_FILE, &arguments, Some(5), None, &mut approve)
            .await;
        assert_eq!(result["dirs_created"], true, "{result}");
        assert_eq!(result["verified"], true);
        assert_eq!(result["lint"]["status"], "ok");
        assert_eq!(
            std::fs::read_to_string(directory.path().join("new/deep/file.json")).unwrap(),
            "{\"a\": 1}"
        );
        let arguments = json!({"path": "new/big.txt", "content": big}).to_string();
        let result = workspace
            .edit(WRITE_FILE, &arguments, Some(5), None, &mut approve)
            .await;
        assert_eq!(result["bytes_written"], 300_000, "{result}");
        assert_eq!(result["dirs_created"], false);
        let seen = shown.lock().unwrap().clone();
        assert!(
            // The directory list is joined with the platform separator, as the reference does.
            seen[0].contains(&format!(
                "creates directories: new, new{}deep",
                std::path::MAIN_SEPARATOR
            )),
            "{seen:?}"
        );
        // Broken JSON is flagged by the syntax check, not refused.
        let mut approve = |_: ApprovalRequest| async { ApprovalDecision::Approved };
        let arguments = json!({"path": "bad.json", "content": "{oops"}).to_string();
        let result = workspace
            .edit(WRITE_FILE, &arguments, Some(5), None, &mut approve)
            .await;
        assert_eq!(result["lint"]["status"], "error");
        // The workspace stays the limit: a path that climbs out is still refused.
        let arguments = json!({"path": "../escape.txt", "content": "x"}).to_string();
        let result = workspace
            .edit(WRITE_FILE, &arguments, Some(5), None, &mut approve)
            .await;
        assert!(result["error"].is_string(), "{result}");
        assert!(!directory
            .path()
            .parent()
            .unwrap()
            .join("escape.txt")
            .exists());
    }
}

#[cfg(test)]
mod limit_tests {
    use super::*;
    use crate::terminal::OutputLimits;

    #[test]
    fn read_file_follows_the_configured_output_limits() {
        let directory = tempfile::tempdir().unwrap();
        let body: String = (1..=10)
            .map(|n| format!("{}\n", "x".repeat(n * 10)))
            .collect();
        std::fs::write(directory.path().join("f.txt"), body).unwrap();
        let limits = OutputLimits {
            max_lines: 4,
            max_line_length: 25,
            file_read_max_chars: 100_000,
            ..OutputLimits::default()
        };
        let mut workspace = FileWorkspace::new(directory.path(), None).with_limits(limits);
        let page = workspace.read(r#"{"path": "f.txt", "limit": 50}"#);
        let content = page["content"].as_str().unwrap();
        assert_eq!(content.lines().count(), 4, "{page}");
        assert!(content.contains("... [truncated]"), "{content}");
        assert_eq!(page["truncated"], true);

        let tiny = OutputLimits {
            file_read_max_chars: 40,
            ..OutputLimits::default()
        };
        let mut workspace = FileWorkspace::new(directory.path(), None).with_limits(tiny);
        let page = workspace.read(r#"{"path": "f.txt"}"#);
        assert!(
            page["content"].as_str().unwrap().chars().count() <= 40,
            "{page}"
        );
        assert!(page.get("next_offset").is_some(), "{page}");
    }

    #[tokio::test]
    async fn read_file_reads_spillover_and_document_caches_only_read_only() {
        let workspace_dir = tempfile::tempdir().unwrap();
        let profile = tempfile::tempdir().unwrap();
        let spill_dir = profile.path().join("cache").join("spillover");
        let doc_dir = profile.path().join("cache").join("documents");
        let img_dir = profile.path().join("cache").join("images");
        std::fs::create_dir_all(&spill_dir).unwrap();
        std::fs::create_dir_all(&doc_dir).unwrap();
        std::fs::create_dir_all(&img_dir).unwrap();

        let spill_file = spill_dir.join("call_1.txt");
        let doc_file = doc_dir.join("doc_abc_report.txt");
        let env_file = profile.path().join(".env");
        let img_file = img_dir.join("img_1.png");
        std::fs::write(&spill_file, "alpha\nbeta\ngamma\n").unwrap();
        std::fs::write(&doc_file, "doc body\n").unwrap();
        std::fs::write(&env_file, "SECRET=do-not-read\n").unwrap();
        std::fs::write(&img_file, "not text").unwrap();

        let mut workspace = FileWorkspace::new(workspace_dir.path(), Some(profile.path()));

        // Allowed: read_file on spillover with offset/limit and on documents.
        let read_spill = workspace.read(
            &json!({"path": spill_file.display().to_string(), "offset": 2, "limit": 1}).to_string(),
        );
        assert_eq!(read_spill["total_lines"], 3, "{read_spill}");
        assert!(read_spill["content"].as_str().unwrap().contains("2|beta"));

        let read_doc = workspace.read(&json!({"path": doc_file.display().to_string()}).to_string());
        assert!(
            read_doc["content"].as_str().unwrap().contains("doc body"),
            "{read_doc}"
        );

        // Denied: profile .env, traversal out of spillover, images dir, and any write_file.
        let read_env = workspace.read(&json!({"path": env_file.display().to_string()}).to_string());
        assert!(read_env["error"].is_string(), "expected error: {read_env}");

        let traversal = spill_dir.join("..").join("..").join(".env");
        let read_trav =
            workspace.read(&json!({"path": traversal.display().to_string()}).to_string());
        assert!(
            read_trav["error"].is_string(),
            "expected traversal error: {read_trav}"
        );

        let read_img = workspace.read(&json!({"path": img_file.display().to_string()}).to_string());
        assert!(
            read_img["error"].is_string(),
            "expected image dir error: {read_img}"
        );

        let mut approve = |_: ApprovalRequest| async { ApprovalDecision::Approved };
        let write_spill = workspace
            .edit(
                WRITE_FILE,
                &json!({"path": spill_file.display().to_string(), "content": "hijack"}).to_string(),
                Some(5),
                None,
                &mut approve,
            )
            .await;
        assert!(
            write_spill["error"].is_string(),
            "expected write refusal: {write_spill}"
        );
        assert_eq!(
            std::fs::read_to_string(&spill_file).unwrap(),
            "alpha\nbeta\ngamma\n"
        );
    }

    #[tokio::test]
    async fn scratch_directory_allows_read_write_patch_and_enforces_boundaries() {
        let workspace_dir = tempfile::tempdir().unwrap();
        let profile = tempfile::tempdir().unwrap();
        let other_profile = tempfile::tempdir().unwrap();
        let scratch_dir = profile.path().join("cache").join("scratch");
        let other_scratch = other_profile.path().join("cache").join("scratch");
        std::fs::create_dir_all(&other_scratch).unwrap();

        let mut workspace = FileWorkspace::new(workspace_dir.path(), Some(profile.path()));
        let mut approve = |_: ApprovalRequest| async { ApprovalDecision::Approved };

        // Allowed: write_file into a brand-new nested directory inside active profile cache/scratch
        // (even before cache/scratch itself exists).
        let script = scratch_dir.join("ukp318").join("build_docx.py");
        let wrote = workspace
            .edit(
                WRITE_FILE,
                &json!({"path": script.display().to_string(), "content": "print('v1')\n"})
                    .to_string(),
                Some(5),
                None,
                &mut approve,
            )
            .await;
        assert!(wrote.get("error").is_none(), "expected write ok: {wrote}");
        assert_eq!(std::fs::read_to_string(&script).unwrap(), "print('v1')\n");

        // Allowed: read_file on the scratch file and listing cache/scratch.
        let read_back = workspace.read(&json!({"path": script.display().to_string()}).to_string());
        assert!(
            read_back["content"]
                .as_str()
                .unwrap()
                .contains("print('v1')"),
            "{read_back}"
        );
        let listing =
            workspace.read(&json!({"path": scratch_dir.display().to_string()}).to_string());
        assert_eq!(listing["is_directory"], true, "{listing}");
        assert!(
            listing["content"].as_str().unwrap().contains("ukp318/"),
            "{listing}"
        );

        // Allowed: patch on an existing scratch file.
        let patched = workspace
            .edit(
                PATCH,
                &json!({
                    "path": script.display().to_string(),
                    "old_string": "v1",
                    "new_string": "v2"
                })
                .to_string(),
                Some(5),
                None,
                &mut approve,
            )
            .await;
        assert!(
            patched.get("error").is_none(),
            "expected patch ok: {patched}"
        );
        assert_eq!(std::fs::read_to_string(&script).unwrap(), "print('v2')\n");

        // Denied: protected component inside scratch (.env), parent traversal, sibling profile
        // scratch, and symlink escape out of scratch.
        let dot_env = scratch_dir.join(".env");
        let write_env = workspace
            .edit(
                WRITE_FILE,
                &json!({"path": dot_env.display().to_string(), "content": "SECRET=1"}).to_string(),
                Some(5),
                None,
                &mut approve,
            )
            .await;
        assert!(
            write_env["error"].is_string(),
            "expected .env refusal: {write_env}"
        );

        let trav = scratch_dir.join("..").join("..").join("evil.txt");
        let write_trav = workspace
            .edit(
                WRITE_FILE,
                &json!({"path": trav.display().to_string(), "content": "x"}).to_string(),
                Some(5),
                None,
                &mut approve,
            )
            .await;
        assert!(
            write_trav["error"].is_string(),
            "expected traversal refusal: {write_trav}"
        );

        let other_file = other_scratch.join("probe.py");
        let write_other = workspace
            .edit(
                WRITE_FILE,
                &json!({"path": other_file.display().to_string(), "content": "x"}).to_string(),
                Some(5),
                None,
                &mut approve,
            )
            .await;
        assert!(
            write_other["error"].is_string(),
            "expected sibling profile refusal: {write_other}"
        );

        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            let escape_link = scratch_dir.join("escape");
            std::os::unix::fs::symlink(outside.path(), &escape_link).unwrap();
            let escaped_file = escape_link.join("pwn.txt");
            let write_escape = workspace
                .edit(
                    WRITE_FILE,
                    &json!({"path": escaped_file.display().to_string(), "content": "x"})
                        .to_string(),
                    Some(5),
                    None,
                    &mut approve,
                )
                .await;
            assert!(
                write_escape["error"].is_string(),
                "expected symlink escape refusal: {write_escape}"
            );
            assert!(!outside.path().join("pwn.txt").exists());
        }
    }

    #[tokio::test]
    async fn read_file_extracts_documents_and_write_guards_reject_binary_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let nb = json!({
            "cells": [
                {"cell_type": "markdown", "source": "# Notebook Heading"},
                {"cell_type": "code", "source": "x = 1", "outputs": [{"output_type": "stream", "text": "ok\n"}]}
            ]
        });
        std::fs::write(dir.path().join("demo.ipynb"), nb.to_string()).unwrap();

        let db_path = dir.path().join("sample.db");
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch("CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT); INSERT INTO users VALUES (1, 'a@b.c');").unwrap();
        }
        std::fs::write(dir.path().join("sample.db-wal"), b"walbytes").unwrap();
        std::fs::write(
            dir.path().join("doc.pdf"),
            b"%PDF-1.4\n1 0 obj\n<< /Length 25 >>\nstream\nBT (Invoice 99) Tj ET\nendstream\nendobj\n",
        )
        .unwrap();

        let mut workspace = FileWorkspace::new(dir.path(), None);

        let nb_res = workspace.read(r#"{"path": "demo.ipynb", "offset": 1, "limit": 2}"#);
        assert_eq!(nb_res["extracted_document"], true, "{nb_res}");
        assert_eq!(nb_res["truncated"], true, "{nb_res}");
        assert!(nb_res["content"]
            .as_str()
            .unwrap()
            .contains("1|# ── Markdown cell 1 ──"));

        let db_res = workspace.read(r#"{"path": "sample.db"}"#);
        assert_eq!(db_res["extracted_document"], true, "{db_res}");
        assert!(
            db_res["content"]
                .as_str()
                .unwrap()
                .contains("CREATE TABLE users"),
            "{db_res}"
        );

        let pdf_res = workspace.read(r#"{"path": "doc.pdf"}"#);
        assert_eq!(pdf_res["extracted_document"], true, "{pdf_res}");
        assert!(
            pdf_res["content"].as_str().unwrap().contains("Invoice 99"),
            "{pdf_res}"
        );

        // Binary document overwrite & SQLite sidecar writes must be rejected even after read.
        let mut approve = |_: ApprovalRequest| async { ApprovalDecision::Approved };
        let err_db = workspace
            .edit(
                WRITE_FILE,
                &json!({"path": "sample.db", "content": "corrupt"}).to_string(),
                Some(5),
                None,
                &mut approve,
            )
            .await;
        assert!(
            err_db["error"]
                .as_str()
                .unwrap()
                .contains("binary document"),
            "{err_db}"
        );

        let err_wal = workspace
            .edit(
                WRITE_FILE,
                &json!({"path": "sample.db-wal", "content": "corrupt"}).to_string(),
                Some(5),
                None,
                &mut approve,
            )
            .await;
        assert!(
            err_wal["error"]
                .as_str()
                .unwrap()
                .contains("SQLite sidecar"),
            "{err_wal}"
        );

        // Existing .ipynb remains writable as UTF-8 after full read.
        let nb_full = workspace.read(r#"{"path": "demo.ipynb"}"#);
        assert_eq!(nb_full["truncated"], false, "{nb_full}");
        let bad_magic = dir.path().join("corrupt.db");
        std::fs::write(&bad_magic, b"not sqlite").unwrap();
        let err_magic = workspace.read(r#"{"path": "corrupt.db"}"#);
        assert!(
            err_magic["error"]
                .as_str()
                .unwrap()
                .contains("document extraction failed"),
            "{err_magic}"
        );
    }

    #[tokio::test]
    async fn request_approval_honors_per_turn_policy_and_prompts_cross_platform() {
        use crate::approval_policy::{ApprovalPolicy, ApprovalSettings};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let req = || ApprovalRequest {
            target: "/workspace".into(),
            content: "print(1)".into(),
            action: ApprovalAction::RunCode,
            timeout_secs: 5,
            argv: None,
        };

        let yolo = ApprovalPolicy::new(ApprovalSettings {
            approve_all: true,
            ..ApprovalSettings::default()
        });
        let strict = ApprovalPolicy::new(ApprovalSettings::default());

        let prompts = Arc::new(AtomicUsize::new(0));
        let p_clone = Arc::clone(&prompts);
        let mut ask = move |_request: ApprovalRequest| {
            p_clone.fetch_add(1, Ordering::SeqCst);
            async { ApprovalDecision::Denied }
        };

        // Turn 1 with yolo auto-approves without prompting.
        let d1 = request_approval(req(), Some(&yolo), &mut ask).await;
        assert_eq!(d1, ApprovalDecision::Approved);
        assert_eq!(prompts.load(Ordering::SeqCst), 0);

        // Turn 2 with strict policy in the same process restores prompting.
        let d2 = request_approval(req(), Some(&strict), &mut ask).await;
        assert_eq!(d2, ApprovalDecision::Denied);
        assert_eq!(prompts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn blocks_sibling_hermes_and_hsr_profile_stores_when_cwd_is_home() {
        let fake_home = tempfile::tempdir().unwrap();
        let hsr_dir = fake_home.path().join(".hsr");
        let hermes_dir = fake_home.path().join(".hermes");
        let spill_dir = hsr_dir.join("cache").join("spillover");
        std::fs::create_dir_all(&spill_dir).unwrap();
        std::fs::create_dir_all(&hermes_dir).unwrap();

        std::fs::write(hermes_dir.join("auth.json"), r#"{"token":"secret"}"#).unwrap();
        std::fs::write(hermes_dir.join("state.db"), "sqlite-bytes").unwrap();
        std::fs::write(hsr_dir.join("auth.json"), r#"{"token":"secret2"}"#).unwrap();
        let spill_file = spill_dir.join("call_1.txt");
        std::fs::write(&spill_file, "ok spillover\n").unwrap();

        let mut workspace = FileWorkspace::new(fake_home.path(), Some(&hsr_dir));

        for blocked in [".hermes/auth.json", ".hermes/state.db", ".hsr/auth.json"] {
            let res = workspace.read(&json!({"path": blocked}).to_string());
            assert!(
                res["error"].is_string(),
                "expected {blocked} to be blocked, got: {res}"
            );
        }

        // Spillover cache under active `.hsr` profile remains readable read-only.
        let ok = workspace.read(&json!({"path": spill_file.display().to_string()}).to_string());
        assert!(
            ok["content"]
                .as_str()
                .unwrap_or("")
                .contains("ok spillover"),
            "expected spillover cache read to succeed, got: {ok}"
        );
    }

    #[test]
    fn project_docker_files_allowed_while_docker_config_and_windows_roaming_creds_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".docker/contexts/meta")).unwrap();
        std::fs::write(root.join(".docker/Dockerfile"), "FROM alpine:3.20\n").unwrap();
        std::fs::write(root.join(".docker/config.json"), r#"{"auths":{}}"#).unwrap();
        std::fs::write(root.join(".docker/contexts/meta/key.pem"), "private-key").unwrap();
        std::fs::create_dir_all(root.join(".kube")).unwrap();
        std::fs::write(root.join(".kube/config"), "kube-secret").unwrap();
        std::fs::create_dir_all(root.join(".gnupg")).unwrap();
        std::fs::write(root.join(".gnupg/private.key"), "gpg-secret").unwrap();
        std::fs::create_dir_all(root.join(".azure")).unwrap();
        std::fs::write(root.join(".azure/accessTokens.json"), "az-secret").unwrap();
        std::fs::create_dir_all(root.join(".password-store")).unwrap();
        std::fs::write(root.join(".password-store/bank.gpg"), "pass-secret").unwrap();

        std::fs::create_dir_all(root.join(".terraform.d")).unwrap();
        for file in [
            ".docker/ca.pem",
            ".vault-token",
            ".s3cfg",
            ".terraform.d/credentials.tfrc.json",
            ".bash_history",
        ] {
            std::fs::write(root.join(file), "synthetic-secret").unwrap();
        }

        // C1 + H2: project `.docker/Dockerfile` is readable via `read_file`, while home credential
        // stores and `.docker/{config.json,contexts}` are blocked by `FileWorkspace`.
        let mut workspace = FileWorkspace::new(root, None);
        let ok = workspace.read(&json!({"path": ".docker/Dockerfile"}).to_string());
        assert!(
            ok["content"]
                .as_str()
                .unwrap_or("")
                .contains("FROM alpine:3.20"),
            "project .docker/Dockerfile must remain readable: {ok}"
        );
        for blocked in [
            ".docker/config.json",
            ".docker/contexts/meta/key.pem",
            ".kube/config",
            ".gnupg/private.key",
            ".azure/accessTokens.json",
            ".password-store/bank.gpg",
            ".docker/ca.pem",
            ".vault-token",
            ".s3cfg",
            ".terraform.d/credentials.tfrc.json",
            ".bash_history",
        ] {
            let res = workspace.read(&json!({"path": blocked}).to_string());
            assert!(
                res["error"].is_string(),
                "{blocked} must be blocked by FileWorkspace: {res}"
            );
        }

        // C5 + H3: Windows AppData/Roaming credential stores and extra home stores blocked in sandbox.
        for rel in [
            "AppData/Roaming/gcloud/credentials.db",
            "AppData/Roaming/GitHub CLI/hosts.yml",
            "AppData/Roaming/gnupg/secring.gpg",
            ".claude/.credentials.json",
            ".codex/auth.json",
            ".config/rclone/rclone.conf",
            ".vault-token",
            ".terraform.d/credentials.tfrc.json",
            ".m2/settings.xml",
            ".s3cfg",
            ".bash_history",
        ] {
            let p = root.join(rel);
            assert!(
                check_protected_read_path(&p, None).is_err(),
                "expected sandbox read of {rel} to be blocked"
            );
        }
    }

    #[test]
    fn credential_files_are_protected_in_the_home_directory_only() {
        let home = Path::new("/home/someone");
        for name in [".netrc", "_netrc", ".npmrc", ".pgpass", ".git-credentials"] {
            assert!(is_home_credential_file(&home.join(name), Some(home)));
            assert!(!is_home_credential_file(
                &home.join("project").join(name),
                Some(home)
            ));
            assert!(!is_home_credential_file(&home.join(name), None));
        }
        assert!(!is_home_credential_file(&home.join("notes"), Some(home)));
    }

    #[test]
    fn read_file_tail_returns_last_lines_with_real_line_numbers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file_path = dir.path().join("log.txt");
        std::fs::write(&file_path, "one\ntwo\nthree\nfour\nfive\n").expect("write");
        let mut ws = FileWorkspace::new(dir.path(), None);

        let res = ws.read(&json!({"path": "log.txt", "tail": 2}).to_string());
        assert_eq!(res["content"], "4|four\n5|five");
        assert_eq!(res["total_lines"], 5);
        assert_eq!(res["truncated"], true);
        assert!(res["hint"]
            .as_str()
            .is_some_and(|h| h.contains("last 2 of 5")));

        // tail larger than file returns entire file without truncation.
        let full = ws.read(&json!({"path": "log.txt", "tail": 50}).to_string());
        assert_eq!(full["content"], "1|one\n2|two\n3|three\n4|four\n5|five");
        assert_eq!(full["truncated"], false);

        // tail=0 is rejected.
        let bad = ws.read(&json!({"path": "log.txt", "tail": 0}).to_string());
        assert_eq!(bad["error"], "Invalid tail");
    }

    #[test]
    fn read_file_lists_directory_and_excludes_protected_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("README.md"), "hello").expect("write");
        std::fs::create_dir(dir.path().join("src")).expect("mkdir src");
        std::fs::create_dir(dir.path().join(".git")).expect("mkdir .git");
        let mut ws = FileWorkspace::new(dir.path(), None);

        let res = ws.read(&json!({"path": "."}).to_string());
        assert_eq!(res["is_directory"], true);
        assert_eq!(res["truncated"], false);
        assert_eq!(res["entries"], json!(["README.md", "src/"]));
        assert_eq!(res["content"], "README.md\nsrc/");
    }

    #[tokio::test]
    async fn read_file_and_patch_preserve_zwnj_rlm_and_zwsp_through_tool_sanitization() {
        let dir = tempfile::tempdir().expect("tempdir");
        let original = "می\u{200c}خواهم\nrtl\u{200f}mark\nzw\u{200b}sp\n";
        std::fs::write(dir.path().join("i18n.txt"), original).expect("write");
        let mut ws = FileWorkspace::new(dir.path(), None);

        let mut read_out = ws.read(&json!({"path": "i18n.txt"}).to_string());
        crate::unicode_sanitize::strip_tags_and_bidi_overrides_in_json(&mut read_out);
        let shown = read_out["content"].as_str().expect("content");
        assert!(shown.contains("می\u{200c}خواهم"), "ZWNJ lost: {shown:?}");
        assert!(shown.contains("rtl\u{200f}mark"), "RLM lost: {shown:?}");
        assert!(shown.contains("zw\u{200b}sp"), "ZWSP lost: {shown:?}");

        let patch_args = json!({
            "path": "i18n.txt",
            "old_string": "می\u{200c}خواهم\nrtl\u{200f}mark",
            "new_string": "می\u{200c}خواهم!\nrtl\u{200f}MARK"
        })
        .to_string();
        let patch_out = ws
            .edit(PATCH, &patch_args, Some(30), None, &mut |_| async {
                ApprovalDecision::Approved
            })
            .await;
        assert_eq!(patch_out["success"], true, "patch failed: {patch_out}");
        let after = std::fs::read_to_string(dir.path().join("i18n.txt")).expect("read after");
        assert_eq!(after, "می\u{200c}خواهم!\nrtl\u{200f}MARK\nzw\u{200b}sp\n");
    }
}
