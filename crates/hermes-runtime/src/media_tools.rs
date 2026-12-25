//! `transcribe` and `video_frames`: speech and pictures out of audio and video files.
//!
//! Both run the `ffmpeg` found in `PATH` and belong to the toolset `media`, which no default
//! includes: files are sent to the configured speech-to-text server only when a profile asks for it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use futures_util::stream::FuturesOrdered;
use futures_util::StreamExt as _;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::Command;

use crate::excel_tools::resolve_workspace_path;
use crate::paths::PathExt as _;
use crate::stt::{transcribe_wav, Segment, SttSettings, Transcript};

pub(crate) const TRANSCRIBE: &str = "transcribe";
pub(crate) const VIDEO_FRAMES: &str = "video_frames";

const SAMPLE_RATE: usize = 16_000;
const BYTES_PER_SECOND: usize = SAMPLE_RATE * 2;
/// 10 MB of sound per request, well under the 25 MB that Whisper servers accept.
const CHUNK_SECONDS: usize = 300;
/// The piece when the server gives no times: a text is then placed to within this many seconds.
const SHORT_CHUNK_SECONDS: usize = 30;
/// Chunks end at the quietest moment of their last seconds, so words are not cut.
const PAUSE_SEARCH_SECONDS: usize = 5;
const PARALLEL_REQUESTS: usize = 3;
/// Below this peak (of 32767) there is no speech, and a model would invent some.
const SILENCE_PEAK: u16 = 100;

const MAX_FRAMES: usize = 200;
const DEFAULT_FRAME_WIDTH: u64 = 1600;
const FRAME_TIMEOUT: Duration = Duration::from_secs(60);
/// A small grey copy of each frame, for finding repeated ones.
const THUMB: (usize, usize) = (160, 90);

/// The absolute path of `ffmpeg`, looked up once.
static FFMPEG: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
    let name = format!("ffmpeg{}", std::env::consts::EXE_SUFFIX);
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(&name))
        .find(|file| file.is_file())
});

pub(crate) fn ffmpeg_available() -> bool {
    FFMPEG.is_some()
}

pub(crate) fn transcribe_schema() -> Value {
    json!({
        "type": "function",
        "function": serde_json::from_str::<Value>(include_str!("schemas/transcribe.json"))
            .unwrap_or_default()
    })
}

pub(crate) fn video_frames_schema() -> Value {
    json!({
        "type": "function",
        "function": serde_json::from_str::<Value>(include_str!("schemas/video_frames.json"))
            .unwrap_or_default()
    })
}

fn ffmpeg() -> Result<Command, String> {
    let program = FFMPEG
        .as_ref()
        .ok_or("ffmpeg is not installed, so audio and video files cannot be read")?;
    let mut command = Command::new(program);
    command
        .args(["-hide_banner", "-nostdin", "-threads", "2"])
        // By default filters start a thread per processor, and a server with many of them goes
        // over the process limit of a sandbox.
        .args(["-filter_threads", "1"])
        // A playlist or a container must not make it open other files or addresses.
        .args(["-protocol_whitelist", "file,pipe"])
        .stdin(Stdio::null())
        .kill_on_drop(true);
    // It reads files of strangers: keep the keys of this process away from it.
    command.env_clear();
    if let Some(root) = std::env::var_os("SYSTEMROOT") {
        command.env("SYSTEMROOT", root);
    }
    Ok(command)
}

fn input_arg(path: &Path) -> std::ffi::OsString {
    // Without the prefix a name with a colon would be taken for a protocol.
    let mut arg = std::ffi::OsString::from("file:");
    arg.push(path);
    arg
}

struct Info {
    duration: Option<f64>,
    video: bool,
    audio: bool,
}

/// What `ffmpeg -i` prints about a file.
async fn inspect(path: &Path) -> Result<Info, String> {
    let run = ffmpeg()?.arg("-i").arg(input_arg(path)).output();
    let output = tokio::time::timeout(FRAME_TIMEOUT, run)
        .await
        .map_err(|_| "reading the file took too long".to_owned())?
        .map_err(|e| format!("failed to run ffmpeg: {e}"))?;
    let text = String::from_utf8_lossy(&output.stderr);
    let info = parse_info(&text);
    if !info.audio && !info.video {
        return Err(format!(
            "not a readable audio or video file, or a damaged one ({}). Do not try to repair it by \
             hand: tell the user, and suggest saving or converting it again",
            problem(&text)
        ));
    }
    Ok(info)
}

