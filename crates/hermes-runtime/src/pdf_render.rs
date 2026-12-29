//! Pages of a PDF as pictures, for `vision_analyze`: text drawn as outlines, drawings, diagrams.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

use hayro::hayro_interpret::font::GlyphRun;
use hayro::hayro_interpret::util::TransformExt;
use hayro::hayro_interpret::{
    interpret_page, BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image,
    ImageDrawProps, InterpreterCache, InterpreterSettings, SoftMask,
};
use hayro::hayro_syntax::page::Page;
use hayro::hayro_syntax::Pdf;
use hayro::kurbo::{Affine, BezPath, Rect, Shape};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::vello_cpu::{Pixmap, RasterizerSettings, RenderContext, Resources, TargetInit};
use hayro::{render_into, RenderCache, RenderSettings};

pub(crate) const DEFAULT_DPI: f64 = 200.0;
/// Four bytes a pixel; `vision_analyze` cuts regions out of pictures up to 64 MiB.
const MAX_PIXELS: f64 = 16_000_000.0;
const MAX_SIDE: f64 = 8_000.0;
const TIME_LIMIT: Duration = Duration::from_secs(45);

pub(crate) struct RenderedPage {
    pub page: usize,
    pub width: u32,
    pub height: u32,
    /// Lower than asked for on a large sheet.
    pub dpi: f64,
    pub png: Vec<u8>,
}

#[derive(Default)]
pub(crate) struct RenderedPages {
    pub pages: Vec<RenderedPage>,
    pub failed: Vec<usize>,
    /// Not reached within the time limit.
    pub left: Vec<usize>,
}

/// How many pixels a point becomes on a page of this size.
fn scale_for(width: f64, height: f64, dpi: f64) -> f64 {
    let wanted = dpi.clamp(36.0, 600.0) / 72.0;
    let by_area = (MAX_PIXELS / (width * height)).sqrt();
    wanted.min(by_area).min(MAX_SIDE / width.max(height))
}

pub(crate) fn page_count(data: &[u8]) -> Option<usize> {
    catch_unwind(|| Pdf::new(data.to_vec()).ok().map(|pdf| pdf.pages().len()))
        .ok()
        .flatten()
}

/// Draw the given pages (counted from 1), or the same part of each: left, top, right and bottom as
/// fractions of the page.
pub(crate) fn render_pages(
    data: &[u8],
    wanted: &[usize],
    dpi: f64,
    clip: Option<[f64; 4]>,
) -> RenderedPages {
    let started = Instant::now();
    let mut result = RenderedPages::default();
    for (at, &number) in wanted.iter().enumerate() {
        if started.elapsed() > TIME_LIMIT {
            result.left = wanted[at..].to_vec();
            break;
        }
        // The file may come from a stranger: a page that breaks the renderer is only skipped.
        match catch_unwind(AssertUnwindSafe(|| draw(data, number, dpi, clip))) {
            Ok(Some(page)) => result.pages.push(page),
            _ => result.failed.push(number),
        }
    }
    result
}

/// A part of a page in points, from the top left corner of the page as it is seen.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
}

impl Area {
    fn width(&self) -> f64 {
        self.x1 - self.x0
    }

    fn height(&self) -> f64 {
        self.y1 - self.y0
    }

    fn common(&self, other: &Self) -> Self {
        Self {
            x0: self.x0.max(other.x0),
            y0: self.y0.max(other.y0),
            x1: self.x1.min(other.x1),
            y1: self.y1.min(other.y1),
        }
    }

    /// Overlapping, or side by side without a gap, as parts of one cut picture are.
    fn touches(&self, other: &Self) -> bool {
        let common = self.common(other);
        common.width() > -1.0 && common.height() > -1.0
    }

    fn with(&self, other: &Self) -> Self {
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }
}

fn draw(data: &[u8], number: usize, dpi: f64, clip: Option<[f64; 4]>) -> Option<RenderedPage> {
    let pdf = Pdf::new(data.to_vec()).ok()?;
    let page = pdf.pages().get(number.checked_sub(1)?)?;
    let (width, height) = page.render_dimensions();
    let (width, height) = (f64::from(width), f64::from(height));
    let [x0, y0, x1, y1] = clip.unwrap_or([0.0, 0.0, 1.0, 1.0]);
    let area = Area {
        x0: x0 * width,
        y0: y0 * height,
        x1: x1 * width,
        y1: y1 * height,
    };
    draw_area(page, number, area, dpi)
}

