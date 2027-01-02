//! Pictures as a provider takes them: upright, and not larger than it accepts.

use crate::pdf_extract::{encode_png_compressed, rotate_rgb_buffer};
use crate::providers::oauth::{base64_decode_flexible, base64_encode};
use crate::vision_tool::{decode_image_to_rgb, shrink};

/// The longest side of a picture sent to the model, unless `vision.max_side` says otherwise.
pub(crate) const MAX_SIDE: u32 = 2000;
/// 4.5 MB after base64; Anthropic takes 5 MB.
const MAX_BYTES: usize = 4_500_000 / 4 * 3;
const JPEG_QUALITY: u8 = 85;

pub(crate) struct Fitted {
    pub bytes: Vec<u8>,
    pub mime_type: &'static str,
    /// The size before and after.
    pub from: (u32, u32),
    pub to: (u32, u32),
}

impl Fitted {
    /// What the model has to know to name places in the original. `corner` is where a cut-out part
    /// begins in it.
    pub fn note(&self, corner: Option<(u32, u32)>) -> Option<String> {
        let ((width, height), (new_width, new_height)) = (self.from, self.to);
        if self.from == self.to {
            return None;
        }
        let factor = f64::from(width) / f64::from(new_width);
        let (what, add) = match corner {
            Some((x, y)) => ("This part", format!(", then add {x} to x and {y} to y")),
            None => ("The picture", String::new()),
        };
        Some(format!(
            "[{what} is {width}x{height} pixels, shown at {new_width}x{new_height}. Multiply coordinates by {factor:.2}{add} to get those of the original file.]"
        ))
    }
}

/// `None` when the picture can go as it is, or cannot be read here.
pub(crate) fn fit(bytes: &[u8], mime_type: &str, max_side: u32) -> Option<Fitted> {
    let jpeg = mime_type == "image/jpeg";
    if !jpeg && mime_type != "image/png" {
        return None;
    }
    let size = imagesize::blob_size(bytes).ok()?;
    let side = size.width.max(size.height);
    let turned = jpeg && jpeg_orientation(bytes) != 1;
    if side <= max_side as usize && bytes.len() <= MAX_BYTES && !turned {
        return None;
    }
    let (width, height, rgb) = decode_image_to_rgb(bytes, mime_type).ok()?;
    let mut side = f64::from(width.max(height).min(max_side));
    loop {
        let (new_width, new_height, pixels) = shrink(&rgb, width, height, side);
        // Letters stay sharp in a PNG; a photo is many times larger in it.
        let png = (!jpeg).then(|| {
            let row = new_width as usize * 3;
            encode_png_compressed(new_width, new_height, 8, 2, &pixels, row, MAX_BYTES)
        });
        let (bytes, mime_type) = match png.flatten().filter(|png| png.len() <= MAX_BYTES) {
            Some(png) => (png, "image/png"),
            None => (encode_jpeg(&pixels, new_width, new_height)?, "image/jpeg"),
        };
        if bytes.len() <= MAX_BYTES {
            return Some(Fitted {
                bytes,
                mime_type,
                from: (width, height),
                to: (new_width, new_height),
            });
        }
        side *= 0.75;
        if side < 1.0 {
            return None;
        }
    }
}

/// The same for a `data:` URL: the new URL, and a note if the size has changed.
pub(crate) fn fit_data_url(url: &str, max_side: u32) -> Option<(String, Option<String>)> {
    let (head, data) = url.strip_prefix("data:")?.split_once(";base64,")?;
    let bytes = base64_decode_flexible(data)?;
    let mime_type = crate::file_tools::detect_image_mime(&bytes).unwrap_or(head);
    let fitted = fit(&bytes, mime_type, max_side)?;
    let data = base64_encode(&fitted.bytes);
    let url = format!("data:{};base64,{data}", fitted.mime_type);
    Some((url, fitted.note(None)))
}

fn encode_jpeg(rgb: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (width, height) = (u16::try_from(width).ok()?, u16::try_from(height).ok()?);
    jpeg_encoder::Encoder::new(&mut out, JPEG_QUALITY)
        .encode(rgb, width, height, jpeg_encoder::ColorType::Rgb)
        .ok()?;
    Some(out)
}

/// The EXIF orientation of a JPEG file, 1 (upright) when it has none.
fn jpeg_orientation(bytes: &[u8]) -> u16 {
    read_orientation(bytes)
        .filter(|value| (1..=8).contains(value))
        .unwrap_or(1)
}

fn read_orientation(bytes: &[u8]) -> Option<u16> {
    let mut rest = bytes.strip_prefix(&[0xFF, 0xD8])?;
    loop {
        let &[0xFF, marker, high, low, ..] = rest else {
            return None;
        };
        // The picture itself begins: no more headers.
        if marker == 0xDA {
            return None;
        }
        let end = 2 + usize::from(u16::from_be_bytes([high, low]));
        let segment = rest.get(4..end)?;
        rest = &rest[end..];
        if let Some(tiff) = segment.strip_prefix(b"Exif\0\0").filter(|_| marker == 0xE1) {
            return tiff_orientation(tiff);
        }
    }
}

