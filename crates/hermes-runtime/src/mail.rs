//! `mail_read`: letters saved as Outlook `.msg` or as `.eml`, with their attachments.

use std::collections::{BTreeSet, HashMap};
use std::io::{Cursor, Read};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;

use encoding_rs::Encoding;
use mail_parser::decoders::html::html_to_text;
use mail_parser::{AddressList, DateTime, MessageParser, MessageRef};
use serde_json::{json, Map, Value};

use crate::excel_tools::{resolve_workspace_path, with_status, write_file_atomically};

const MAX_FILE_BYTES: u64 = 200 * 1024 * 1024;
const MAX_BODY_CHARS: usize = 200_000;
/// A letter attached to a letter attached to a letter.
const MAX_DEPTH: usize = 5;
const MAX_ATTACHMENTS: usize = 500;

#[derive(Default)]
struct Letter {
    subject: String,
    from: String,
    to: Vec<String>,
    cc: Vec<String>,
    bcc: Vec<String>,
    date: String,
    body: String,
    attachments: Vec<Attachment>,
    letters: Vec<Letter>,
}

struct Attachment {
    name: String,
    mime: String,
    /// A picture shown inside the text.
    inline: bool,
    data: Vec<u8>,
}

pub(crate) fn mail_read(root: &Path, profile: Option<&Path>, args: &Value) -> Value {
    with_status(read(root, profile, args).unwrap_or_else(|error| json!({"error": error})))
}

fn read(root: &Path, profile: Option<&Path>, args: &Value) -> Result<Value, String> {
    let raw = args["path"].as_str().ok_or("path is required")?;
    let path = resolve_workspace_path(root, profile, raw, true)?;
    let size = std::fs::metadata(&path)
        .map_err(|e| format!("failed inspecting {raw}: {e}"))?
        .len();
    if size > MAX_FILE_BYTES {
        return Err(format!(
            "the letter is too large ({size} bytes, the limit is {MAX_FILE_BYTES})"
        ));
    }
    let data = std::fs::read(&path).map_err(|e| format!("failed reading {raw}: {e}"))?;
    let letter = parse(&data)?;
    let folder = args["save_dir"]
        .as_str()
        .map(str::trim)
        .filter(|dir| !dir.is_empty());
    let mut saver = match folder {
        Some(dir) => Some(Saver {
            shown: dir.trim_end_matches(['/', '\\']).to_owned(),
            folder: resolve_workspace_path(root, profile, dir, false)?,
            taken: BTreeSet::new(),
        }),
        None => None,
    };
    let mut value = letter.describe(&mut saver)?;
    value["path"] = json!(raw);
    Ok(value)
}

/// The letter as text, for `read_file`.
pub(crate) fn letter_text(data: &[u8], shown_path: &str) -> Result<String, String> {
    let letter = parse(data)?;
    let mut lines = Vec::new();
    letter.write(&mut lines, "");
    if letter.has_attachments() {
        lines.push(format!(
            "\n[Attachments are saved by `mail_read({shown_path:?}, save_dir='attachments')` of hermes_tools in execute_code.]"
        ));
    }
    Ok(lines.join("\n") + "\n")
}

fn parse(data: &[u8]) -> Result<Letter, String> {
    let damaged = |_| Err("the letter is damaged".to_owned());
    catch_unwind(AssertUnwindSafe(|| {
        if data.starts_with(&[0xD0, 0xCF, 0x11, 0xE0]) {
            let mut file = cfb::CompoundFile::open(Cursor::new(data))
                .map_err(|e| format!("cannot read the Outlook letter: {e}"))?;
            if !file.exists("/__properties_version1.0") {
                return Err("this is an Office file, but not an Outlook letter".to_owned());
            }
            Ok(outlook(&mut file, "", 32, 0))
        } else {
            let message = MessageParser::default()
                .parse(data)
                .filter(|m| m.from().is_some() || m.subject().is_some() || m.date().is_some())
                .ok_or("this is not a letter: it has no sender, subject or date")?;
            Ok(internet(message.root(), 0))
        }
    }))
    .unwrap_or_else(damaged)
}

impl Letter {
    fn has_attachments(&self) -> bool {
        !self.attachments.is_empty() || self.letters.iter().any(Self::has_attachments)
    }