/// A page as RGBA pixels: width, height and the rows from the top.
pub(crate) fn page_pixels(data: &[u8], number: usize, dpi: f64) -> Option<(usize, usize, Vec<u8>)> {
    catch_unwind(AssertUnwindSafe(|| {
        let pdf = Pdf::new(data.to_vec()).ok()?;
        let page = pdf.pages().get(number.checked_sub(1)?)?;
        let (width, height) = page.render_dimensions();
        let area = Area {
            x0: 0.0,
            y0: 0.0,
            x1: f64::from(width),
            y1: f64::from(height),
        };
        let (pixmap, _) = rasterize(page, area, dpi)?;
        let (width, height) = (pixmap.width().into(), pixmap.height().into());
        Some((width, height, pixmap.data_as_u8_slice().to_vec()))
    }))
    .ok()
    .flatten()
}

/// A whole page as RGBA pixels, and how many pixels a point has become.
pub(crate) fn whole_pixels(page: &Page<'_>, dpi: f64) -> Option<(usize, usize, Vec<u8>, f64)> {
    let (width, height) = page.render_dimensions();
    let area = Area {
        x0: 0.0,
        y0: 0.0,
        x1: f64::from(width),
        y1: f64::from(height),
    };
    let (pixmap, scale) = rasterize(page, area, dpi)?;
    let (width, height) = (pixmap.width().into(), pixmap.height().into());
    Some((width, height, pixmap.data_as_u8_slice().to_vec(), scale))
}

/// The widths and heights of the pages as they are seen, in points.
pub(crate) fn page_sizes(data: &[u8]) -> Option<Vec<(f64, f64)>> {
    catch_unwind(|| {
        let pdf = Pdf::new(data.to_vec()).ok()?;
        let size = |page: &Page<'_>| {
            let (width, height) = page.render_dimensions();
            (f64::from(width), f64::from(height))
        };
        Some(pdf.pages().iter().map(size).collect())
    })
    .ok()
    .flatten()
}

/// A part of a page, given in points, as RGBA pixels, and how many pixels a point has become.
pub(crate) fn part_pixels(
    data: &[u8],
    number: usize,
    [x0, y0, x1, y1]: [f64; 4],
    dpi: f64,
) -> Option<(usize, usize, Vec<u8>, f64)> {
    catch_unwind(AssertUnwindSafe(|| {
        let pdf = Pdf::new(data.to_vec()).ok()?;
        let page = pdf.pages().get(number.checked_sub(1)?)?;
        let (pixmap, scale) = rasterize(page, Area { x0, y0, x1, y1 }, dpi)?;
        let (width, height) = (pixmap.width().into(), pixmap.height().into());
        let pixels = pixmap.data_as_u8_slice().to_vec();
        Some((width, height, pixels, scale))
    }))
    .ok()
    .flatten()
}

fn draw_area(page: &Page<'_>, number: usize, area: Area, dpi: f64) -> Option<RenderedPage> {
    let (pixmap, scale) = rasterize(page, area, dpi)?;
    Some(RenderedPage {
        page: number,
        width: u32::from(pixmap.width()),
        height: u32::from(pixmap.height()),
        dpi: (scale * 72.0).round(),
        png: pixmap.into_png().ok()?,
    })
}

fn rasterize(page: &Page<'_>, area: Area, dpi: f64) -> Option<(Pixmap, f64)> {
    if !(area.width() >= 1.0 && area.height() >= 1.0) {
        return None;
    }
    let scale = scale_for(area.width(), area.height(), dpi);
    let pixels = |length: f64| (length * scale).round().max(1.0) as u16;
    let mut context = RenderContext::new(pixels(area.width()), pixels(area.height()));
    let transform = Affine::translate((-area.x0 * scale, -area.y0 * scale))
        * Affine::scale(scale)
        * page.initial_transform(true).to_kurbo();
    render_into(
        page,
        &RenderCache::new(),
        &InterpreterSettings::default(),
        &RenderSettings::default(),
        &mut context,
        transform,
    );
    context.flush();
    let mut pixmap = Pixmap::new(context.width(), context.height());
    context.render_with(
        &mut pixmap,
        &mut Resources::default(),
        RasterizerSettings {
            target_init: TargetInit::Clear(WHITE),
            ..Default::default()
        },
    );
    Some((pixmap, scale))
}

