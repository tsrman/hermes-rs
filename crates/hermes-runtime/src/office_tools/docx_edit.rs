//! Changing the text of an existing `.docx`. Only the edited paragraphs are written anew; every
//! other byte of the document, and every other part of the archive, is copied as it is.
//!
//! The model sees a paragraph as text with numbered marks: `Отчёт за <1>2025</1> год<2/>`. A pair
//! is text with its own formatting or a link, a single mark is an object such as a picture or a
//! footnote. Marks may move in the new text, as words do in a translation.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Cursor;
use std::path::Path;

use serde_json::{json, Map, Value};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use super::{read_bounded_office_file, xml_escape};
use crate::doc_extract::{decode_xml_entities, parse_xml, ZipArchive};
use crate::excel_tools::{resolve_workspace_path, write_file_atomically};

const MAX_DEPTH: usize = 200;
const MAX_REPORTED: usize = 20;
/// Run properties that text converters and spell checkers scatter: no reason for a mark.
const MINOR_FORMATTING: [&str; 8] = [
    "lang",
    "noProof",
    "spacing",
    "w",
    "kern",
    "webHidden",
    "rtl",
    "cs",
];

// ── XML with positions ─────────────────────────────────────────────────────────────────────────

struct Node<'a> {
    name: &'a str,
    /// The whole element and what is between its tags, as positions in the part.
    outer: (usize, usize),
    inner: (usize, usize),
    children: Vec<Node<'a>>,
}

impl<'a> Node<'a> {
    fn local(&self) -> &'a str {
        self.name.rsplit(':').next().unwrap_or(self.name)
    }

    fn child(&self, local: &str) -> Option<&Node<'a>> {
        self.children.iter().find(|node| node.local() == local)
    }

    fn has(&self, local: &str) -> bool {
        self.children
            .iter()
            .any(|node| node.local() == local || node.has(local))
    }

    fn raw(&self, xml: &'a str) -> &'a str {
        &xml[self.outer.0..self.outer.1]
    }

    fn attr(&self, xml: &'a str, local: &str) -> Option<&'a str> {
        let tag = &xml[self.outer.0..self.inner.0];
        tag.match_indices(local).find_map(|(at, _)| {
            let before = tag[..at].chars().next_back()?;
            let rest = tag[at + local.len()..].trim_start().strip_prefix('=')?;
            let rest = rest.trim_start();
            let quote = rest.chars().next().filter(|c| matches!(c, '"' | '\''))?;
            (before == ':' || before.is_whitespace())
                .then(|| rest[1..].split(quote).next())
                .flatten()
        })
    }
}

/// The part has passed `parse_xml`, so it is well formed.
fn parse<'a>(xml: &'a str, part: &str) -> Result<Node<'a>, String> {
    let bad = || format!("Malformed XML in {part}");
    let mut stack: Vec<Node<'a>> = Vec::new();
    let mut pos = 0;
    while let Some(at) = xml[pos..].find('<').map(|at| pos + at) {
        let rest = &xml[at..];
        let special = [
            ("<!--", "-->"),
            ("<![CDATA[", "]]>"),
            ("<?", "?>"),
            ("<!", ">"),
        ];
        if let Some((_, end)) = special.iter().find(|(start, _)| rest.starts_with(start)) {
            pos = at + rest.find(end).ok_or_else(bad)? + end.len();
            continue;
        }
        let mut quote = None;
        let length = rest
            .char_indices()
            .find(|(_, c)| match quote {
                Some(open) => {
                    if *c == open {
                        quote = None;
                    }
                    false
                }
                None if matches!(c, '"' | '\'') => {
                    quote = Some(*c);
                    false
                }
                None => *c == '>',
            })
            .ok_or_else(bad)?
            .0
            + 1;
        pos = at + length;
        let done = if rest.starts_with("</") {
            let mut node = stack.pop().ok_or_else(bad)?;
            (node.inner.1, node.outer.1) = (at, pos);
            node
        } else {
            let tag = &rest[1..length - 1];
            let name = tag
                .split(|c: char| c.is_whitespace() || c == '/')
                .next()
                .unwrap_or(tag);
            let node = Node {
                name,
                outer: (at, pos),
                inner: (pos, pos),
                children: Vec::new(),
            };
            if !tag.ends_with('/') {
                if stack.len() >= MAX_DEPTH {
                    return Err(format!("{part} is nested too deeply"));
                }
                stack.push(node);
                continue;
            }
            node
        };
        match stack.last_mut() {
            Some(parent) => parent.children.push(done),
            None => return Ok(done),
        }
    }
    Err(bad())
}

// ── Paragraphs ─────────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
enum Item {
    /// A character and its group.
    Char(char, usize),
    Object(usize),
}

/// Text with one formatting inside one wrapper.
struct Group {
    key: String,
    properties: String,
    wrapper: usize,
}