fn tiff_orientation(tiff: &[u8]) -> Option<u16> {
    let little = match tiff.get(..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let short = |at: usize| {
        let pair = tiff.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(if little {
            u16::from_le_bytes(pair)
        } else {
            u16::from_be_bytes(pair)
        })
    };
    let (first, second) = (usize::from(short(4)?), usize::from(short(6)?));
    let start = if little {
        second << 16 | first
    } else {
        first << 16 | second
    };
    let entries = usize::from(short(start)?);
    (0..entries)
        .map(|i| start + 2 + i * 12)
        .find(|&entry| short(entry) == Some(0x0112))
        .and_then(|entry| short(entry + 8))
}

/// Turn the pixels of a JPEG file the way its camera was held.
pub(crate) fn upright(
    file: &[u8],
    (width, height, mut rgb): (u32, u32, Vec<u8>),
) -> (u32, u32, Vec<u8>) {
    let orientation = jpeg_orientation(file);
    if matches!(orientation, 2 | 4 | 5 | 7) {
        for row in rgb.chunks_exact_mut(width as usize * 3) {
            let pixels = row.as_chunks_mut::<3>().0;
            pixels.reverse();
        }
    }
    let turn = match orientation {
        3 | 4 => 180,
        6 | 7 => 90,
        5 | 8 => 270,
        _ => return (width, height, rgb),
    };
    rotate_rgb_buffer(&rgb, width, height, turn)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
        let rgb: Vec<u8> = (0..height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .flat_map(|(x, y)| pixel(x, y))
            .collect();
        encode_png_compressed(width, height, 8, 2, &rgb, width as usize * 3, usize::MAX).unwrap()
    }

    /// A JPEG whose left half is black and right half white, with this orientation.
    fn photo(orientation: u8, little: bool) -> Vec<u8> {
        let rgb: Vec<u8> = (0..32 * 16)
            .flat_map(|i| [if i % 32 < 16 { 0u8 } else { 255 }; 3])
            .collect();
        let jpeg = encode_jpeg(&rgb, 32, 16).unwrap();
        let mut exif = b"Exif\0\0".to_vec();
        if little {
            exif.extend(b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0");
            exif.extend([orientation, 0, 0, 0]);
        } else {
            exif.extend(b"MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01");
            exif.extend([0, orientation, 0, 0]);
        }
        let mut file = vec![0xFF, 0xD8, 0xFF, 0xE1, 0, exif.len() as u8 + 2];
        file.extend(exif);
        file.extend(&jpeg[2..]);
        file
    }

    #[test]
    fn large_pictures_become_smaller_and_say_so() {
        let large = png(3000, 1500, |x, _| if x < 1500 { [0; 3] } else { [255; 3] });
        let fitted = fit(&large, "image/png", 2000).unwrap();
        assert_eq!((fitted.mime_type, fitted.to), ("image/png", (2000, 1000)));
        let (width, height, rgb) = decode_image_to_rgb(&fitted.bytes, "image/png").unwrap();
        assert_eq!((width, height, rgb[0], rgb[1999 * 3]), (2000, 1000, 0, 255));
        let note = fitted.note(None).unwrap();
        assert!(
            note.contains("3000x1500 pixels, shown at 2000x1000. Multiply coordinates by 1.50 to"),
            "{note}"
        );
        let note = fitted.note(Some((40, 50))).unwrap();
        assert!(
            note.contains("by 1.50, then add 40 to x and 50 to y"),
            "{note}"
        );
        assert!(fit(&fitted.bytes, fitted.mime_type, 2000).is_none());
        assert!(fit(&large, "image/png", 3000).is_none());
        assert!(fit(&large[..200], "image/png", 2000).is_none());
        assert!(fit(b"GIF89a", "image/gif", 1).is_none());
    }

    #[test]
    fn a_heavy_png_becomes_a_jpeg_of_the_same_size() {
        // Noise, which a PNG cannot pack.
        let noise = png(1200, 1200, |x, y| {
            let mut value = (y * 1200 + x).wrapping_mul(2_654_435_761);
            value ^= value >> 15;
            value.wrapping_mul(2_246_822_519).to_be_bytes()[..3]
                .try_into()
                .unwrap()
        });
        assert!(noise.len() > MAX_BYTES);
        let fitted = fit(&noise, "image/png", 2000).unwrap();
        assert_eq!((fitted.mime_type, fitted.to), ("image/jpeg", (1200, 1200)));
        assert!(fitted.bytes.len() <= MAX_BYTES);
        assert_eq!(fitted.note(None), None);
    }

    #[test]
    fn photos_are_turned_upright() {
        // Where the black half is after turning: (orientation, its size, a black and a white point).
        for (orientation, size, black, white) in [
            (2, (32, 16), (28, 8), (3, 8)),
            (3, (32, 16), (28, 8), (3, 8)),
            (4, (32, 16), (3, 8), (28, 8)),
            (5, (16, 32), (8, 3), (8, 28)),
            (6, (16, 32), (8, 3), (8, 28)),
            (7, (16, 32), (8, 28), (8, 3)),
            (8, (16, 32), (8, 28), (8, 3)),
        ] {
            for little in [true, false] {
                let fitted = fit(&photo(orientation, little), "image/jpeg", 2000).unwrap();
                assert_eq!(fitted.to, size, "{orientation}");
                assert_eq!(fitted.note(None), None);
                let (width, _, rgb) = decode_image_to_rgb(&fitted.bytes, "image/jpeg").unwrap();
                let at = |(x, y): (u32, u32)| rgb[((y * width + x) * 3) as usize];
                assert!(at(black) < 60 && at(white) > 200, "{orientation}");
                assert!(fit(&fitted.bytes, "image/jpeg", 2000).is_none());
            }
        }
        assert!(fit(&photo(1, true), "image/jpeg", 2000).is_none());
        assert_eq!(jpeg_orientation(&photo(6, true)[..30]), 1);
    }
}