/// Smaller pictures are logos, icons and rules.
const MIN_FIGURE_POINTS: f64 = 72.0;

/// The pictures placed on the pages, one by one, cut out of the page as it is seen: upright, in
/// their real colors, with the labels drawn over them.
pub(crate) fn render_figures(data: &[u8], wanted: &[usize], limit: usize) -> RenderedPages {
    let started = Instant::now();
    let mut result = RenderedPages::default();
    for (at, &number) in wanted.iter().enumerate() {
        if started.elapsed() > TIME_LIMIT || result.pages.len() >= limit {
            result.left = wanted[at..].to_vec();
            break;
        }
        match catch_unwind(AssertUnwindSafe(|| figures(data, number))) {
            Ok(Some(found)) => result.pages.extend(found),
            _ => result.failed.push(number),
        }
    }
    // The page that did not fit whole is asked for again.
    if result.pages.len() > limit {
        let page = result.pages[limit].page;
        if result.pages[0].page != page {
            result.pages.retain(|figure| figure.page < page);
        } else {
            result.pages.truncate(limit);
        }
        if result.left.first() != Some(&page) {
            result.left.insert(0, page);
        }
    }
    result
}

fn figures(data: &[u8], number: usize) -> Option<Vec<RenderedPage>> {
    let pdf = Pdf::new(data.to_vec()).ok()?;
    let page = pdf.pages().get(number.checked_sub(1)?)?;
    let (width, height) = page.render_dimensions();
    let sheet = Area {
        x0: 0.0,
        y0: 0.0,
        x1: f64::from(width),
        y1: f64::from(height),
    };
    let mut finder = Finder {
        clips: vec![sheet],
        found: Vec::new(),
    };
    let cache = InterpreterCache::new();
    let mut context = Context::new(
        page.initial_transform(true).to_kurbo(),
        Rect::new(0.0, 0.0, sheet.x1, sheet.y1),
        &cache,
        page.xref(),
        InterpreterSettings::default(),
    );
    interpret_page(page, &mut context, &mut finder);

    let mut found = finder.found;
    let mut at = 0;
    while at < found.len() {
        let touching = (at + 1..found.len()).find(|&other| found[at].0.touches(&found[other].0));
        if let Some(other) = touching {
            let (area, dpi) = found.swap_remove(other);
            found[at] = (found[at].0.with(&area), found[at].1.max(dpi));
            at = 0;
        } else {
            at += 1;
        }
    }
    found.retain(|(area, _)| {
        area.width() >= MIN_FIGURE_POINTS && area.height() >= MIN_FIGURE_POINTS
    });
    found.sort_by(|(a, _), (b, _)| a.y0.total_cmp(&b.y0).then(a.x0.total_cmp(&b.x0)));
    let drawn = found.into_iter().filter_map(|(area, dpi)| {
        // Labels over a coarse picture are still drawn sharp.
        draw_area(page, number, area, dpi.clamp(150.0, 400.0))
    });
    Some(drawn.collect())
}

/// Notes where a page shows pictures and how fine they are.
struct Finder {
    clips: Vec<Area>,
    found: Vec<(Area, f64)>,
}

fn area_of(rect: Rect) -> Area {
    Area {
        x0: rect.min_x(),
        y0: rect.min_y(),
        x1: rect.max_x(),
        y1: rect.max_y(),
    }
}