/// The length of a video whose header does not tell it, as in live recordings: read to the end.
async fn measure(path: &Path) -> Option<f64> {
    let mut command = ffmpeg().ok()?;
    command
        .args(["-v", "error", "-y", "-i"])
        .arg(input_arg(path))
        .args(["-map", "0:v:0", "-c", "copy", "-f", "rawvideo"])
        .args(["-progress", "pipe:2", "pipe:1"])
        .stdout(Stdio::null());
    let output = tokio::time::timeout(FRAME_TIMEOUT, command.output())
        .await
        .ok()?
        .ok()?;
    let text = String::from_utf8_lossy(&output.stderr);
    let times = text
        .lines()
        .filter_map(|line| line.strip_prefix("out_time="));
    times
        .filter_map(parse_time)
        .next_back()
        .filter(|time| *time > 0.0)
}

/// The first thing `ffmpeg` complained about: what follows is only its consequence.
fn problem(text: &str) -> String {
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix('[')?.split_once("] "));
    line.map_or_else(|| last_line(text), |(_, said)| last_line(said))
}

fn parse_info(text: &str) -> Info {
    let stream = |kind: &str| {
        text.lines().any(|line| {
            line.trim_start().starts_with("Stream #")
                && line.contains(kind)
                && !line.contains("(attached pic)")
        })
    };
    Info {
        duration: text
            .split_once("Duration: ")
            .and_then(|(_, rest)| parse_time(rest.split(',').next()?.trim())),
        video: stream(" Video: "),
        audio: stream(" Audio: "),
    }
}

fn last_line(text: &str) -> String {
    let line = text.lines().rev().find(|line| {
        let line = line.trim();
        !line.is_empty() && !line.starts_with("At least one output file")
    });
    line.unwrap_or("no details")
        .trim()
        .chars()
        .take(300)
        .collect()
}

/// `90`, `1:30` and `0:01:30.5` as seconds.
fn parse_time(text: &str) -> Option<f64> {
    let mut total = 0.0;
    for part in text.trim().split(':') {
        let value: f64 = part.parse().ok()?;
        total = total * 60.0 + value;
    }
    (total.is_finite() && total >= 0.0).then_some(total)
}