    fn describe(&self, saver: &mut Option<Saver>) -> Result<Value, String> {
        let mut out = Map::new();
        out.insert("subject".into(), json!(self.subject));
        out.insert("from".into(), json!(self.from));
        out.insert("to".into(), json!(self.to));
        for (name, people) in [("cc", &self.cc), ("bcc", &self.bcc)] {
            if !people.is_empty() {
                out.insert(name.into(), json!(people));
            }
        }
        out.insert("date".into(), json!(self.date));
        let body: String = self.body.chars().take(MAX_BODY_CHARS).collect();
        if body.len() < self.body.len() {
            out.insert("body_truncated".into(), json!(true));
        }
        out.insert("body".into(), json!(body));
        let mut attachments = Vec::new();
        for attachment in &self.attachments {
            let mut item = json!({"name": attachment.name, "bytes": attachment.data.len()});
            if !attachment.mime.is_empty() {
                item["mime_type"] = json!(attachment.mime);
            }
            if attachment.inline {
                item["inline"] = json!(true);
            }
            if let Some(saver) = saver {
                item["path"] = json!(saver.save(attachment)?);
            }
            attachments.push(item);
        }
        out.insert("attachments".into(), json!(attachments));
        if !self.letters.is_empty() {
            let letters: Result<Vec<_>, _> =
                self.letters.iter().map(|l| l.describe(saver)).collect();
            out.insert("attached_letters".into(), json!(letters?));
        }
        Ok(Value::Object(out))
    }

    fn write(&self, lines: &mut Vec<String>, indent: &str) {
        let (to, cc) = (self.to.join("; "), self.cc.join("; "));
        for (name, value) in [
            ("From", &self.from),
            ("To", &to),
            ("Cc", &cc),
            ("Date", &self.date),
            ("Subject", &self.subject),
        ] {
            if !value.is_empty() {
                lines.push(format!("{indent}{name}: {value}"));
            }
        }
        if !self.attachments.is_empty() {
            let names: Vec<String> = self
                .attachments
                .iter()
                .map(|a| format!("{} ({} bytes)", a.name, a.data.len()))
                .collect();
            lines.push(format!("{indent}Attachments: {}", names.join("; ")));
        }
        lines.push(String::new());
        lines.extend(self.body.lines().map(|line| format!("{indent}{line}")));
        for letter in &self.letters {
            lines.push(format!("\n{indent}--- Attached letter ---"));
            letter.write(lines, &format!("{indent}  "));
        }
    }
}

struct Saver {
    shown: String,
    folder: std::path::PathBuf,
    taken: BTreeSet<String>,
}

impl Saver {
    fn save(&mut self, attachment: &Attachment) -> Result<String, String> {
        let name = file_name(&attachment.name);
        let (stem, ending) = match name.rsplit_once('.') {
            Some((stem, ending)) if !stem.is_empty() => (stem, format!(".{ending}")),
            _ => (name.as_str(), String::new()),
        };
        // Letters with several "image001.png" are usual, and so is a folder used before.
        let mut free = name.clone();
        let mut number = 1;
        while self.taken.contains(&free.to_lowercase())
            || std::fs::read(self.folder.join(&free)).is_ok_and(|old| old != attachment.data)
        {
            number += 1;
            free = format!("{stem} ({number}){ending}");
        }
        self.taken.insert(free.to_lowercase());
        std::fs::create_dir_all(&self.folder)
            .map_err(|e| format!("cannot create {}: {e}", self.shown))?;
        write_file_atomically(&self.folder.join(&free), |file| {
            std::io::Write::write_all(file, &attachment.data).map_err(|e| e.to_string())
        })?;
        Ok(format!("{}/{free}", self.shown))
    }
}

