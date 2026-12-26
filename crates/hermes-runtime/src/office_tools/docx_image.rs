//! Pictures for `docx_write`: reading, sizing, and the DrawingML that shows them.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use super::{read_bounded_office_file, xml_escape};
use crate::doc_extract::MAX_DOCUMENT_BYTES;
use crate::excel_tools::resolve_workspace_path;

const EMU_PER_PIXEL: f64 = 9_525.0; // 96 dpi
const EMU_PER_CM: f64 = 360_000.0;
/// The text area of the A4 page that `docx_write` makes, less some height for a caption.
const MAX_WIDTH_EMU: f64 = 5_731_510.0;
const MAX_HEIGHT_EMU: f64 = 7_900_000.0;
/// Without a requested width, a tall screenshot of a phone must not fill the page.
const DEFAULT_HEIGHT_EMU: f64 = 12.0 * EMU_PER_CM;

struct Picture {
    source: PathBuf,
    extension: &'static str,
    width: u32,
    height: u32,
    data: Vec<u8>,
}

/// The pictures of one document; a file that is used twice is stored once.
#[derive(Default)]
pub(super) struct Pictures {
    stored: Vec<Picture>,
    shown: usize,
    bytes: u64,
}

impl Pictures {
    pub(super) fn shown(&self) -> usize {
        self.shown
    }

    /// Read `path` and return the `<w:r>` that shows it.
    pub(super) fn run_xml(
        &mut self,
        workspace_root: &Path,
        profile: Option<&Path>,
        path: &str,
        alt: &str,
        width_cm: Option<f64>,
    ) -> Result<String, String> {
        let index = self
            .store(workspace_root, profile, path)
            .map_err(|err| format!("image '{path}': {err}"))?;
        let picture = &self.stored[index];
        let (cx, cy) = display_size(picture.width, picture.height, width_cm);
        self.shown += 1;
        let (id, rel, alt) = (self.shown, index + 1, xml_escape(alt));
        Ok(format!(
            r#"<w:r><w:drawing><wp:inline distT="0" distB="0" distL="0" distR="0"><wp:extent cx="{cx}" cy="{cy}"/><wp:docPr id="{id}" name="Picture {id}" descr="{alt}"/><wp:cNvGraphicFramePr><a:graphicFrameLocks xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" noChangeAspect="1"/></wp:cNvGraphicFramePr><a:graphic xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:pic xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:nvPicPr><pic:cNvPr id="{id}" name="Picture {id}"/><pic:cNvPicPr/></pic:nvPicPr><pic:blipFill><a:blip r:embed="rIdImage{rel}"/><a:stretch><a:fillRect/></a:stretch></pic:blipFill><pic:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="{cx}" cy="{cy}"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></pic:spPr></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r>"#
        ))
    }

    fn store(
        &mut self,
        workspace_root: &Path,
        profile: Option<&Path>,
        path: &str,
    ) -> Result<usize, String> {
        let source = resolve_image_path(workspace_root, profile, path)?;
        if let Some(index) = self.stored.iter().position(|p| p.source == source) {
            return Ok(index);
        }
        let data = read_bounded_office_file(&source, "image")?;
        self.bytes += data.len() as u64;
        // `docx_read` refuses larger documents.
        if self.bytes > MAX_DOCUMENT_BYTES {
            return Err(format!(
                "the pictures of one document may take {} MB at most; use smaller or fewer pictures",
                MAX_DOCUMENT_BYTES / (1024 * 1024)
            ));
        }
        let (extension, width, height) = inspect(&data)?;
        self.stored.push(Picture {
            source,
            extension,
            width,
            height,
            data,
        });
        Ok(self.stored.len() - 1)
    }

    pub(super) fn relationships_xml(&self) -> String {
        let mut out = String::new();
        for (index, picture) in self.stored.iter().enumerate() {
            let (n, ext) = (index + 1, picture.extension);
            let _ = writeln!(
                out,
                r#"  <Relationship Id="rIdImage{n}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/image{n}.{ext}"/>"#
            );
        }
        out
    }