fn time_arg(value: &Value) -> Result<Option<f64>, String> {
    let time = match value {
        Value::Null => return Ok(None),
        Value::Number(number) => number.as_f64().filter(|n| n.is_finite() && *n >= 0.0),
        Value::String(text) => parse_time(text),
        _ => None,
    };
    time.map(Some)
        .ok_or_else(|| format!("invalid time {value}: use seconds or \"hh:mm:ss\""))
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

// ── transcribe ───────────────────────────────────────────────────────────────────────────────────

pub(crate) async fn transcribe(
    arguments: &str,
    settings: &SttSettings,
    root: &Path,
    profile: Option<&Path>,
) -> Value {
    match transcribe_inner(arguments, settings, root, profile).await {
        Ok(value) => value,
        Err(error) => json!({"success": false, "error": error}),
    }
}

async fn transcribe_inner(
    arguments: &str,
    settings: &SttSettings,
    root: &Path,
    profile: Option<&Path>,
) -> Result<Value, String> {
    let args: Value =
        serde_json::from_str(arguments).map_err(|e| format!("invalid arguments: {e}"))?;
    let path = args["path"].as_str().ok_or("transcribe requires 'path'")?;
    let path = resolve_workspace_path(root, profile, path, true)?;
    let start = time_arg(&args["start"])?.unwrap_or(0.0);
    let end = time_arg(&args["end"])?;
    if end.is_some_and(|end| end <= start) {
        return Err("'end' must be later than 'start'".to_owned());
    }
    let mut settings = settings.clone();
    if let Some(language) = args["language"].as_str().filter(|l| !l.trim().is_empty()) {
        settings.language = Some(language.trim().to_owned());
    }

    let info = inspect(&path).await?;
    if !info.audio {
        return Err("the file has no sound track".to_owned());
    }
    let mut command = ffmpeg()?;
    command.args(["-v", "error", "-ss", &format!("{start}")]);
    if let Some(end) = end {
        command.args(["-t", &format!("{}", end - start)]);
    }
    command
        .arg("-i")
        .arg(input_arg(&path))
        .args(["-map", "0:a:0", "-vn", "-ac", "1", "-ar"])
        .arg(SAMPLE_RATE.to_string())
        .args(["-f", "s16le", "pipe:1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|e| format!("failed to run ffmpeg: {e}"))?;
    let sound = child.stdout.take().ok_or("ffmpeg gave no output")?;
    let mut errors = child.stderr.take().ok_or("ffmpeg gave no output")?;
    // Read along, or a talkative ffmpeg would block on a full pipe.
    let errors = tokio::spawn(async move {
        let mut text = Vec::new();
        let _ = (&mut errors).take(64 * 1024).read_to_end(&mut text).await;
        let _ = tokio::io::copy(&mut errors, &mut tokio::io::sink()).await;
        String::from_utf8_lossy(&text).into_owned()
    });

    let speech = transcribe_sound(sound, start, |wav, times| {
        let settings = &settings;
        async move { transcribe_wav(settings, &wav, times).await }
    })
    .await?;
    let status = child
        .wait()
        .await
        .map_err(|e| format!("failed to run ffmpeg: {e}"))?;
    let errors = errors.await.unwrap_or_default();
    if speech.seconds == 0.0 && !status.success() {
        return Err(format!(
            "failed to read the sound track: {}",
            last_line(&errors)
        ));
    }

    let segments: Vec<Value> = speech
        .segments
        .iter()
        .map(|s| json!({"start": round2(s.start), "end": round2(s.end), "text": s.text}))
        .collect();
    let mut result = json!({
        "success": true,
        "duration": info.duration,
        "transcribed_until": round2(start + speech.seconds),
        "segments": segments,
        "times": if speech.exact { "exact" } else { "approximate" },
    });
    let mut notes = Vec::new();
    if speech.segments.is_empty() {
        notes.push("no speech was found".to_owned());
    }
    if !speech.exact {
        notes.push(format!(
            "the speech server gives no times, so each segment covers up to {SHORT_CHUNK_SECONDS} seconds"
        ));
    }
    // After a problem `ffmpeg` is only cut off.
    if !status.success() && speech.problem.is_none() {
        notes.push(format!(
            "the file is damaged, and the text may be incomplete: {}",
            last_line(&errors)
        ));
    }
    if let Some(problem) = speech.problem {
        notes.push(format!(
            "stopped at {} s: {problem}. Call again with 'start' to get the rest",
            round2(start + speech.seconds)
        ));
    }
    if !notes.is_empty() {
        result["note"] = json!(notes.join("; "));
    }
    Ok(result)
}

struct Speech {
    segments: Vec<Segment>,
    /// How much sound has been transcribed.
    seconds: f64,
    exact: bool,
    /// Why it ended early, with something to show for the time before.
    problem: Option<String>,
}

/// Cut 16 kHz mono samples into chunks and send them, a few at a time, keeping the order.
async fn transcribe_sound<R, F, Fut>(sound: R, start: f64, send: F) -> Result<Speech, String>
where
    R: AsyncRead + Unpin,
    F: Fn(Vec<u8>, bool) -> Fut,
    Fut: std::future::Future<Output = Result<Transcript, String>>,
{
    let mut chunks = Chunks {
        sound,
        rest: Vec::new(),
        ended: false,
    };
    let mut speech = Speech {
        segments: Vec::new(),
        seconds: 0.0,
        exact: true,
        problem: None,
    };
    // The first chunk with speech shows whether this server gives times.
    let mut first = Vec::new();
    let mut at = start;
    while let Some(chunk) = chunks.next(CHUNK_SECONDS).await? {
        if is_silent(&chunk) {
            at += seconds(&chunk);
            speech.seconds = at - start;
            continue;
        }
        first = chunk;
        break;
    }
    if first.is_empty() {
        return Ok(speech);
    }
    let transcript = send(wav(&first), true).await?;
    if let Some(segments) = transcript.segments {
        add_segments(&mut speech.segments, segments, at, seconds(&first));
        at += seconds(&first);
        speech.seconds = at - start;
    } else {
        speech.exact = false;
        if seconds(&first) <= SHORT_CHUNK_SECONDS as f64 {
            push_text(&mut speech.segments, transcript.text, at, seconds(&first));
            at += seconds(&first);
            speech.seconds = at - start;
        } else {
            // Once more, in short pieces.
            first.extend_from_slice(&chunks.rest);
            chunks.rest = first;
        }
    }

    let size = if speech.exact {
        CHUNK_SECONDS
    } else {
        SHORT_CHUNK_SECONDS
    };
    let mut running = FuturesOrdered::new();
    let mut open = true;
    loop {
        while open && running.len() < PARALLEL_REQUESTS {
            let Some(chunk) = chunks.next(size).await? else {
                open = false;
                break;
            };
            let (from, length) = (at, seconds(&chunk));
            at += length;
            let request = (!is_silent(&chunk)).then(|| send(wav(&chunk), speech.exact));
            running.push_back(async move {
                let answer = match request {
                    Some(request) => request.await.map(Some),
                    None => Ok(None),
                };
                (from, length, answer)
            });
        }
        let Some((from, length, answer)) = running.next().await else {
            return Ok(speech);
        };
        match answer {
            Ok(None) => {}
            Ok(Some(Transcript {
                segments: Some(segments),
                ..
            })) => add_segments(&mut speech.segments, segments, from, length),
            Ok(Some(transcript)) => {
                push_text(&mut speech.segments, transcript.text, from, length);
            }
            // Minutes of paid work are not thrown away for one failed request.
            Err(problem) if speech.seconds > 0.0 => {
                speech.problem = Some(problem);
                return Ok(speech);
            }
            Err(problem) => return Err(problem),
        }
        speech.seconds = from + length - start;
    }
}

fn add_segments(all: &mut Vec<Segment>, new: Vec<Segment>, from: f64, length: f64) {
    for segment in new {
        let text = segment.text.trim();
        if !text.is_empty() {
            let start = segment.start.clamp(0.0, length);
            all.push(Segment {
                start: from + start,
                end: from + segment.end.clamp(start, length),
                text: text.to_owned(),
            });
        }
    }
}

fn push_text(all: &mut Vec<Segment>, text: String, from: f64, length: f64) {
    let whole = Segment {
        start: 0.0,
        end: length,
        text,
    };
    add_segments(all, vec![whole], from, length);
}

struct Chunks<R> {
    sound: R,
    rest: Vec<u8>,
    ended: bool,
}

impl<R: AsyncRead + Unpin> Chunks<R> {
    /// Up to `limit` seconds, cut at a quiet moment.
    async fn next(&mut self, limit: usize) -> Result<Option<Vec<u8>>, String> {
        let size = limit * BYTES_PER_SECOND;
        while self.rest.len() < size && !self.ended {
            let missing = (size - self.rest.len()) as u64;
            let read = (&mut self.sound)
                .take(missing)
                .read_to_end(&mut self.rest)
                .await
                .map_err(|e| format!("failed to read the sound track: {e}"))?;
            self.ended = read == 0;
        }
        self.rest.truncate(self.rest.len() / 2 * 2);
        if self.rest.is_empty() {
            return Ok(None);
        }
        let cut = if self.rest.len() < size || (self.ended && self.rest.len() == size) {
            self.rest.len()
        } else {
            quiet_cut(&self.rest[..size])
        };
        let tail = self.rest.split_off(cut);
        Ok(Some(std::mem::replace(&mut self.rest, tail)))
    }
}

fn samples(sound: &[u8]) -> impl Iterator<Item = u16> + '_ {
    sound
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| i16::from_le_bytes(*pair).unsigned_abs())
}

fn seconds(sound: &[u8]) -> f64 {
    sound.len() as f64 / BYTES_PER_SECOND as f64
}

fn is_silent(sound: &[u8]) -> bool {
    samples(sound).all(|sample| sample < SILENCE_PEAK)
}

/// The middle of the quietest fifth of a second near the end.
fn quiet_cut(sound: &[u8]) -> usize {
    let window = BYTES_PER_SECOND / 5;
    let from = sound
        .len()
        .saturating_sub(PAUSE_SEARCH_SECONDS * BYTES_PER_SECOND);
    let quietest = sound[from..]
        .chunks_exact(window)
        .enumerate()
        .min_by_key(|(_, part)| samples(part).map(u64::from).sum::<u64>());
    quietest.map_or(sound.len(), |(index, _)| {
        from + index * window + window / 4 * 2
    })
}

fn wav(sound: &[u8]) -> Vec<u8> {
    let length = sound.len() as u32;
    let mut out = Vec::with_capacity(sound.len() + 44);
    out.extend(b"RIFF");
    out.extend((36 + length).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend(1u16.to_le_bytes()); // PCM
    out.extend(1u16.to_le_bytes()); // mono
    out.extend((SAMPLE_RATE as u32).to_le_bytes());
    out.extend((BYTES_PER_SECOND as u32).to_le_bytes());
    out.extend(2u16.to_le_bytes());
    out.extend(16u16.to_le_bytes());
    out.extend(b"data");
    out.extend(length.to_le_bytes());
    out.extend(sound);
    out
}

// ── video_frames ─────────────────────────────────────────────────────────────────────────────────

/// The workspace directory the frames go to when the model names one; it needs an approval.
pub(crate) fn frames_out_dir(arguments: &str) -> Option<String> {
    let args: Value = serde_json::from_str(arguments).ok()?;
    let dir = args["out_dir"].as_str()?.trim();
    (!dir.is_empty()).then(|| dir.to_owned())
}

pub(crate) async fn video_frames(arguments: &str, root: &Path, profile: Option<&Path>) -> Value {
    match video_frames_inner(arguments, root, profile).await {
        Ok(value) => value,
        Err(error) => json!({"success": false, "error": error}),
    }
}

async fn video_frames_inner(
    arguments: &str,
    root: &Path,
    profile: Option<&Path>,
) -> Result<Value, String> {
    let args: Value =
        serde_json::from_str(arguments).map_err(|e| format!("invalid arguments: {e}"))?;
    let path = args["path"]
        .as_str()
        .ok_or("video_frames requires 'path'")?;
    let path = resolve_workspace_path(root, profile, path, true)?;
    let mut info = inspect(&path).await?;
    if !info.video {
        return Err("the file has no video track".to_owned());
    }
    if info.duration.is_none() {
        info.duration = measure(&path).await;
    }
    let (times, asked) = frame_times(&args, info.duration)?;
    let width = args["width"]
        .as_u64()
        .unwrap_or(DEFAULT_FRAME_WIDTH)
        .clamp(64, 3840);
    let keep_similar = args["keep_similar"].as_bool().unwrap_or(false);

    let dir = match (frames_out_dir(arguments), profile) {
        (Some(dir), _) => {
            let dir = resolve_workspace_path(root, profile, &dir, false)?;
            fs::create_dir_all(&dir).map_err(|e| format!("cannot create the directory: {e}"))?;
            dir
        }
        // Next to the pages of `pdf_extract_images`: `vision_analyze` and `docx_write` read there.
        (None, Some(profile)) => {
            let cache = profile.join("cache").join("images");
            fs::create_dir_all(&cache).map_err(|e| format!("cannot create the directory: {e}"))?;
            tempfile::Builder::new()
                .prefix("frames-")
                .tempdir_in(&cache)
                .map_err(|e| format!("cannot create the directory: {e}"))?
                .keep()
        }
        (None, None) => return Err("video_frames requires 'out_dir' without a profile".to_owned()),
    };

    let mut frames: Vec<Value> = Vec::new();
    let mut failed = Vec::new();
    let mut last: Option<Vec<u8>> = None;
    for time in times {
        let file = dir.join(frame_name(time));
        match grab(&path, time, width, &file).await {
            Ok(thumb) => {
                if !keep_similar && last.as_ref().is_some_and(|last| looks_same(last, &thumb)) {
                    let _ = fs::remove_file(&file);
                    if let Some(shown) = frames.last_mut() {
                        shown["until"] = json!(round2(time));
                    }
                    continue;
                }
                last = Some(thumb);
                let (time, path) = (round2(time), shown_path(&file, root));
                frames.push(json!({"time": time, "until": time, "path": path}));
            }
            Err(error) => failed.push(json!({"time": round2(time), "error": error})),
        }
    }
    if frames.is_empty() {
        let reason = failed.first().map_or("no frame was found", |f| {
            f["error"].as_str().unwrap_or_default()
        });
        return Err(format!("no frames could be read: {reason}"));
    }
    let mut result = json!({"success": true, "duration": info.duration, "frames": frames});
    if !failed.is_empty() {
        result["failed"] = json!(failed);
    }
    if asked > MAX_FRAMES {
        result["note"] = json!(format!(
            "only the first {MAX_FRAMES} of {asked} times were used; call again for the rest"
        ));
    }
    Ok(result)
}

/// The wanted times in order, at most `MAX_FRAMES`, and how many were asked for.
fn frame_times(args: &Value, duration: Option<f64>) -> Result<(Vec<f64>, usize), String> {
    let mut times = match &args["times"] {
        Value::Null => Vec::new(),
        Value::Array(items) => items
            .iter()
            .map(|item| time_arg(item)?.ok_or_else(|| "'times' must not contain null".to_owned()))
            .collect::<Result<Vec<_>, _>>()?,
        single => time_arg(single)?.into_iter().collect(),
    };
    if times.is_empty() {
        let duration = duration.ok_or("the length of the video is unknown; pass 'times'")?;
        let every = match time_arg(&args["every"])? {
            Some(every) if every >= 0.1 => every,
            Some(_) => return Err("'every' must be at least 0.1 seconds".to_owned()),
            None => (duration / 60.0).max(5.0),
        };
        let count = ((duration / every).ceil() as usize).max(1);
        times.extend((0..count.min(MAX_FRAMES)).map(|i| i as f64 * every));
        return Ok((times, count));
    }
    times.sort_by(f64::total_cmp);
    times.dedup_by(|a, b| (*a - *b).abs() < 0.001);
    if let Some(duration) = duration {
        // Times come from a transcript, whose last segment may end after the last frame.
        let last = (duration - 0.2).max(0.0);
        for time in &mut times {
            if *time > last && *time <= duration + 2.0 {
                *time = last;
            }
        }
        times.dedup();
    }
    let asked = times.len();
    times.truncate(MAX_FRAMES);
    Ok((times, asked))
}

fn frame_name(time: f64) -> String {
    let millis = (time * 1000.0).round() as u64;
    let (seconds, rest) = (millis / 1000, millis % 1000);
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if rest == 0 {
        format!("frame_{hours:02}-{minutes:02}-{seconds:02}.jpg")
    } else {
        format!("frame_{hours:02}-{minutes:02}-{seconds:02}_{rest:03}.jpg")
    }
}

fn shown_path(file: &Path, root: &Path) -> String {
    let root = root.canonical().unwrap_or_else(|_| root.to_path_buf());
    let inside = file.strip_prefix(&root).unwrap_or(file);
    inside.display().to_string()
}

/// Save the frame at `time` as JPEG and return its small grey copy.
async fn grab(video: &Path, time: f64, width: u64, file: &Path) -> Result<Vec<u8>, String> {
    let mut command = ffmpeg()?;
    command
        .args(["-v", "error", "-y", "-ss", &format!("{time:.3}"), "-i"])
        .arg(input_arg(video))
        .args(["-map", "0:v:0", "-frames:v", "1", "-vf"])
        .arg(format!(
            "scale='min({width},iw)':-2:out_range=full,format=yuvj420p"
        ))
        // `-threads` before the input is only for the decoder.
        .args(["-threads", "1", "-q:v", "3", "-update", "1", "-f", "image2"])
        .arg(input_arg(file))
        .args(["-map", "0:v:0", "-frames:v", "1", "-vf"])
        .arg(format!("scale={}:{},format=gray", THUMB.0, THUMB.1))
        .args(["-threads", "1", "-f", "rawvideo", "pipe:1"]);
    let output = tokio::time::timeout(FRAME_TIMEOUT, command.output())
        .await
        .map_err(|_| "took too long".to_owned())?
        .map_err(|e| format!("failed to run ffmpeg: {e}"))?;
    if output.stdout.len() != THUMB.0 * THUMB.1 || !file.is_file() {
        let text = String::from_utf8_lossy(&output.stderr);
        return Err(if text.trim().is_empty() {
            "there is no frame at this time".to_owned()
        } else {
            last_line(&text)
        });
    }
    Ok(output.stdout)
}

/// Whether less than half a percent of the picture has changed: a cursor or a clock, not a page.
fn looks_same(a: &[u8], b: &[u8]) -> bool {
    let changed = a
        .iter()
        .zip(b)
        .filter(|(a, b)| a.abs_diff(**b) > 20)
        .count();
    a.len() == b.len() && changed * 200 < a.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Loud sound with quiet fifths of a second at the given times.
    fn sound(seconds: usize, pauses: &[f64]) -> Vec<u8> {
        let mut out: Vec<u8> = std::iter::repeat_n(5000i16.to_le_bytes(), seconds * SAMPLE_RATE)
            .flatten()
            .collect();
        for pause in pauses {
            let at = (pause * SAMPLE_RATE as f64) as usize * 2;
            out[at..at + BYTES_PER_SECOND / 5].fill(0);
        }
        out
    }

    fn segment(start: f64, end: f64, text: &str) -> Segment {
        let text = text.to_owned();
        Segment { start, end, text }
    }

    #[tokio::test]
    async fn long_sound_is_cut_at_pauses_and_times_continue() {
        // Pauses at 298 s and, counted from that cut, at the end of the second chunk.
        let data = sound(700, &[298.0, 595.0]);
        let lengths = Mutex::new(Vec::new());
        let speech = transcribe_sound(&data[..], 10.0, |wav, times| {
            assert!(times);
            assert_eq!(&wav[..4], b"RIFF");
            let length = seconds(&wav[44..]);
            lengths.lock().unwrap().push(length);
            async move {
                let segments = vec![segment(1.0, 2.0, " a "), segment(length - 1.0, 999.0, "b")];
                let (text, segments) = ("a b".to_owned(), Some(segments));
                Ok(Transcript { text, segments })
            }
        })
        .await
        .unwrap();
        assert_eq!(*lengths.lock().unwrap(), [298.1, 296.9, 105.0]);
        assert!(speech.exact && speech.problem.is_none());
        assert!((speech.seconds - 700.0).abs() < 0.001);
        let starts: Vec<f64> = speech.segments.iter().map(|s| round2(s.start)).collect();
        assert_eq!(starts, [11.0, 307.1, 309.1, 604.0, 606.0, 709.0]);
        assert_eq!(speech.segments[0].text, "a");
        // A time past the end of the chunk is a mistake of the model.
        assert_eq!(round2(speech.segments[1].end), 308.1);
    }

    #[tokio::test]
    async fn without_times_from_the_server_short_pieces_give_them() {
        let mut data = sound(70, &[28.0]);
        data.extend(vec![0; 40 * BYTES_PER_SECOND]); // nobody speaks: not sent
        let asked = Mutex::new(Vec::new());
        let speech = transcribe_sound(&data[..], 0.0, |_, times| {
            let mut asked = asked.lock().unwrap();
            asked.push(times);
            let text = format!("part {}", asked.len());
            async move {
                let segments = None;
                Ok(Transcript { text, segments })
            }
        })
        .await
        .unwrap();
        assert!(!speech.exact);
        assert_eq!(speech.seconds, 110.0);
        let found: Vec<_> = speech.segments.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(found, ["part 2", "part 3", "part 4"]);
        assert_eq!(round2(speech.segments[1].start), 28.1);
        assert_eq!(*asked.lock().unwrap(), [true, false, false, false]);
    }

    #[tokio::test]
    async fn a_failure_keeps_the_finished_part_and_silence_is_not_sent() {
        let data = sound(900, &[]);
        let count = Mutex::new(0);
        let speech = transcribe_sound(&data[..], 0.0, |_, _| {
            let mut count = count.lock().unwrap();
            *count += 1;
            let fails = *count == 2;
            async move {
                if fails {
                    return Err("HTTP 503".to_owned());
                }
                let segments = Some(vec![segment(0.0, 1.0, "x")]);
                let text = "x".to_owned();
                Ok(Transcript { text, segments })
            }
        })
        .await
        .unwrap();
        assert_eq!(speech.segments.len(), 1);
        assert_eq!(speech.problem.as_deref(), Some("HTTP 503"));
        assert!(speech.seconds > 290.0 && speech.seconds <= 300.0);

        let never = |_: Vec<u8>, _: bool| async { Err("must not be called".to_owned()) };
        let quiet = vec![0; 400 * BYTES_PER_SECOND];
        let speech = transcribe_sound(&quiet[..], 0.0, never).await.unwrap();
        assert!(speech.segments.is_empty() && speech.seconds == 400.0);
        assert!(transcribe_sound(&data[..], 0.0, never).await.is_err());
    }

    #[test]
    fn times_are_parsed_and_limited() {
        assert_eq!(parse_time("01:02:03.5"), Some(3723.5));
        assert_eq!(parse_time("90"), Some(90.0));
        for bad in ["", "x", "-1", "nan", "inf"] {
            assert_eq!(parse_time(bad), None, "{bad}");
        }
        let times = |args: Value, duration| frame_times(&args, duration);
        let (found, asked) = times(json!({"times": [7, "0:05", 7.0, 61]}), Some(60.0)).unwrap();
        assert_eq!((found, asked), (vec![5.0, 7.0, 59.8], 3));
        let (found, asked) = times(json!({"every": 0.5}), Some(1000.0)).unwrap();
        assert_eq!((found.len(), asked), (MAX_FRAMES, 2000));
        let (found, _) = times(json!({}), Some(3600.0)).unwrap();
        assert_eq!((found.len(), found[1]), (60, 60.0));
        assert_eq!(times(json!({}), Some(0.04)).unwrap().0, [0.0]);
        assert!(times(json!({}), None).is_err());
        assert!(times(json!({"every": 0}), Some(9.0)).is_err());
        assert!(times(json!({"times": [-1]}), Some(9.0)).is_err());
        assert_eq!(frame_name(3723.5), "frame_01-02-03_500.jpg");
        assert_eq!(frame_name(59.9999), "frame_00-01-00.jpg");
    }

    #[test]
    fn file_information_is_read_from_ffmpeg() {
        let info = parse_info(
            "Input #0, mov, from 'a.mp4':\n  Duration: 00:01:02.50, start: 0.0, bitrate: 9 kb/s\n  \
             Stream #0:0[0x1](und): Video: h264 (High), yuv420p, 640x360\n  \
             Stream #0:1[0x2](und): Audio: aac (LC), 48000 Hz\n",
        );
        assert!(info.video && info.audio && info.duration == Some(62.5));
        let cover = parse_info("  Duration: N/A\n  Stream #0:0: Video: mjpeg (attached pic)\n");
        assert!(!cover.video && !cover.audio && cover.duration.is_none());
    }

    #[test]
    fn small_changes_are_the_same_picture() {
        let page = vec![200u8; THUMB.0 * THUMB.1];
        let mut cursor = page.clone();
        cursor[..60].fill(0);
        assert!(looks_same(&page, &cursor));
        let mut text = page.clone();
        text[..90].fill(0);
        assert!(!looks_same(&page, &text));
    }

    #[test]
    fn only_a_profile_that_names_the_toolset_gets_the_tools() {
        let policy = |yaml: &str| {
            crate::tool_policy::ToolPolicy::from_config(&serde_yaml::from_str(yaml).unwrap())
        };
        assert!(policy("platform_toolsets: {cli: [media]}").names(TRANSCRIBE));
        assert!(!policy("{}").names(TRANSCRIBE));
        assert!(!crate::tool_policy::ToolPolicy::allow_all().names(VIDEO_FRAMES));
    }

    /// Needs an `ffmpeg` with the test sources; the end-to-end test covers the one of the image.
    #[tokio::test]
    async fn frames_come_from_a_real_video() {
        let dir = tempfile::tempdir().unwrap();
        let (root, profile) = (dir.path().join("work"), dir.path().join("profile"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&profile).unwrap();
        let made = ffmpeg().ok().and_then(|_| {
            // Two seconds white, two seconds black, no sound.
            std::process::Command::new(FFMPEG.as_ref()?)
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=white:s=640x360:d=2",
                ])
                .args(["-f", "lavfi", "-i", "color=black:s=640x360:d=2"])
                .args(["-filter_complex", "concat=n=2", "-c:v", "mpeg4"])
                .arg(root.join("видео: 1.avi"))
                .status()
                .ok()
        });
        if !made.is_some_and(|status| status.success()) {
            eprintln!("skipped: no suitable ffmpeg");
            return;
        }
        let args = json!({"path": "видео: 1.avi", "times": [0, 1, 3, 99]}).to_string();
        let result = video_frames(&args, &root, Some(&profile)).await;
        assert_eq!(result["success"], true, "{result}");
        let frames = result["frames"].as_array().unwrap();
        assert_eq!(frames.len(), 2, "{result}");
        assert_eq!(
            (&frames[0]["until"], &frames[1]["until"]),
            (&json!(1.0), &json!(3.0))
        );
        assert_eq!(result["failed"][0]["time"], 99.0);
        let file = Path::new(frames[1]["path"].as_str().unwrap());
        assert!(file.starts_with(profile.canonical().unwrap().join("cache/images")));
        assert!(fs::read(file).unwrap().starts_with(b"\xff\xd8\xff"));

        let args = json!({"path": "видео: 1.avi", "times": [3], "out_dir": "кадры"}).to_string();
        let result = video_frames(&args, &root, Some(&profile)).await;
        let shown = result["frames"][0]["path"].as_str().unwrap();
        assert!(
            root.join(shown).is_file() && !Path::new(shown).is_absolute(),
            "{result}"
        );

        // A live recording does not tell its length.
        let live = std::process::Command::new(FFMPEG.as_ref().unwrap())
            .args(["-v", "error", "-i"])
            .arg(input_arg(&root.join("видео: 1.avi")))
            .args(["-c", "copy", "-live", "1", "-f", "matroska"])
            .arg(root.join("live.mkv"))
            .status();
        assert!(live.unwrap().success());
        let args = json!({"path": "live.mkv", "every": 1}).to_string();
        let result = video_frames(&args, &root, Some(&profile)).await;
        assert_eq!(
            result["frames"].as_array().map(Vec::len),
            Some(2),
            "{result}"
        );
        assert!(result["duration"].as_f64().unwrap() > 3.5, "{result}");

        fs::write(root.join("notes.mp4"), "just text").unwrap();
        for (path, reason) in [("notes.mp4", "not a readable"), ("../x.mp4", "workspace")] {
            let args = json!({"path": path}).to_string();
            let error = video_frames(&args, &root, Some(&profile)).await["error"].to_string();
            assert!(
                error.contains(reason) || error.contains("not found"),
                "{error}"
            );
        }
        let settings = SttSettings::default();
        let args = json!({"path": "видео: 1.avi"}).to_string();
        let result = transcribe(&args, &settings, &root, None).await;
        assert!(
            result["error"].to_string().contains("no sound track"),
            "{result}"
        );
    }
}