/// The name comes from a stranger: no folders, no hidden files, nothing Windows refuses.
fn file_name(raw: &str) -> String {
    let last = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let clean: String = last
        .chars()
        .map(|c| match c {
            ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let clean = clean.trim().trim_start_matches('.').trim_end_matches('.');
    let (stem, ending) = match clean.rsplit_once('.') {
        Some((stem, ending)) if ending.chars().count() <= 10 => (stem, format!(".{ending}")),
        _ => (clean, String::new()),
    };
    let stem: String = stem.chars().take(100).collect();
    if stem.is_empty() {
        format!("attachment{ending}")
    } else {
        format!("{stem}{ending}")
    }
}

fn person(name: &str, address: &str) -> String {
    let (name, address) = (name.trim(), address.trim());
    match (name.is_empty(), address.is_empty()) {
        (_, true) => name.to_owned(),
        (true, _) => address.to_owned(),
        _ if name.eq_ignore_ascii_case(address) => address.to_owned(),
        _ => format!("{name} <{address}>"),
    }
}

fn tidy(body: &str) -> String {
    let mut out = String::new();
    let mut empty = 0;
    for line in body.lines() {
        let line = line.trim_end_matches(|c: char| c.is_whitespace() || c == '\0');
        empty = if line.is_empty() { empty + 1 } else { 0 };
        if empty < 3 {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.trim_matches('\n').to_owned()
}

// ── .eml ──────────────────────────────────────────────────────────────────────────────────────

fn people(list: Option<AddressList<'_>>) -> Vec<String> {
    list.map_or_else(Vec::new, |list| {
        list.mailboxes()
            .map(|a| person(a.name().unwrap_or(""), a.address().unwrap_or("")))
            .collect()
    })
}

fn internet(message: MessageRef<'_>, depth: usize) -> Letter {
    let texts: Vec<_> = message.text_bodies().collect();
    let mut letter = Letter {
        subject: message.subject().unwrap_or("").to_owned(),
        from: people(message.from()).join("; "),
        to: people(message.to()),
        cc: people(message.cc()),
        bcc: people(message.bcc()),
        date: message.date().map(|d| d.to_rfc3339()).unwrap_or_default(),
        body: tidy(&texts.join("\n")),
        ..Letter::default()
    };
    for part in message.attachments().take(MAX_ATTACHMENTS) {
        if let Some(inner) = part.nested() {
            if depth < MAX_DEPTH {
                letter.letters.push(internet(inner, depth + 1));
            }
            continue;
        }
        let mime = part.content_type().map_or(String::new(), |kind| {
            let kinds = [Some(kind.ctype()), kind.subtype()];
            kinds.into_iter().flatten().collect::<Vec<_>>().join("/")
        });
        let attached = part
            .content_disposition()
            .is_some_and(|d| d.is_attachment());
        letter.attachments.push(Attachment {
            name: part.attachment_name().unwrap_or("attachment").to_owned(),
            mime,
            inline: part.content_id().is_some() && !attached,
            data: part.decoded().into_owned(),
        });
    }
    letter
}

// ── Outlook .msg ──────────────────────────────────────────────────────────────────────────────

type Compound<'a> = cfb::CompoundFile<Cursor<&'a [u8]>>;

/// The properties of a letter, a recipient or an attachment: a storage of the file.
struct Properties {
    folder: String,
    /// Numbers and times are kept in one table, texts in streams of their own.
    fixed: HashMap<u32, [u8; 8]>,
    encoding: &'static Encoding,
}

fn stream(file: &mut Compound<'_>, path: &str) -> Option<Vec<u8>> {
    let mut data = Vec::new();
    file.open_stream(path).ok()?.read_to_end(&mut data).ok()?;
    Some(data)
}

impl Properties {
    fn read(
        file: &mut Compound<'_>,
        folder: &str,
        header: usize,
        encoding: &'static Encoding,
    ) -> Self {
        let table = stream(file, &format!("{folder}/__properties_version1.0")).unwrap_or_default();
        let fixed = table
            .get(header..)
            .unwrap_or_default()
            .as_chunks::<16>()
            .0
            .iter()
            .map(|entry| {
                let tag = u32::from_le_bytes(entry[..4].try_into().unwrap_or_default());
                (tag, entry[8..].try_into().unwrap_or_default())
            })
            .collect();
        Self {
            folder: folder.to_owned(),
            fixed,
            encoding,
        }
    }

    fn number(&self, id: u32) -> Option<u32> {
        let value = self.fixed.get(&((id << 16) | 3))?;
        Some(u32::from_le_bytes(value[..4].try_into().ok()?))
    }

    fn is_set(&self, id: u32) -> bool {
        self.fixed
            .get(&((id << 16) | 0xB))
            .is_some_and(|value| value[0] != 0)
    }

    fn time(&self, id: u32) -> Option<String> {
        let ticks = u64::from_le_bytes(*self.fixed.get(&((id << 16) | 0x40))?);
        let seconds = i64::try_from(ticks / 10_000_000).ok()? - 11_644_473_600;
        (seconds > 0).then(|| DateTime::from_timestamp(seconds).to_rfc3339())
    }

    fn bytes(&self, file: &mut Compound<'_>, id: u32) -> Option<Vec<u8>> {
        stream(file, &format!("{}/__substg1.0_{id:04X}0102", self.folder))
    }

    fn text(&self, file: &mut Compound<'_>, id: u32) -> Option<String> {
        let path = format!("{}/__substg1.0_{id:04X}", self.folder);
        let text = if let Some(data) = stream(file, &format!("{path}001F")) {
            encoding_rs::UTF_16LE.decode(&data).0.into_owned()
        } else {
            let data = stream(file, &format!("{path}001E"))?;
            self.encoding.decode(&data).0.into_owned()
        };
        let text = text.trim_end_matches('\0').to_owned();
        (!text.trim().is_empty()).then_some(text)
    }

    /// The first of the properties that is there.
    fn any(&self, file: &mut Compound<'_>, ids: &[u32]) -> String {
        ids.iter()
            .find_map(|&id| self.text(file, id))
            .unwrap_or_default()
    }

    /// An address; inside a company it may be a directory name that says nothing to a reader.
    fn address(&self, file: &mut Compound<'_>, ids: &[u32]) -> String {
        ids.iter()
            .filter_map(|&id| self.text(file, id))
            .find(|address| address.contains('@'))
            .unwrap_or_default()
    }
}

fn windows_encoding(page: u32) -> Option<&'static Encoding> {
    let label = match page {
        874 | 1250..=1258 => format!("windows-{page}"),
        932 => "shift_jis".to_owned(),
        936 | 54936 => "gb18030".to_owned(),
        949 => "euc-kr".to_owned(),
        950 => "big5".to_owned(),
        20866 => "koi8-r".to_owned(),
        21866 => "koi8-u".to_owned(),
        28591..=28606 => format!("iso-8859-{}", page - 28590),
        65001 => "utf-8".to_owned(),
        _ => return None,
    };
    Encoding::for_label(label.as_bytes())
}

fn storages(file: &Compound<'_>, folder: &str, start: &str) -> Vec<String> {
    let parent = if folder.is_empty() { "/" } else { folder };
    let Ok(entries) = file.read_storage(parent) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter(|entry| entry.is_storage() && entry.name().starts_with(start))
        .map(|entry| format!("{folder}/{}", entry.name()))
        .collect();
    names.sort();
    names
}

fn outlook(file: &mut Compound<'_>, folder: &str, header: usize, depth: usize) -> Letter {
    let mut own = Properties::read(file, folder, header, encoding_rs::WINDOWS_1252);
    if let Some(encoding) = [0x3FFD, 0x3FDE]
        .iter()
        .find_map(|&id| windows_encoding(own.number(id)?))
    {
        own.encoding = encoding;
    }
    let sender = own.any(file, &[0x0C1A, 0x0042]);
    let address = own.address(file, &[0x5D01, 0x5D02, 0x0C1F, 0x0065]);
    let mut letter = Letter {
        subject: own.any(file, &[0x0037, 0x0E1D]),
        from: person(&sender, &address),
        date: [0x0039, 0x0E06]
            .iter()
            .find_map(|&id| own.time(id))
            .unwrap_or_default(),
        body: tidy(&outlook_body(file, &own)),
        ..Letter::default()
    };
    for path in storages(file, folder, "__recip_version1.0_") {
        let recipient = Properties::read(file, &path, 8, own.encoding);
        let name = recipient.any(file, &[0x3001, 0x5FF6]);
        let address = recipient.address(file, &[0x39FE, 0x3003]);
        let person = person(&name, &address);
        match recipient.number(0x0C15) {
            Some(2) => letter.cc.push(person),
            Some(3) => letter.bcc.push(person),
            _ => letter.to.push(person),
        }
    }
    for path in storages(file, folder, "__attach_version1.0_")
        .into_iter()
        .take(MAX_ATTACHMENTS)
    {
        let properties = Properties::read(file, &path, 8, own.encoding);
        let inner = format!("{path}/__substg1.0_3701000D");
        if file.exists(format!("{inner}/__properties_version1.0")) {
            if depth < MAX_DEPTH {
                letter.letters.push(outlook(file, &inner, 24, depth + 1));
            }
            continue;
        }
        let mut name = properties.any(file, &[0x3707, 0x3704, 0x3001]);
        if name.is_empty() {
            name = "attachment".to_owned();
        }
        letter.attachments.push(Attachment {
            name,
            mime: properties.any(file, &[0x370E]),
            inline: properties.is_set(0x7FFE) || properties.text(file, 0x3712).is_some(),
            data: properties.bytes(file, 0x3701).unwrap_or_default(),
        });
    }
    letter
}

/// The encoding that an HTML text names itself.
fn named_encoding(html: &[u8]) -> Option<&'static Encoding> {
    let start = String::from_utf8_lossy(&html[..html.len().min(2048)]).to_lowercase();
    let (_, after) = start.split_once("charset=")?;
    let label = after.trim_start_matches(['"', '\'']);
    let end = label.find(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')?;
    Encoding::for_label(&label.as_bytes()[..end])
}

/// Plain text, or what can be made of the formatted one.
fn outlook_body(file: &mut Compound<'_>, own: &Properties) -> String {
    if let Some(text) = own.text(file, 0x1000) {
        return text;
    }
    let html = own.text(file, 0x1013).or_else(|| {
        let data = own.bytes(file, 0x1013)?;
        let encoding = own
            .number(0x3FDE)
            .and_then(windows_encoding)
            .or_else(|| named_encoding(&data))
            .or_else(|| std::str::from_utf8(&data).ok().map(|_| encoding_rs::UTF_8))
            .unwrap_or(own.encoding);
        Some(encoding.decode(&data).0.into_owned())
    });
    if let Some(html) = html {
        return html_to_text(&html);
    }
    own.bytes(file, 0x1009)
        .and_then(|data| unpack_rtf(&data))
        .map(|rtf| rtf_text(&rtf))
        .unwrap_or_default()
}

/// What every packed text may refer to from its start.
const RTF_START: &[u8] = b"{\\rtf1\\ansi\\mac\\deff0\\deftab720{\\fonttbl;}{\\f0\\fnil \\froman \\fswiss \\fmodern \\fscript \\fdecor MS Sans SerifSymbolArialTimes New RomanCourier{\\colortbl\\red0\\green0\\blue0\r\n\\par \\pard\\plain\\f0\\fs20\\b\\i\\u\\tab\\tx";

/// [MS-OXRTFCP]: a window of 4096 bytes, eight items after each byte of flags.
fn unpack_rtf(data: &[u8]) -> Option<Vec<u8>> {
    let kind = data.get(8..12)?;
    let packed = data.get(16..)?;
    if kind == b"MELA" {
        return Some(packed.to_vec());
    }
    if kind != b"LZFu" {
        return None;
    }
    let mut window = [b' '; 4096];
    window[..RTF_START.len()].copy_from_slice(RTF_START);
    let mut at = RTF_START.len();
    let mut out = Vec::new();
    let mut bytes = packed.iter().copied();
    'all: while let Some(flags) = bytes.next() {
        for bit in 0..8 {
            if flags & (1 << bit) == 0 {
                let Some(byte) = bytes.next() else { break 'all };
                out.push(byte);
                window[at] = byte;
                at = (at + 1) % 4096;
                continue;
            }
            let (Some(high), Some(low)) = (bytes.next(), bytes.next()) else {
                break 'all;
            };
            let pair = usize::from(high) << 8 | usize::from(low);
            let from = pair >> 4;
            if from == at {
                break 'all;
            }
            for step in 0..(pair & 15) + 2 {
                let byte = window[(from + step) % 4096];
                out.push(byte);
                window[at] = byte;
                at = (at + 1) % 4096;
            }
        }
        if out.len() as u64 > MAX_FILE_BYTES {
            return None;
        }
    }
    Some(out)
}

/// The words of an RTF text without its formatting.
fn rtf_text(rtf: &[u8]) -> String {
    let mut encoding = encoding_rs::WINDOWS_1252;
    let mut out = String::new();
    let mut raw: Vec<u8> = Vec::new();
    // For each open group: is it left out, how many characters stand in for a Unicode one.
    let mut groups = vec![(false, 1usize)];
    let mut skip = 0;
    let mut at = 0;
    while at < rtf.len() {
        let (hidden, stand_ins) = groups.last().copied().unwrap_or((false, 1));
        let byte = rtf[at];
        at += 1;
        let is_letter = byte == b'\\' && rtf.get(at) == Some(&b'\'');
        if !is_letter && !raw.is_empty() {
            out.push_str(&encoding.decode(&raw).0);
            raw.clear();
        }
        match byte {
            b'{' => groups.push((hidden, stand_ins)),
            b'}' => {
                if groups.len() > 1 {
                    groups.pop();
                }
            }
            b'\r' | b'\n' => {}
            b'\\' if is_letter => {
                let hex = rtf.get(at + 1..at + 3).unwrap_or_default();
                at += 3;
                let code = std::str::from_utf8(hex)
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok());
                if skip > 0 {
                    skip -= 1;
                } else if let Some(code) = code.filter(|_| !hidden) {
                    raw.push(code);
                }
            }
            b'\\' => {
                let start = at;
                while rtf.get(at).is_some_and(u8::is_ascii_alphabetic) {
                    at += 1;
                }
                if at == start {
                    let sign = rtf.get(at).copied().unwrap_or(b' ');
                    at += 1;
                    match sign {
                        b'*' => {
                            if let Some(group) = groups.last_mut() {
                                group.0 = true;
                            }
                        }
                        b'~' if !hidden => out.push(' '),
                        b'\\' | b'{' | b'}' if !hidden => out.push(char::from(sign)),
                        _ => {}
                    }
                    continue;
                }
                let word = &rtf[start..at];
                let digits = at;
                if rtf.get(at) == Some(&b'-') {
                    at += 1;
                }
                while rtf.get(at).is_some_and(u8::is_ascii_digit) {
                    at += 1;
                }
                let number: Option<i32> = std::str::from_utf8(&rtf[digits..at])
                    .ok()
                    .and_then(|n| n.parse().ok());
                if rtf.get(at) == Some(&b' ') {
                    at += 1;
                }
                match (word, number) {
                    (b"fonttbl" | b"colortbl" | b"stylesheet" | b"info" | b"pict", _) => {
                        if let Some(group) = groups.last_mut() {
                            group.0 = true;
                        }
                    }
                    (b"ansicpg", Some(page)) => {
                        let page = u32::try_from(page).ok().and_then(windows_encoding);
                        encoding = page.unwrap_or(encoding);
                    }
                    (b"uc", Some(count)) => {
                        if let Some(group) = groups.last_mut() {
                            group.1 = usize::try_from(count).unwrap_or(1).min(16);
                        }
                    }
                    (b"par" | b"line" | b"row", _) if !hidden => out.push('\n'),
                    (b"tab" | b"cell", _) if !hidden => out.push('\t'),
                    (b"u", Some(code)) => {
                        if !hidden {
                            let unit = (code & 0xFFFF) as u16;
                            out.push(char::from_u32(u32::from(unit)).unwrap_or('\u{FFFD}'));
                        }
                        skip = stand_ins;
                    }
                    _ => {}
                }
            }
            _ if skip > 0 => skip -= 1,
            _ if hidden => {}
            _ => out.push(char::from(byte)),
        }
    }
    out.push_str(&encoding.decode(&raw).0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    type Saved = cfb::CompoundFile<Cursor<Vec<u8>>>;

    fn put(file: &mut Saved, path: &str, data: &[u8]) {
        file.create_stream(path).unwrap().write_all(data).unwrap();
    }

    fn unicode(file: &mut Saved, folder: &str, id: u32, text: &str) {
        let data: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        put(file, &format!("{folder}/__substg1.0_{id:04X}001F"), &data);
    }

    fn table(file: &mut Saved, folder: &str, header: usize, values: &[(u32, u64)]) {
        let mut data = vec![0; header];
        for (tag, value) in values {
            data.extend(tag.to_le_bytes());
            data.extend(6u32.to_le_bytes());
            data.extend(value.to_le_bytes());
        }
        put(file, &format!("{folder}/__properties_version1.0"), &data);
    }

    /// 2026-12-25 10:00:00 UTC.
    const TIME: u64 = (1_798_192_800 + 11_644_473_600) * 10_000_000;

    fn outlook_letter() -> Vec<u8> {
        let mut file = cfb::CompoundFile::create(Cursor::new(Vec::new())).unwrap();
        table(
            &mut file,
            "",
            32,
            &[(0x0039_0040, TIME), (0x3FFD_0003, 1251)],
        );
        unicode(&mut file, "", 0x0037, "Договор № 5");
        // An older Outlook writes in the code page of its computer.
        let name = encoding_rs::WINDOWS_1251.encode("Иван Петров").0;
        put(&mut file, "/__substg1.0_0C1A001E", &name);
        unicode(&mut file, "", 0x0C1F, "/O=FIRM/CN=IVAN");
        unicode(&mut file, "", 0x5D01, "ivan@example.com");
        unicode(&mut file, "", 0x1000, "Добрый день!\r\nСм. вложение.\r\n\0");
        for (n, kind, name) in [(0, 1, "Анна"), (1, 2, "Олег")] {
            let path = format!("/__recip_version1.0_#0000000{n}");
            file.create_storage(&path).unwrap();
            table(&mut file, &path, 8, &[(0x0C15_0003, kind)]);
            unicode(&mut file, &path, 0x3001, name);
            unicode(&mut file, &path, 0x39FE, &format!("{n}@example.com"));
        }
        for (n, name) in [(0, "../Счёт.pdf"), (1, "Счёт.pdf")] {
            let path = format!("/__attach_version1.0_#0000000{n}");
            file.create_storage(&path).unwrap();
            table(&mut file, &path, 8, &[(0x3705_0003, 1)]);
            unicode(&mut file, &path, 0x3707, name);
            put(&mut file, &format!("{path}/__substg1.0_37010102"), &[n; 3]);
        }
        let path = "/__attach_version1.0_#00000002";
        file.create_storage(path).unwrap();
        table(&mut file, path, 8, &[(0x3705_0003, 5)]);
        let inner = format!("{path}/__substg1.0_3701000D");
        file.create_storage(&inner).unwrap();
        table(&mut file, &inner, 24, &[]);
        unicode(&mut file, &inner, 0x0037, "Старое письмо");
        let html = "<p>Текст <b>письма</b></p>".as_bytes();
        put(&mut file, &format!("{inner}/__substg1.0_10130102"), html);
        file.flush().unwrap();
        file.into_inner().into_inner()
    }

    fn run(name: &str, data: &[u8], args: Value) -> (tempfile::TempDir, Value) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(name), data).unwrap();
        let mut args = args;
        args["path"] = json!(name);
        let value = mail_read(dir.path(), None, &args);
        (dir, value)
    }

    #[test]
    fn outlook_letters_are_read_with_their_attachments() {
        let data = outlook_letter();
        let (dir, letter) = run("a.msg", &data, json!({"save_dir": "att/"}));
        assert_eq!(letter["status"], "ok", "{letter}");
        assert_eq!(letter["subject"], "Договор № 5");
        assert_eq!(letter["from"], "Иван Петров <ivan@example.com>");
        assert_eq!(letter["to"], json!(["Анна <0@example.com>"]));
        assert_eq!(letter["cc"], json!(["Олег <1@example.com>"]));
        assert_eq!(letter["date"], "2026-12-25T10:00:00Z");
        assert_eq!(letter["body"], "Добрый день!\nСм. вложение.");
        assert_eq!(letter["attachments"][0]["path"], "att/Счёт.pdf");
        assert_eq!(letter["attachments"][1]["path"], "att/Счёт (2).pdf");
        let saved = std::fs::read(dir.path().join("att/Счёт (2).pdf")).unwrap();
        assert_eq!(saved, [1; 3]);
        assert_eq!(letter["attached_letters"][0]["subject"], "Старое письмо");
        let text = letter_text(&data, "a.msg").unwrap();
        assert!(text.contains("Subject: Договор № 5"), "{text}");
        assert!(text.contains("  Текст письма"), "{text}");
        assert!(text.contains("mail_read(\"a.msg\", save_dir="), "{text}");
        // Nothing is written unless asked for.
        let (dir, letter) = run("a.msg", &data, json!({}));
        assert!(letter["attachments"][0].get("path").is_none());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn internet_letters_are_decoded() {
        let mut data = b"From: =?koi8-r?B?6dfBzg==?= <ivan@example.com>\r\n\
            To: a@example.com, B <b@example.com>\r\n\
            Date: Fri, 25 Dec 2026 17:00:00 +0700\r\n\
            Subject: =?utf-8?B?0J/RgNC40LLQtdGC?=\r\nMIME-Version: 1.0\r\n\
            Content-Type: multipart/mixed; boundary=X\r\n\r\n\
            --X\r\nContent-Type: text/plain; charset=windows-1251\r\n\
            Content-Transfer-Encoding: 8bit\r\n\r\n"
            .to_vec();
        data.extend_from_slice(&encoding_rs::WINDOWS_1251.encode("Текст письма").0);
        data.extend_from_slice(
            b"\r\n--X\r\nContent-Type: application/pdf; name=\"..\\..\\x.pdf\"\r\n\
            Content-Disposition: attachment\r\nContent-Transfer-Encoding: base64\r\n\r\nJVBERg==\r\n\
            --X\r\nContent-Type: message/rfc822\r\n\r\nSubject: Inner\r\n\r\nold\r\n--X--\r\n",
        );
        let (dir, letter) = run("a.eml", &data, json!({"save_dir": "."}));
        assert_eq!(letter["from"], "Иван <ivan@example.com>", "{letter}");
        assert_eq!(letter["to"], json!(["a@example.com", "B <b@example.com>"]));
        assert_eq!(letter["subject"], "Привет");
        assert_eq!(letter["date"], "2026-12-25T17:00:00+07:00");
        assert_eq!(letter["body"], "Текст письма");
        assert_eq!(letter["attachments"][0]["mime_type"], "application/pdf");
        assert_eq!(std::fs::read(dir.path().join("x.pdf")).unwrap(), b"%PDF");
        assert_eq!(letter["attached_letters"][0]["subject"], "Inner");
    }

    #[test]
    fn packed_rtf_is_the_last_resort() {
        assert_eq!(RTF_START.len(), 207);
        // The example of [MS-OXRTFCP] 3.1.
        let packed = [
            0x2d, 0x00, 0x00, 0x00, 0x2b, 0x00, 0x00, 0x00, 0x4c, 0x5a, 0x46, 0x75, 0xf1, 0xc5,
            0xc7, 0xa7, 0x03, 0x00, 0x0a, 0x00, 0x72, 0x63, 0x70, 0x67, 0x31, 0x32, 0x35, 0x42,
            0x32, 0x0a, 0xf3, 0x20, 0x68, 0x65, 0x6c, 0x09, 0x00, 0x20, 0x62, 0x77, 0x05, 0xb0,
            0x6c, 0x64, 0x7d, 0x0a, 0x80, 0x0f, 0xa0,
        ];
        let rtf = unpack_rtf(&packed).unwrap();
        assert_eq!(rtf, b"{\\rtf1\\ansi\\ansicpg1252\\pard hello world}\r\n");
        assert_eq!(rtf_text(&rtf), "hello world");
        let russian = b"{\\rtf1\\ansicpg1251{\\fonttbl{\\f0 Arial;}}{\\*\\generator X;}\\uc1 \\'cf\\'f0\\u1080?\\b  \\{a\\}\\par b}";
        assert_eq!(rtf_text(russian), "При {a}\nb");
    }

    #[test]
    fn other_files_are_refused() {
        for data in [&b"just text\n\nmore"[..], b"\xD0\xCF\x11\xE0 damaged", b""] {
            let (_dir, value) = run("a.msg", data, json!({}));
            assert_eq!(value["status"], "error", "{value}");
        }
        assert_eq!(file_name("C:\\x\\..\\.bash:rc"), "bash_rc");
        assert_eq!(file_name("../.."), "attachment");
    }
}