struct Object<'n, 'a> {
    nodes: &'n [Node<'a>],
    /// The formatting of the run it was in; `None` when the nodes are whole children of a paragraph.
    run: Option<String>,
    wrapper: usize,
    /// Shown to the model as a mark; others stay where they are, or go to an end.
    shown: bool,
}

/// An element around runs, such as a link.
#[derive(Default)]
struct Wrapper {
    open: String,
    close: String,
    /// May be written twice when its text is split.
    repeats: bool,
}

struct Paragraph<'n, 'a> {
    xml: &'a str,
    node: &'n Node<'a>,
    items: Vec<Item>,
    groups: Vec<Group>,
    objects: Vec<Object<'n, 'a>>,
    wrappers: Vec<Wrapper>,
}

enum Mark {
    Group(usize),
    Object(usize),
}

impl<'n, 'a> Paragraph<'n, 'a> {
    fn new(xml: &'a str, node: &'n Node<'a>) -> Self {
        let mut paragraph = Self {
            xml,
            node,
            items: Vec::new(),
            groups: Vec::new(),
            objects: Vec::new(),
            wrappers: vec![Wrapper::default()],
        };
        paragraph.walk(&node.children, 0);
        paragraph.hide_edges();
        paragraph
    }

    fn object(&mut self, nodes: &'n [Node<'a>], run: Option<String>, wrapper: usize, shown: bool) {
        self.items.push(Item::Object(self.objects.len()));
        self.objects.push(Object {
            nodes,
            run,
            wrapper,
            shown,
        });
    }

    fn wrap(&mut self, outer: usize, open: &str, close: &str, repeats: bool) -> usize {
        let outer = &self.wrappers[outer];
        self.wrappers.push(Wrapper {
            open: format!("{}{open}", outer.open),
            close: format!("{close}{}", outer.close),
            repeats: repeats && (outer.repeats || outer.open.is_empty()),
        });
        self.wrappers.len() - 1
    }

    fn walk(&mut self, nodes: &'n [Node<'a>], wrapper: usize) {
        let xml = self.xml;
        let mut at = 0;
        while let Some(node) = nodes.get(at) {
            let one = &nodes[at..=at];
            at += 1;
            match node.local() {
                "pPr" | "proofErr" | "smartTagPr" | "customXmlPr" => {}
                "r" if node.child("fldChar").is_some() => {
                    at = self.field(nodes, at - 1, wrapper);
                }
                "r" if node.child("instrText").is_some() => self.object(one, None, wrapper, false),
                "r" => self.run(node, wrapper),
                "hyperlink" | "ins" | "moveTo" | "smartTag" | "customXml" | "dir" | "bdo" => {
                    let mut open = xml[node.outer.0..node.inner.0].to_owned();
                    for own in ["smartTagPr", "customXmlPr"] {
                        open.push_str(node.child(own).map_or("", |own| own.raw(xml)));
                    }
                    let close = &xml[node.inner.1..node.outer.1];
                    let inside = self.wrap(wrapper, &open, close, node.local() == "hyperlink");
                    self.walk(&node.children, inside);
                }
                "sdt" => {
                    if let Some(content) = node.child("sdtContent") {
                        let open = &xml[node.outer.0..content.inner.0];
                        let close = &xml[content.inner.1..node.outer.1];
                        let inside = self.wrap(wrapper, open, close, false);
                        self.walk(&content.children, inside);
                    } else {
                        self.object(one, None, wrapper, false);
                    }
                }
                name => {
                    let hidden = name.ends_with("Start")
                        || name.ends_with("End")
                        || matches!(name, "del" | "moveFrom");
                    self.object(one, None, wrapper, !hidden);
                }
            }
        }
    }

    /// A field made of several runs, from `nodes[start]`; returns the position after it.
    fn field(&mut self, nodes: &'n [Node<'a>], start: usize, wrapper: usize) -> usize {
        let xml = self.xml;
        let (mut depth, mut separate, mut end, mut code) = (0_i32, None, None, String::new());
        for (at, node) in nodes.iter().enumerate().skip(start) {
            for part in &node.children {
                match part.local() {
                    "instrText" if separate.is_none() => {
                        code.push_str(&xml[part.inner.0..part.inner.1]);
                    }
                    "fldChar" => match part.attr(xml, "fldCharType") {
                        Some("begin") => depth += 1,
                        Some("separate") if depth == 1 => separate = Some(at),
                        Some("end") => {
                            depth -= 1;
                            if depth <= 0 {
                                end = Some(at);
                            }
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
            if depth <= 0 {
                break;
            }
        }
        let begins = nodes[start]
            .child("fldChar")
            .and_then(|part| part.attr(xml, "fldCharType"))
            == Some("begin");
        let is_link = code
            .trim_start()
            .get(..9)
            .is_some_and(|word| word.eq_ignore_ascii_case("HYPERLINK"));
        match (separate, end) {
            (Some(separate), Some(end))
                if begins && is_link && start < separate && separate < end =>
            {
                let open = &xml[nodes[start].outer.0..nodes[separate].outer.1];
                let inside = self.wrap(wrapper, open, nodes[end].raw(xml), true);
                self.walk(&nodes[separate + 1..end], inside);
                end + 1
            }
            (_, Some(end)) if begins => {
                self.object(&nodes[start..=end], None, wrapper, true);
                end + 1
            }
            // A table of contents goes on in the next paragraphs: its text here is ordinary text.
            (Some(separate), None) if begins => {
                self.object(&nodes[start..=separate], None, wrapper, false);
                separate + 1
            }
            _ => {
                self.object(&nodes[start..=start], None, wrapper, false);
                start + 1
            }
        }
    }

    fn run(&mut self, run: &'n Node<'a>, wrapper: usize) {
        let xml = self.xml;
        let properties = run.child("rPr");
        let raw = properties.map_or("", |node| node.raw(xml));
        for (at, part) in run.children.iter().enumerate() {
            let text = match part.local() {
                "rPr" | "lastRenderedPageBreak" => continue,
                "t" => decode_xml_entities(&xml[part.inner.0..part.inner.1]),
                "tab" => "\t".to_owned(),
                "cr" => "\n".to_owned(),
                "br" if part
                    .attr(xml, "type")
                    .is_none_or(|kind| kind == "textWrapping") =>
                {
                    "\n".to_owned()
                }
                "noBreakHyphen" => "\u{2011}".to_owned(),
                "softHyphen" => "\u{ad}".to_owned(),
                name => {
                    let raw_part = part.raw(xml);
                    let hidden = matches!(
                        name,
                        "commentReference" | "annotationRef" | "footnoteRef" | "endnoteRef"
                    ) || part.has("anchor")
                        || raw_part.contains("position:absolute");
                    let nodes = &run.children[at..=at];
                    self.object(nodes, Some(raw.to_owned()), wrapper, !hidden);
                    continue;
                }
            };
            let group = self.group(properties, &text, wrapper);
            self.items
                .extend(text.chars().map(|c| Item::Char(c, group)));
        }
    }

    fn group(&mut self, properties: Option<&Node<'a>>, text: &str, wrapper: usize) -> usize {
        let key: String = properties
            .iter()
            .flat_map(|node| &node.children)
            .filter(|node| !MINOR_FORMATTING.contains(&node.local()))
            .map(|node| node.raw(self.xml))
            .collect();
        // The formatting of a space is not seen, unless it is underlined.
        if text.trim().is_empty() && !key.contains(":u ") {
            if let Some(Item::Char(_, last)) = self.items.last() {
                if self.groups[*last].wrapper == wrapper {
                    return *last;
                }
            }
        }
        let known = |group: &Group| group.wrapper == wrapper && group.key == key;
        self.groups.iter().position(known).unwrap_or_else(|| {
            self.groups.push(Group {
                key,
                properties: properties.map_or("", |node| node.raw(self.xml)).to_owned(),
                wrapper,
            });
            self.groups.len() - 1
        })
    }

    /// Objects before or after all the text need no mark: they stay at their end.
    fn hide_edges(&mut self) {
        let is_text = |item: &Item| matches!(item, Item::Char(c, _) if !c.is_whitespace());
        let first = self.items.iter().position(is_text).unwrap_or(0);
        let last = self.items.iter().rposition(is_text).unwrap_or(0);
        for (at, item) in self.items.iter().enumerate() {
            if let Item::Object(object) = item {
                self.objects[*object].shown &= first < at && at < last;
            }
        }
    }

    fn has_text(&self) -> bool {
        self.items
            .iter()
            .any(|item| matches!(item, Item::Char(c, _) if !c.is_whitespace()))
    }

    /// The group of most characters goes without a mark.
    fn base(&self) -> usize {
        let mut sizes = vec![0_usize; self.groups.len()];
        for item in &self.items {
            if let Item::Char(_, group) = item {
                sizes[*group] += 1;
            }
        }
        let largest = sizes.iter().copied().max().unwrap_or(0);
        sizes.iter().position(|size| *size == largest).unwrap_or(0)
    }

    /// The text with marks, and what each mark is.
    fn marked(&self) -> (String, BTreeMap<usize, Mark>) {
        let base = self.base();
        let mut marks: BTreeMap<usize, Mark> = BTreeMap::new();
        let mut numbers: HashMap<usize, usize> = HashMap::new();
        let (mut text, mut open) = (String::new(), None);
        let close = |text: &mut String, open: &mut Option<(usize, usize)>| {
            if let Some((_, number)) = open.take() {
                text.push_str(&format!("</{number}>"));
            }
        };
        for item in &self.items {
            match *item {
                Item::Char(c, group) => {
                    if open.map(|(group, _)| group) != (group != base).then_some(group) {
                        close(&mut text, &mut open);
                        if group != base {
                            let number = *numbers.entry(group).or_insert_with(|| {
                                marks.insert(marks.len() + 1, Mark::Group(group));
                                marks.len()
                            });
                            text.push_str(&format!("<{number}>"));
                            open = Some((group, number));
                        }
                    }
                    text.push(c);
                }
                Item::Object(object) if self.objects[object].shown => {
                    close(&mut text, &mut open);
                    marks.insert(marks.len() + 1, Mark::Object(object));
                    text.push_str(&format!("<{}/>", marks.len()));
                }
                Item::Object(_) => {}
            }
        }
        close(&mut text, &mut open);
        (text, marks)
    }

    fn describe(&self, mark: &Mark) -> String {
        match mark {
            Mark::Object(object) => {
                let raw: String = self.objects[*object]
                    .nodes
                    .iter()
                    .map(|node| node.raw(self.xml))
                    .collect();
                let kinds = [
                    ("footnoteReference", "footnote"),
                    ("endnoteReference", "footnote"),
                    ("oMath", "formula"),
                    ("drawing", "picture"),
                    ("pict", "picture"),
                    ("fldChar", "field"),
                    ("fldSimple", "field"),
                    ("w:type=\"page\"", "page break"),
                ];
                let kind = kinds.iter().find(|(sign, _)| raw.contains(sign));
                kind.map_or("object", |(_, kind)| kind).to_owned()
            }
            Mark::Group(group) => {
                let (group, base) = (&self.groups[*group], &self.groups[self.base()]);
                let mut kinds = Vec::new();
                if group.wrapper != base.wrapper {
                    let open = &self.wrappers[group.wrapper].open;
                    let link = open.contains("hyperlink") || open.contains("HYPERLINK");
                    kinds.push(if link { "link" } else { "inserted" });
                }
                for (sign, kind) in [
                    (":b/>", "bold"),
                    (":i/>", "italic"),
                    (":u ", "underlined"),
                    (":strike/>", "struck out"),
                    (":highlight ", "highlighted"),
                    ("\"superscript\"", "superscript"),
                    ("\"subscript\"", "subscript"),
                    (":color ", "colour"),
                    (":sz ", "size"),
                ] {
                    if group.key.contains(sign) && !base.key.contains(sign) {
                        kinds.push(kind);
                    }
                }
                if kinds.is_empty() {
                    kinds.push("other formatting");
                }
                kinds.join(", ")
            }
        }
    }

    /// New items from a text with marks, and which marks are missing from it.
    fn replaced(&self, new: &str) -> Result<(Vec<Item>, Vec<usize>), String> {
        let (old, marks) = self.marked();
        let base = self.base();
        let hidden_before = |at: usize| {
            self.items[..at]
                .iter()
                .all(|item| !matches!(item, Item::Char(c, _) if !c.is_whitespace()))
        };
        let (mut items, mut tail) = (Vec::new(), Vec::new());
        for (at, item) in self.items.iter().enumerate() {
            if let Item::Object(object) = item {
                if !self.objects[*object].shown {
                    let edge = if hidden_before(at) {
                        &mut items
                    } else {
                        &mut tail
                    };
                    edge.push(*item);
                }
            }
        }
        let mut open: Vec<usize> = Vec::new();
        let mut used = HashSet::new();
        let mut rest = new;
        while let Some(c) = rest.chars().next() {
            if let Some((length, number, kind)) = mark_at(rest) {
                let written = &rest[..length];
                match (marks.get(&number), kind) {
                    (Some(Mark::Object(object)), MarkKind::Open | MarkKind::Single) => {
                        if used.insert(number) {
                            items.push(Item::Object(*object));
                        }
                    }
                    (Some(Mark::Object(_)), MarkKind::Close) => {}
                    (Some(Mark::Group(_)), MarkKind::Open) => {
                        used.insert(number);
                        open.push(number);
                    }
                    (Some(Mark::Group(_)), MarkKind::Close) => {
                        if open.pop() != Some(number) {
                            return Err(format!("{written} closes a mark that is not open"));
                        }
                    }
                    (Some(Mark::Group(_)), MarkKind::Single) => {
                        return Err(format!("mark {number} needs text: <{number}>…</{number}>"));
                    }
                    (None, _) if old.contains(written) => {
                        items.extend(written.chars().map(|c| Item::Char(c, base)));
                    }
                    (None, _) => return Err(format!("the paragraph has no mark {written}")),
                }
                rest = &rest[length..];
                continue;
            }
            let group = match open.last().map(|number| &marks[number]) {
                Some(Mark::Group(group)) => *group,
                _ => base,
            };
            if c != '\r' {
                items.push(Item::Char(c, group));
            }
            rest = &rest[c.len_utf8()..];
        }
        if let Some(number) = open.last() {
            return Err(format!("mark <{number}> is not closed"));
        }
        let missing: Vec<usize> = marks
            .keys()
            .copied()
            .filter(|number| !used.contains(number))
            .collect();
        for number in &missing {
            // Nothing but text is ever lost.
            if let Mark::Object(object) = marks[number] {
                items.push(Item::Object(object));
            }
        }
        items.extend(tail);
        Ok((items, missing))
    }

    /// Replace `find` in place, also when its letters are formatted differently.
    fn substituted(&self, items: &[Item], find: &str, new: &str) -> (Vec<Item>, usize) {
        let find: Vec<char> = find.chars().collect();
        let mut out = Vec::with_capacity(items.len());
        let (mut at, mut count) = (0, 0);
        while at < items.len() {
            let (mut end, mut matched, mut kept) = (at, 0, Vec::new());
            while matched < find.len() {
                match items.get(end) {
                    Some(Item::Char(c, _)) if *c == find[matched] => matched += 1,
                    Some(Item::Object(object)) if matched > 0 && !self.objects[*object].shown => {
                        kept.push(items[end]);
                    }
                    _ => break,
                }
                end += 1;
            }
            match items[at] {
                Item::Char(_, group) if matched == find.len() => {
                    out.extend(new.chars().map(|c| Item::Char(c, group)));
                    out.extend(kept);
                    count += 1;
                    at = end;
                }
                item => {
                    out.push(item);
                    at += 1;
                }
            }
        }
        (out, count)
    }

    fn write(&self, items: &[Item], edits: &Edits) -> String {
        let xml = self.xml;
        let prefix = self.node.name.strip_suffix('p').unwrap_or("w:");
        let mut out = xml[self.node.outer.0..self.node.inner.0].to_owned();
        if let Some(properties) = self.node.child("pPr") {
            out.push_str(properties.raw(xml));
        }
        let mut wrapper = 0;
        let mut written = HashSet::new();
        let mut enter = |out: &mut String, wrapper: &mut usize, next: usize| {
            if *wrapper == next {
                return;
            }
            out.push_str(&self.wrappers[*wrapper].close);
            // The second half of a tracked insertion or a content control goes without it.
            let again = !written.insert(next) && !self.wrappers[next].repeats;
            *wrapper = if again { 0 } else { next };
            out.push_str(&self.wrappers[*wrapper].open);
        };
        let mut at = 0;
        while at < items.len() {
            match items[at] {
                Item::Object(object) => {
                    let object = &self.objects[object];
                    enter(&mut out, &mut wrapper, object.wrapper);
                    if let Some(properties) = &object.run {
                        out.push_str(&format!("<{prefix}r>{properties}"));
                    }
                    for node in object.nodes {
                        edits.write(xml, node, &mut out);
                    }
                    if object.run.is_some() {
                        out.push_str(&format!("</{prefix}r>"));
                    }
                    at += 1;
                }
                Item::Char(_, group) => {
                    let mut text = String::new();
                    while let Some(Item::Char(c, same)) = items.get(at) {
                        if *same != group {
                            break;
                        }
                        text.push(*c);
                        at += 1;
                    }
                    let group = &self.groups[group];
                    enter(&mut out, &mut wrapper, group.wrapper);
                    out.push_str(&format!("<{prefix}r>{}", group.properties));
                    for piece in text.split_inclusive(['\t', '\n']) {
                        let words = piece.trim_end_matches(['\t', '\n']);
                        if !words.is_empty() {
                            out.push_str(&format!(
                                "<{prefix}t xml:space=\"preserve\">{}</{prefix}t>",
                                xml_escape(words)
                            ));
                        }
                        if piece.ends_with('\t') {
                            out.push_str(&format!("<{prefix}tab/>"));
                        } else if piece.ends_with('\n') {
                            out.push_str(&format!("<{prefix}br/>"));
                        }
                    }
                    out.push_str(&format!("</{prefix}r>"));
                }
            }
        }
        enter(&mut out, &mut wrapper, 0);
        out.push_str(&xml[self.node.inner.1..self.node.outer.1]);
        out
    }
}

#[derive(Clone, Copy)]
enum MarkKind {
    Open,
    Close,
    Single,
}

/// `<12>`, `</12>` or `<12/>` at the start of a text.
fn mark_at(text: &str) -> Option<(usize, usize, MarkKind)> {
    let end = text.strip_prefix('<')?.find('>')? + 1;
    let inside = &text[1..end];
    let (digits, kind) = if let Some(digits) = inside.strip_prefix('/') {
        (digits, MarkKind::Close)
    } else if let Some(digits) = inside.strip_suffix('/') {
        (digits.trim_end(), MarkKind::Single)
    } else {
        (inside, MarkKind::Open)
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((end + 1, digits.parse().ok()?, kind))
}

// ── Parts and documents ────────────────────────────────────────────────────────────────────────

/// New items by the position of the paragraph.
#[derive(Default)]
struct Edits {
    items: HashMap<usize, Vec<Item>>,
}

impl Edits {
    /// Copy an element, with the edited paragraphs inside it.
    fn write(&self, xml: &str, node: &Node<'_>, out: &mut String) {
        if let Some(items) = self.items.get(&node.outer.0) {
            out.push_str(&Paragraph::new(xml, node).write(items, self));
            return;
        }
        let mut at = node.outer.0;
        for child in &node.children {
            out.push_str(&xml[at..child.outer.0]);
            self.write(xml, child, out);
            at = child.outer.1;
        }
        out.push_str(&xml[at..node.outer.1]);
    }
}

struct Found<'n, 'a> {
    node: &'n Node<'a>,
    place: &'static str,
    /// Older programs get a copy of a text box: these are the same paragraphs again.
    copies: Vec<&'n Node<'a>>,
}

fn paragraphs<'n, 'a>(
    node: &'n Node<'a>,
    name: &str,
    place: &'static str,
    found: &mut Vec<Found<'n, 'a>>,
) {
    let place = match node.local() {
        "tbl" => "table",
        "txbxContent" => "text box",
        _ => place,
    };
    if node.name == name {
        found.push(Found {
            node,
            place,
            copies: Vec::new(),
        });
    }
    if node.local() == "AlternateContent" {
        let first = found.len();
        let mut choices = node.children.iter();
        if let Some(choice) = choices.next() {
            paragraphs(choice, name, place, found);
        }
        for other in choices {
            let mut copies = Vec::new();
            paragraphs(other, name, place, &mut copies);
            if copies.len() == found.len() - first {
                for (one, copy) in found[first..].iter_mut().zip(copies) {
                    one.copies.push(copy.node);
                }
            }
        }
        return;
    }
    for child in &node.children {
        paragraphs(child, name, place, found);
    }
}

/// The parts with text, in the order of the numbers of their paragraphs.
fn text_parts(zip: &ZipArchive<'_>) -> Result<Vec<(String, &'static str, String)>, String> {
    let mut names: Vec<(String, &'static str)> = Vec::new();
    for (start, place) in [
        ("word/document", ""),
        ("word/header", "header"),
        ("word/footer", "footer"),
        ("word/footnotes", "footnote"),
        ("word/endnotes", "footnote"),
    ] {
        let mut of_kind: Vec<String> = zip
            .entry_names()
            .iter()
            .filter(|name| {
                name.strip_prefix(start)
                    .and_then(|rest| rest.strip_suffix(".xml"))
                    .is_some_and(|number| number.bytes().all(|b| b.is_ascii_digit()))
            })
            .cloned()
            .collect();
        of_kind.sort_by_key(|name| (name.len(), name.clone()));
        names.extend(of_kind.into_iter().map(|name| (name, place)));
    }
    if names.first().is_none_or(|(_, place)| !place.is_empty()) {
        return Err("not a Word document: word/document.xml is missing".to_owned());
    }
    names
        .into_iter()
        .map(|(name, place)| {
            let bytes = zip.read_entry(&name)?;
            parse_xml(&bytes, &name)?;
            let xml = String::from_utf8(bytes).map_err(|_| format!("{name} is not UTF-8"))?;
            Ok((name, place, xml))
        })
        .collect()
}

/// The numbered paragraphs of a document, for `docx_read(..., segments=True)`.
pub(super) fn segments(zip: &ZipArchive<'_>, limit: usize) -> Result<Map<String, Value>, String> {
    let (mut listed, mut id) = (Vec::new(), 0_usize);
    for (name, place, xml) in &text_parts(zip)? {
        let root = parse(xml, name)?;
        for (paragraph, found) in numbered(xml, &root, place) {
            if listed.len() < limit {
                let (text, marks) = paragraph.marked();
                let mut segment = json!({"id": id, "text": text});
                if !found.place.is_empty() {
                    segment["where"] = json!(found.place);
                }
                let style = found
                    .node
                    .child("pPr")
                    .and_then(|node| node.child("pStyle"));
                if let Some(style) = style.and_then(|node| node.attr(xml, "val")) {
                    segment["style"] = json!(style);
                }
                if !marks.is_empty() {
                    let marks = marks.iter();
                    segment["marks"] = marks
                        .map(|(number, mark)| (number.to_string(), json!(paragraph.describe(mark))))
                        .collect::<Map<_, _>>()
                        .into();
                }
                listed.push(segment);
            }
            id += 1;
        }
    }
    let mut result = Map::new();
    result.insert("truncated".into(), json!(id > listed.len()));
    result.insert("segment_count".into(), json!(id));
    result.insert("segments".into(), json!(listed));
    result.insert(
        "hint".into(),
        json!(
            "This is all text, headers and footnotes included. Put new texts back with \
             docx_edit(path, out_path, replace={id: text}); there is no need to look at the XML."
        ),
    );
    if let Some(note) = not_covered(zip) {
        result.insert("note".into(), json!(note));
    }
    Ok(result)
}

fn numbered<'n, 'a>(
    xml: &'a str,
    root: &'n Node<'a>,
    place: &'static str,
) -> Vec<(Paragraph<'n, 'a>, Found<'n, 'a>)> {
    let prefix = root.name.strip_suffix(root.local()).unwrap_or_default();
    let mut found = Vec::new();
    paragraphs(root, &format!("{prefix}p"), place, &mut found);
    found
        .into_iter()
        .map(|found| (Paragraph::new(xml, found.node), found))
        .filter(|(paragraph, _)| paragraph.has_text())
        .collect()
}

fn not_covered(zip: &ZipArchive<'_>) -> Option<&'static str> {
    let has = |start: &str| zip.entry_names().iter().any(|name| name.starts_with(start));
    (has("word/charts/") || has("word/diagrams/"))
        .then_some("the text inside charts and diagrams is not listed and cannot be changed")
}

/// Change text in a `.docx` and keep everything else.
///
/// Arguments:
/// - `path`: the document; `out_path`: where the result goes (may be the same file)
/// - `replace`: `{id: text}` with the numbers and marks of `docx_read(path, segments=True)`
/// - `find_replace`: `{find: replacement}` or `[{"find", "replace"}]`, for the other paragraphs
pub(crate) fn docx_edit(workspace_root: &Path, profile: Option<&Path>, args: &Value) -> Value {
    let done = docx_edit_inner(workspace_root, profile, args);
    crate::excel_tools::with_status(done.unwrap_or_else(|error| json!({"error": error})))
}

fn docx_edit_inner(root: &Path, profile: Option<&Path>, args: &Value) -> Result<Value, String> {
    let source = args["path"].as_str().ok_or("docx_edit requires 'path'")?;
    let target = args["out_path"]
        .as_str()
        .ok_or("docx_edit requires 'out_path', the name of the new document")?;
    let mut replace = replacements(&args["replace"])?;
    let find = searches(&args["find_replace"])?;
    if replace.is_empty() && find.is_empty() {
        return Err("docx_edit requires 'replace' or 'find_replace'".to_owned());
    }
    let resolved = resolve_workspace_path(root, profile, source, true)?;
    let out = resolve_workspace_path(root, profile, target, false)?;
    let data = read_bounded_office_file(&resolved, "docx")?;
    let zip = ZipArchive::from_bytes(&data, "DOCX")?;

    let (mut id, mut problems, mut warnings) = (0_usize, Vec::new(), Vec::new());
    let mut untouched = Vec::new();
    let mut hits = vec![0_usize; find.len()];
    let (mut changed, mut parts) = (0_usize, HashMap::new());
    for (name, place, xml) in &text_parts(&zip)? {
        let tree = parse(xml, name)?;
        let mut edits = Edits::default();
        for (paragraph, found) in numbered(xml, &tree, place) {
            let new = if let Some(text) = replace.remove(&id) {
                match paragraph.replaced(&text) {
                    Ok((items, missing)) => {
                        if !missing.is_empty() {
                            warnings.push(format!(
                                "segment {id}: without mark {missing:?}: text formatting or a link is \
                                 lost, an object was put at the end"
                            ));
                        }
                        Some((items, Some(text)))
                    }
                    Err(error) => {
                        problems.push(format!("segment {id}: {error}"));
                        None
                    }
                }
            } else {
                let mut items = paragraph.items.clone();
                let mut any = false;
                for ((find, new), hits) in find.iter().zip(&mut hits) {
                    let (next, count) = paragraph.substituted(&items, find, new);
                    (items, any, *hits) = (next, any || count > 0, *hits + count);
                }
                any.then_some((items, None))
            };
            if let Some((items, text)) = new {
                for node in found.copies {
                    let copy = Paragraph::new(xml, node);
                    let items = match &text {
                        // The copy may be formatted differently: then it goes without marks.
                        Some(text) => copy
                            .replaced(text)
                            .or_else(|_| copy.replaced(&without_marks(text)))
                            .map(|(items, _)| items),
                        None => Ok(find.iter().fold(copy.items.clone(), |items, (find, new)| {
                            copy.substituted(&items, find, new).0
                        })),
                    };
                    if let Ok(items) = items {
                        edits.items.insert(node.outer.0, items);
                    }
                }
                edits.items.insert(found.node.outer.0, items);
                changed += 1;
            } else {
                untouched.push(id);
            }
            id += 1;
        }
        if !edits.items.is_empty() {
            let mut out = xml[..tree.outer.0].to_owned();
            edits.write(xml, &tree, &mut out);
            out.push_str(&xml[tree.outer.1..]);
            parse_xml(out.as_bytes(), name)?;
            parts.insert(name.clone(), out);
        }
    }
    let mut unknown: Vec<usize> = replace.into_keys().collect();
    unknown.sort_unstable();
    problems.extend(unknown.iter().map(|id| format!("there is no segment {id}")));
    if !problems.is_empty() {
        let more = problems.len().saturating_sub(MAX_REPORTED);
        problems.truncate(MAX_REPORTED);
        let more = if more > 0 {
            format!("; and {more} more")
        } else {
            String::new()
        };
        return Err(format!(
            "nothing was written: {}{more}",
            problems.join("; ")
        ));
    }
    save(&data, &parts, &out)?;

    let mut result = json!({
        "path": target, "segments_changed": changed, "segments_unchanged": untouched.len(),
        "hint": "Everything else is a copy of the original: only the new text needs a check.",
    });
    if !untouched.is_empty() && find.is_empty() {
        untouched.truncate(100);
        result["unchanged_ids"] = json!(untouched);
    }
    let absent: Vec<&str> = find
        .iter()
        .zip(&hits)
        .filter(|(_, hits)| **hits == 0)
        .map(|((find, _), _)| find.as_str())
        .collect();
    if !find.is_empty() {
        result["replacements"] = json!(hits.iter().sum::<usize>());
    }
    if !absent.is_empty() {
        result["not_found"] = json!(absent);
    }
    if !warnings.is_empty() {
        warnings.truncate(MAX_REPORTED);
        result["warnings"] = json!(warnings);
    }
    if let Some(note) = not_covered(&zip) {
        result["note"] = json!(note);
    }
    Ok(result)
}

fn without_marks(text: &str) -> String {
    let (mut out, mut rest) = (String::new(), text);
    while let Some(c) = rest.chars().next() {
        let length = mark_at(rest).map_or_else(
            || {
                out.push(c);
                c.len_utf8()
            },
            |(length, ..)| length,
        );
        rest = &rest[length..];
    }
    out
}

fn replacements(value: &Value) -> Result<HashMap<usize, String>, String> {
    let bad = "'replace' must be {id: text} with the ids of docx_read(path, segments=True)";
    let pair = |id: Option<usize>, text: &Value| Some((id?, text.as_str()?.to_owned()));
    let pairs: Option<HashMap<_, _>> = match value {
        Value::Null => return Ok(HashMap::new()),
        Value::Object(map) => map
            .iter()
            .map(|(id, text)| pair(id.trim().parse().ok(), text))
            .collect(),
        Value::Array(list) => list
            .iter()
            .map(|item| {
                let id = item["id"].as_u64().and_then(|id| usize::try_from(id).ok());
                pair(id, &item["text"])
            })
            .collect(),
        _ => None,
    };
    pairs.ok_or_else(|| bad.to_owned())
}

fn searches(value: &Value) -> Result<Vec<(String, String)>, String> {
    let bad = "'find_replace' must be {find: replacement}, and nothing to find may be empty";
    let pair = |find: &str, new: &Value| {
        let new = new.as_str()?;
        (!find.is_empty()).then(|| (find.to_owned(), new.to_owned()))
    };
    let pairs: Option<Vec<_>> = match value {
        Value::Null => return Ok(Vec::new()),
        Value::Object(map) => map.iter().map(|(find, new)| pair(find, new)).collect(),
        Value::Array(list) => list
            .iter()
            .map(|item| pair(item["find"].as_str()?, &item["replace"]))
            .collect(),
        _ => None,
    };
    pairs.ok_or_else(|| bad.to_owned())
}

/// Copy the archive with some parts replaced; the others are not even unpacked.
fn save(data: &[u8], parts: &HashMap<String, String>, out: &Path) -> Result<(), String> {
    use std::io::Write as _;
    let failed = |error: zip::result::ZipError| format!("cannot write the document: {error}");
    let mut old = zip::ZipArchive::new(Cursor::new(data)).map_err(failed)?;
    write_file_atomically(out, |file| {
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for at in 0..old.len() {
            let entry = old.by_index_raw(at).map_err(failed)?;
            let name = entry.name().map_err(failed)?.into_owned();
            if let Some(xml) = parts.get(&name) {
                writer.start_file(name, options).map_err(failed)?;
                writer
                    .write_all(xml.as_bytes())
                    .map_err(|error| format!("cannot write the document: {error}"))?;
            } else {
                writer.raw_copy_file(entry).map_err(failed)?;
            }
        }
        writer.finish().map_err(failed)?;
        Ok(())
    })
}