    pub(super) fn content_types_xml(&self) -> String {
        let mut out = String::new();
        for ext in ["png", "jpeg", "gif"] {
            if self.stored.iter().any(|p| p.extension == ext) {
                let _ = writeln!(
                    out,
                    r#"  <Default Extension="{ext}" ContentType="image/{ext}"/>"#
                );
            }
        }
        out
    }

    pub(super) fn into_entries(self) -> impl Iterator<Item = (String, Vec<u8>)> {
        self.stored.into_iter().enumerate().map(|(index, picture)| {
            let name = format!("word/media/image{}.{}", index + 1, picture.extension);
            (name, picture.data)
        })
    }
}

/// A workspace file, or one that `pdf_extract_images` left in the profile's image cache.
pub(crate) fn resolve_image_path(
    workspace_root: &Path,
    profile: Option<&Path>,
    path: &str,
) -> Result<PathBuf, String> {
    resolve_workspace_path(workspace_root, profile, path, true).or_else(|err| {
        let cached = fs::canonicalize(path.trim()).ok().filter(|file| {
            profile
                .and_then(|p| fs::canonicalize(p.join("cache").join("images")).ok())
                .is_some_and(|cache| file.starts_with(cache))
        });
        cached.ok_or(err)
    })
}

/// Natural size at 96 dpi or the requested width, always within the page and in proportion.
/// Small pictures are not enlarged unless a width asks for it.
fn display_size(width: u32, height: u32, width_cm: Option<f64>) -> (u64, u64) {
    let (width, height) = (f64::from(width), f64::from(height));
    let (wanted, max_height) = match width_cm.filter(|cm| cm.is_finite() && *cm > 0.0) {
        Some(cm) => (cm * EMU_PER_CM, MAX_HEIGHT_EMU),
        None => (width * EMU_PER_PIXEL, DEFAULT_HEIGHT_EMU),
    };
    let scale = (wanted / width)
        .min(MAX_WIDTH_EMU / width)
        .min(max_height / height);
    let emu = |side: f64| (side * scale).round().max(1.0) as u64;
    (emu(width), emu(height))
}

/// The format by content, not by name, and the size in pixels.
fn inspect(data: &[u8]) -> Result<(&'static str, u32, u32), String> {
    let (extension, size) = if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        let side = |at: usize| Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?));
        ("png", side(16).zip(side(20)))
    } else if data.starts_with(b"\xff\xd8\xff") {
        ("jpeg", jpeg_size(data))
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        let side = |at: usize| Some(u16::from_le_bytes(data.get(at..at + 2)?.try_into().ok()?));
        (
            "gif",
            side(6).zip(side(8)).map(|(w, h)| (w.into(), h.into())),
        )
    } else {
        return Err("not a PNG, JPEG or GIF picture; Word needs one of these formats".to_owned());
    };
    match size {
        Some((width, height)) if width > 0 && height > 0 => Ok((extension, width, height)),
        _ => Err(format!("the {extension} picture is damaged")),
    }
}

fn jpeg_size(data: &[u8]) -> Option<(u32, u32)> {
    let mut at = 2;
    loop {
        if *data.get(at)? != 0xff {
            return None;
        }
        let marker = *data.get(at + 1)?;
        match marker {
            0xff => at += 1, // fill byte
            0x01 | 0xd0..=0xd7 => at += 2,
            0xd9 | 0xda => return None, // picture data before any frame header
            _ => {
                let word = |at: usize| {
                    let pair = data.get(at..at + 2)?;
                    Some(u32::from(u16::from_be_bytes(pair.try_into().ok()?)))
                };
                if matches!(marker, 0xc0..=0xcf) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
                    return word(at + 7).zip(word(at + 5));
                }
                at += 2 + word(at + 2)? as usize;
            }
        }
    }
}