impl<'a> Device<'a> for Finder {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'a>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }
    fn draw_glyph_run(&mut self, _: &GlyphRun<'_, 'a>, _: DrawProps<'a>, _: &DrawMode) {}
    fn pop_transparency_group(&mut self) {}

    fn push_clip_path(&mut self, clip: &ClipPath) {
        let area = area_of(clip.path.bounding_box());
        let area = self.clips.last().map_or(area, |last| area.common(last));
        self.clips.push(area);
    }

    fn pop_clip(&mut self) {
        if self.clips.len() > 1 {
            self.clips.pop();
        }
    }

    fn draw_image(&mut self, image: Image<'a, '_>, props: ImageDrawProps<'a>) {
        let (width, height) = (f64::from(image.width()), f64::from(image.height()));
        let whole = props
            .transform
            .transform_rect_bbox(Rect::new(0.0, 0.0, width, height));
        let area = area_of(whole);
        let area = self.clips.last().map_or(area, |clip| area.common(clip));
        if area.width() > 0.0 && area.height() > 0.0 {
            let [a, b, ..] = props.transform.as_coeffs();
            self.found.push((area, 72.0 / a.hypot(b).max(1e-6)));
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// One page per content stream, without fonts or pictures.
    pub(crate) fn vector_pdf(width: u32, height: u32, contents: &[&str]) -> Vec<u8> {
        let mut objects = vec!["<< /Type /Catalog /Pages 2 0 R >>".to_owned()];
        let kids: Vec<String> = (0..contents.len())
            .map(|i| format!("{} 0 R", 3 + i * 2))
            .collect();
        objects.push(format!(
            "<< /Type /Pages /Kids [{}] /Count {} >>",
            kids.join(" "),
            kids.len()
        ));
        for (i, content) in contents.iter().enumerate() {
            objects.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] /Contents {} 0 R >>",
                4 + i * 2
            ));
            objects.push(format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ));
        }
        let mut out = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (i, object) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
        }
        let xref = out.len();
        out.push_str(&format!(
            "xref\n0 {}\n0000000000 65535 f \n",
            objects.len() + 1
        ));
        for offset in offsets {
            out.push_str(&format!("{offset:010} 00000 n \n"));
        }
        out.push_str(&format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        ));
        out.into_bytes()
    }

    #[test]
    fn pages_are_drawn_and_large_sheets_stay_within_limits() {
        // The left half of the page is black.
        let data = vector_pdf(200, 100, &["0 0 100 100 re f", "0 0 1 1 re f"]);
        assert_eq!(page_count(&data), Some(2));
        let drawn = render_pages(&data, &[1, 9], 72.0, None);
        assert_eq!(drawn.failed, [9]);
        let page = &drawn.pages[0];
        assert_eq!((page.width, page.height, page.dpi), (200, 100, 72.0));
        let mut reader = png::Decoder::new(std::io::Cursor::new(&page.png))
            .read_info()
            .unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        let step = info.line_size / 200;
        let at = |x: usize| pixels[50 * info.line_size + x * step];
        assert_eq!((at(50), at(150)), (0, 255));

        // A0 in points.
        let scale = scale_for(2384.0, 3370.0, 600.0);
        assert!(2384.0 * scale * 3370.0 * scale <= MAX_PIXELS * 1.001);
        assert!(scale * 72.0 > 100.0, "{scale}");
        assert_eq!(page_count(b"%PDF-1.4 nothing"), None);
    }

    #[test]
    fn a_part_of_a_page_and_its_pictures_are_cut_out() {
        // A picture of 2x1 pixels (black, white) from an indexed palette, turned by 90 degrees,
        // a small one, and one made of two strips.
        let inline = |matrix: &str| {
            format!(
                "q {matrix} cm BI /W 2 /H 1 /BPC 8 /CS [/I /RGB 1 <000000FFFFFF>] /F /AHx ID 0001> EI Q"
            )
        };
        let content = [
            inline("0 100 -100 0 150 250"),
            inline("20 0 0 20 0 0"),
            inline("80 0 0 80 200 20"),
            inline("80 0 0 80 200 100"),
            "0 0 200 200 re f".to_owned(),
        ]
        .join("\n");
        let data = vector_pdf(300, 400, &[&content, "0 0 1 1 re f"]);
        let found = render_figures(&data, &[1, 2], 10);
        let sizes: Vec<_> = found
            .pages
            .iter()
            .map(|f| (f.page, f.width, f.height))
            .collect();
        assert_eq!(sizes, [(1, 208, 208), (1, 167, 333)], "{:?}", found.failed);
        assert!(found.left.is_empty());
        let (width, _, rgb) =
            crate::vision_tool::decode_image_to_rgb(&found.pages[0].png, "image/png").unwrap();
        let at = |x: u32, y: u32| rgb[((y * width + x) * 3) as usize];
        assert_eq!((at(100, 195), at(100, 12)), (0, 255));

        let few = render_figures(&data, &[1, 2], 1);
        assert_eq!((few.pages.len(), few.left), (1, vec![1, 2]));

        // The lower half is black up to two thirds of its width.
        let part = render_pages(&data, &[1], 72.0, Some([0.0, 0.5, 1.0, 1.0]));
        let part = &part.pages[0];
        assert_eq!((part.width, part.height), (300, 200));
    }
}
