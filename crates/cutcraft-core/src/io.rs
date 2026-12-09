//! File import / export.
//!
//! - `.cutcraft` native: gzip-compressed JSON of the Document.
//! - SVG import (usvg) and export.
//! - DXF import (LINE, LWPOLYLINE, POLYLINE, CIRCLE, ARC, SPLINE control polygon) and export (R12).
//! - SVG and PDF export for Print & Cut (vector, with registration marks).
//! - PNG/JPEG/GIF/BMP/TIFF import as image shapes.
//! - `.studio3` (Silhouette Studio 3+) outlines and pictures: see `studio3.rs`.

use crate::doc::{Document, ImageData, Page, Rgba, Shape, ShapeKind, Style, SvgArtwork};
use crate::geom::{self, Polyline};
use anyhow::{Context, Result, bail};
use kurbo::{Affine, BezPath, PathEl, Point, Shape as _};
use std::borrow::Cow;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;

pub const NATIVE_EXT: &str = "cutcraft";

/// Saves safely: writes a temporary file beside `path`, then swaps it into
/// place, so a crash or full disk mid-save never damages the existing project.
pub fn save_native(doc: &Document, path: &Path) -> Result<()> {
    let json = serde_json::to_vec(doc)?;
    let tmp = path.with_extension("cutcraft.tmp");
    {
        let f = std::fs::File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        let mut gz = flate2::write::GzEncoder::new(f, flate2::Compression::default());
        gz.write_all(&json)?;
        gz.finish()?.sync_all()?;
    }
    std::fs::rename(&tmp, path).with_context(|| format!("replace {}", path.display()))?;
    Ok(())
}

pub fn load_native(path: &Path) -> Result<Document> {
    let f = std::fs::File::open(path)?;
    let mut s = Vec::new();
    flate2::read::GzDecoder::new(f).read_to_end(&mut s)?;
    let mut doc: Document = serde_json::from_slice(&s)?;
    if doc.active >= doc.pages.len() {
        doc.active = 0;
    }
    Ok(doc)
}

/// What kind of file a path is, by extension (and magic for studio files).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    Native,
    Svg,
    Dxf,
    /// PDF, or Illustrator .ai (PDF inside; older ones are PostScript).
    Pdf,
    /// EPS / PostScript.
    Eps,
    /// HP-GL plotter file.
    Hpgl,
    /// Brother ScanNCut / CanvasWorkspace cut file.
    Fcm,
    Image,
    Studio3,
    Unknown,
}

pub fn kind_of(path: &Path) -> FileKind {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    match ext.as_str() {
        NATIVE_EXT => FileKind::Native,
        "svg" | "svgz" => FileKind::Svg,
        "dxf" => FileKind::Dxf,
        "pdf" | "ai" => FileKind::Pdf,
        "eps" | "epsf" | "epsi" | "ps" => FileKind::Eps,
        "plt" | "hpgl" | "hgl" => FileKind::Hpgl,
        "fcm" => FileKind::Fcm,
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "tif" | "tiff" | "webp" => FileKind::Image,
        "studio3" | "studio" => FileKind::Studio3,
        _ => FileKind::Unknown,
    }
}

/// File extensions `import` reads (for open/import dialogs).
pub const IMPORT_EXTS: [&str; 22] = ["svg", "svgz", "dxf", "pdf", "ai", "eps", "epsf", "epsi", "ps", "plt", "hpgl", "hgl", "fcm", "png", "jpg", "jpeg", "gif", "bmp", "tif", "tiff", "webp", "studio3"];

/// Import a file as shapes (page coordinates, mm). Shapes have id 0 (caller assigns).
pub fn import(path: &Path, fontdb: Option<Arc<fontdb::Database>>) -> Result<Vec<Shape>> {
    Ok(import_with_notes(path, fontdb)?.0)
}

/// Like [`import`], plus notes about anything left out (e.g. a PDF's text).
pub fn import_with_notes(path: &Path, fontdb: Option<Arc<fontdb::Database>>) -> Result<(Vec<Shape>, Vec<String>)> {
    match kind_of(path) {
        FileKind::Pdf => {
            let bytes = std::fs::read(path)?;
            // Illustrator 8 and older wrote .ai files as PostScript
            if bytes.starts_with(b"%!") || bytes.starts_with(&[0xC5, 0xD0, 0xD3, 0xC6]) { crate::epsimport::import(&bytes) } else { crate::pdfimport::import(&bytes) }
        }
        FileKind::Eps => crate::epsimport::import(&std::fs::read(path)?),
        FileKind::Studio3 => {
            let bytes = std::fs::read(path)?;
            if bytes.starts_with(b"silhouette05;") {
                return crate::studio3::import(&bytes);
            }
            bail!("Unrecognised Silhouette file - save it from Silhouette Studio 3 or later, or export SVG/DXF")
        }
        FileKind::Hpgl => Ok((crate::hpglimport::import(&std::fs::read(path)?)?, vec![])),
        FileKind::Fcm => crate::fcm::import(&std::fs::read(path)?),
        _ => Ok((import_plain(path, fontdb)?, vec![])),
    }
}

fn import_plain(path: &Path, fontdb: Option<Arc<fontdb::Database>>) -> Result<Vec<Shape>> {
    match kind_of(path) {
        FileKind::Svg => import_svg(&std::fs::read(path)?, fontdb),
        FileKind::Dxf => import_dxf(&std::fs::read_to_string(path)?),
        FileKind::Image => Ok(vec![import_image(&std::fs::read(path)?)?]),
        FileKind::Native => Ok(load_native(path)?.page().shapes.clone()),
        FileKind::Pdf | FileKind::Eps | FileKind::Studio3 | FileKind::Hpgl | FileKind::Fcm => unreachable!("handled by import_with_notes"),
        FileKind::Unknown => bail!("Unsupported file type"),
    }
}

// ------------------------------------------------------------------ images

/// Pixels per inch assumed for a picture that doesn't say its print size.
pub const DEFAULT_PPI: f64 = 300.0;
const MAX_IMAGE_MM: f64 = 610.0;

/// The print resolution (x, y pixels per inch) saved in a PNG (pHYs), JPEG
/// (JFIF) or BMP header. Values under 100 are ignored: 72 and 96 are what
/// screen tools write when nobody chose a print size.
pub fn image_ppi(bytes: &[u8]) -> Option<(f64, f64)> {
    let be32 = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as f64;
    let (x, y) = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let mut i = 8;
        let mut found = None;
        while i + 8 <= bytes.len() {
            let len = be32(&bytes[i..]) as usize;
            let kind = &bytes[i + 4..i + 8];
            let data = bytes.get(i + 8..i + 8 + len)?;
            if kind == b"pHYs" && len >= 9 {
                if data[8] != 1 {
                    return None; // aspect ratio only, no size
                }
                found = Some((be32(data) * 0.0254, be32(&data[4..]) * 0.0254));
                break;
            }
            if kind == b"IDAT" || kind == b"IEND" {
                break;
            }
            i += 12 + len;
        }
        found?
    } else if bytes.starts_with(&[0xFF, 0xD8]) {
        // JFIF APP0 follows the start-of-image marker
        let a = bytes.get(2..18)?;
        if a[0] != 0xFF || a[1] != 0xE0 || &a[4..9] != b"JFIF\0" {
            return None;
        }
        let (dx, dy) = (u16::from_be_bytes([a[12], a[13]]) as f64, u16::from_be_bytes([a[14], a[15]]) as f64);
        match a[11] {
            1 => (dx, dy),
            2 => (dx * 2.54, dy * 2.54),
            _ => return None,
        }
    } else if bytes.starts_with(b"BM") {
        let b = bytes.get(38..46)?;
        let m = |o: usize| i32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) as f64 * 0.0254;
        (m(0), m(4))
    } else {
        return None;
    };
    (x >= 100.0 && y >= 100.0 && x <= 10_000.0 && y <= 10_000.0).then_some((x, y))
}

pub fn import_image(bytes: &[u8]) -> Result<Shape> {
    let img = image::load_from_memory(bytes)?;
    let (w, h) = (img.width(), img.height());
    let mut png = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)?;
    // print size: the resolution saved in the file, else 300 PPI; anything
    // larger than the biggest cutting mats (24 in) is scaled down to fit
    let (dx, dy) = image_ppi(bytes).unwrap_or((DEFAULT_PPI, DEFAULT_PPI));
    let mut wmm = w as f64 / dx * 25.4;
    let mut hmm = h as f64 / dy * 25.4;
    let k = (MAX_IMAGE_MM / wmm.max(hmm)).min(1.0);
    wmm *= k;
    hmm *= k;
    Ok(image_shape(ImageData { png: Arc::new(png), px_w: w, px_h: h, width_mm: wmm, height_mm: hmm, original: None, svg_artwork: None }))
}

fn image_shape(img: ImageData) -> Shape {
    Shape {
        id: 0,
        name: String::new(),
        layer: 0,
        transform: Affine::IDENTITY,
        style: Style { fill: None, stroke: None, stroke_width: 0.0, cut: crate::doc::CutStyle::NoCut, no_print: false },
        kind: ShapeKind::Image(img),
        locked: false,
        hidden: false,
        effects: Vec::new(),
    }
}

// ------------------------------------------------------------------ SVG

const SVG_DPI: f32 = 96.0;

fn svg_bytes(data: &[u8]) -> Result<Cow<'_, [u8]>> {
    if data.starts_with(&[0x1f, 0x8b]) {
        Ok(Cow::Owned(usvg::decompress_svgz(data)?))
    } else {
        Ok(Cow::Borrowed(data))
    }
}

fn svg_options(data: &[u8], fontdb: Option<Arc<fontdb::Database>>) -> usvg::Options<'static> {
    // Illustrator's Save As SVG writes point-sized artwork with px suffixes.
    // Keep CSS's 96 px/in for other producers. DPI also resolves any physical
    // units in the SVG, so a width expressed in mm retains its physical size.
    let svg_start = data.windows(4).position(|x| x == b"<svg").unwrap_or(data.len());
    let illustrator = data[..svg_start].windows(b"Generator: Adobe Illustrator".len())
        .any(|x| x == b"Generator: Adobe Illustrator");
    let mut opt = usvg::Options { dpi: if illustrator { 72.0 } else { SVG_DPI }, ..Default::default() };
    if let Some(db) = fontdb {
        opt.fontdb = db;
    }
    opt
}

pub fn import_svg(data: &[u8], fontdb: Option<Arc<fontdb::Database>>) -> Result<Vec<Shape>> {
    let data = svg_bytes(data)?;
    let opt = svg_options(&data, fontdb);
    let tree = usvg::Tree::from_data(&data, &opt)?;
    let mut out = vec![];
    collect_svg(tree.root(), 25.4 / f64::from(opt.dpi), &mut out);
    Ok(out.into_iter().map(|p| Shape::new_path(0, p.path, p.style)).collect())
}

/// Import the whole SVG viewport as one print-only object. Retain the vector
/// source for SVG export and render a bounded preview for the canvas and PDF.
pub fn import_svg_artwork(data: &[u8], fontdb: Option<Arc<fontdb::Database>>) -> Result<Shape> {
    use resvg::tiny_skia::{Pixmap, Transform};
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

    let data = svg_bytes(data)?;
    let mut opt = svg_options(&data, fontdb);
    // SVG embedded as an image cannot resolve external image references.
    let linked_image = Arc::new(AtomicBool::new(false));
    let found_link = linked_image.clone();
    opt.image_href_resolver.resolve_string = Box::new(move |_, _| {
        found_link.store(true, Relaxed);
        None
    });
    let tree = usvg::Tree::from_data(&data, &opt)?;
    if linked_image.load(Relaxed) {
        bail!("This SVG uses linked images. Embed the images in the SVG before importing it as artwork.");
    }
    let (w, h) = (tree.size().width(), tree.size().height());
    let scale = (DEFAULT_PPI as f32 / opt.dpi).min(4096.0 / w.max(h));
    let (px_w, px_h) = ((w * scale).ceil().max(1.0) as u32, (h * scale).ceil().max(1.0) as u32);
    let mut preview = Pixmap::new(px_w, px_h).context("Couldn't allocate the SVG artwork preview")?;
    resvg::render(&tree, Transform::from_scale(px_w as f32 / w, px_h as f32 / h), &mut preview.as_mut());
    Ok(image_shape(ImageData {
        png: Arc::new(preview.encode_png()?),
        px_w,
        px_h,
        width_mm: f64::from(w) * 25.4 / f64::from(opt.dpi),
        height_mm: f64::from(h) * 25.4 / f64::from(opt.dpi),
        original: None,
        svg_artwork: Some(SvgArtwork { source: Arc::new(data.into_owned()) }),
    }))
}

/// An SVG for cutting, such as an icon from the web: scaled so its longer
/// side is `size` mm, with stroked lines turned into outlines (an outline-
/// style icon then cuts as shapes, not as single lines down the middle of
/// each stroke). Filled parts stay as they are.
pub fn import_svg_for_cutting(data: &[u8], size: f64) -> Result<Vec<Shape>> {
    let tree = usvg::Tree::from_data(data, &usvg::Options::default())?;
    let mut pieces = vec![];
    collect_svg(tree.root(), 25.4 / f64::from(SVG_DPI), &mut pieces);
    // the drawing's extent, strokes included
    let mut bb: Option<kurbo::Rect> = None;
    for p in &pieces {
        let half = p.stroke.map(|s| s.0 / 2.0).unwrap_or(0.0);
        bb = geom::union_rect(bb, p.path.bounding_box().inflate(half, half));
    }
    let Some(bb) = bb else { bail!("there's nothing to cut in that SVG") };
    let k = size / bb.width().max(bb.height()).max(1e-9);
    let a = Affine::scale(k) * Affine::translate(-bb.origin().to_vec2());
    let mut out = vec![];
    for p in pieces {
        let path = a * p.path;
        let colour = p.style.fill.or(p.style.stroke).unwrap_or(Rgba::BLACK);
        let mut region = if p.style.fill.is_some() { geom::union_each(&[path.clone()]) } else { BezPath::new() };
        if let Some((w, round_join, round_cap)) = p.stroke {
            let lines = geom::stroke_outline(&[path], w * k, round_join, round_cap);
            region = if region.elements().is_empty() { lines } else { geom::union_each(&[region, lines]) };
        }
        if region.elements().is_empty() {
            continue;
        }
        let style = Style { fill: Some(colour), stroke: None, stroke_width: 0.25, cut: crate::doc::CutStyle::Cut, no_print: false };
        out.push(Shape::new_path(0, region, style));
    }
    if out.is_empty() {
        bail!("there's nothing to cut in that SVG");
    }
    Ok(out)
}

/// One path from an SVG: its outline (mm), how it looks, and its stroke
/// (width in mm, round joins, round ends) if it has one.
struct SvgPiece {
    path: BezPath,
    style: Style,
    stroke: Option<(f64, bool, bool)>,
}

fn color_of(p: &usvg::Paint) -> Option<Rgba> {
    match p {
        usvg::Paint::Color(c) => Some(Rgba(c.red, c.green, c.blue, 255)),
        _ => Some(Rgba(128, 128, 128, 255)),
    }
}

fn collect_svg(g: &usvg::Group, px_to_mm: f64, out: &mut Vec<SvgPiece>) {
    for n in g.children() {
        match n {
            usvg::Node::Group(g) => collect_svg(g, px_to_mm, out),
            usvg::Node::Text(t) => collect_svg(t.flattened(), px_to_mm, out),
            usvg::Node::Path(p) => {
                if !p.is_visible() {
                    continue;
                }
                let t = p.abs_transform();
                let a = Affine::scale(px_to_mm)
                    * Affine::new([t.sx as f64, t.ky as f64, t.kx as f64, t.sy as f64, t.tx as f64, t.ty as f64]);
                let mut b = BezPath::new();
                let pt = |p: usvg::tiny_skia_path::Point| Point::new(p.x as f64, p.y as f64);
                for seg in p.data().segments() {
                    use usvg::tiny_skia_path::PathSegment as S;
                    match seg {
                        S::MoveTo(p) => b.move_to(pt(p)),
                        S::LineTo(p) => b.line_to(pt(p)),
                        S::QuadTo(c, p) => b.quad_to(pt(c), pt(p)),
                        S::CubicTo(c1, c2, p) => b.curve_to(pt(c1), pt(c2), pt(p)),
                        S::Close => b.close_path(),
                    }
                }
                b.apply_affine(a);
                let fill = p.fill().and_then(|f| color_of(f.paint()));
                let stroke = p.stroke().and_then(|s| color_of(s.paint()));
                let style = Style {
                    fill,
                    stroke: stroke.or(if fill.is_none() { Some(Rgba::BLACK) } else { None }),
                    stroke_width: p.stroke().map(|s| s.width().get() as f64 * px_to_mm).unwrap_or(0.25),
                    cut: crate::doc::CutStyle::Cut,
                    no_print: false,
                };
                // the stroke width scales with the shape's transform
                let stroke = p.stroke().map(|s| {
                    let scale = (a.determinant().abs()).sqrt();
                    (s.width().get() as f64 * scale, s.linejoin() == usvg::LineJoin::Round, s.linecap() == usvg::LineCap::Round)
                });
                out.push(SvgPiece { path: b, style, stroke });
            }
            usvg::Node::Image(_) => {}
        }
    }
}

fn svg_d(paths: &[BezPath]) -> String {
    paths.iter().map(|p| p.to_svg()).collect::<Vec<_>>().join(" ")
}

pub fn export_svg(page: &Page, only_cut_lines: bool) -> String {
    let mode = if only_cut_lines { SvgPage::CutLines } else { SvgPage::Design };
    write_svg(page, mode).expect("ordinary SVG export embeds artwork without reparsing it")
}

pub fn export_print_svg(page: &Page) -> Result<String> {
    crate::regmarks::validate_brother_print(page)?;
    write_svg(page, SvgPage::Print)
}

/// Editable print artwork for Illustrator, in a point-sized artboard.
pub fn export_illustrator_svg(page: &Page, fontdb: &Arc<fontdb::Database>) -> Result<String> {
    crate::regmarks::validate_brother_print(page)?;
    write_svg(page, SvgPage::Illustrator(fontdb))
}

/// Convert the printable sheet to PDF, including retained SVG as vector paths.
pub fn export_vector_print_pdf(page: &Page, fontdb: &Arc<fontdb::Database>) -> Result<Vec<u8>> {
    let svg = export_illustrator_svg(page, fontdb)?;
    let opt = svg2pdf::usvg::Options { dpi: SVG_DPI, ..Default::default() };
    let tree = svg2pdf::usvg::Tree::from_str(&svg, &opt)?;
    let options = svg2pdf::ConversionOptions {
        raster_scale: DEFAULT_PPI as f32 / SVG_DPI,
        embed_text: false,
        ..Default::default()
    };
    svg2pdf::to_pdf(&tree, options, svg2pdf::PageOptions { dpi: SVG_DPI })
        .map_err(|error| anyhow::anyhow!("Couldn't export the vector PDF: {error}"))
}

enum SvgPage<'a> {
    Design,
    CutLines,
    Print,
    Illustrator(&'a Arc<fontdb::Database>),
}

fn visible_leaves(page: &Page) -> impl Iterator<Item = Shape> + '_ {
    page.shapes.iter().filter(|s| page.is_visible(s)).flat_map(Shape::leaves).filter(|leaf| !leaf.hidden)
}

fn is_printable(leaf: &Shape) -> bool {
    !leaf.style.no_print && (leaf.is_image() || leaf.style.fill.is_some())
}

fn write_svg(page: &Page, mode: SvgPage<'_>) -> Result<String> {
    let only_cut_lines = matches!(mode, SvgPage::CutLines);
    let print = matches!(mode, SvgPage::Print | SvgPage::Illustrator(_));
    let (width, height, version) = if matches!(mode, SvgPage::Illustrator(_)) {
        (format!("{:.8}pt", page.width * 72.0 / 25.4), format!("{:.8}pt", page.height * 72.0 / 25.4), " version=\"1.0\"")
    } else {
        (format!("{}mm", page.width), format!("{}mm", page.height), "")
    };
    let mut s = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<svg{version} xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" width=\"{width}\" height=\"{height}\" viewBox=\"0 0 {w} {h}\">\n",
        w = page.width,
        h = page.height
    );
    for (index, leaf) in visible_leaves(page).enumerate() {
        if print && !is_printable(&leaf) {
            continue;
        }
        if let ShapeKind::Image(img) = &leaf.kind {
            if only_cut_lines {
                continue;
            }
            if let SvgPage::Illustrator(fontdb) = mode
                && let Some(artwork) = &img.svg_artwork
            {
                inline_svg_artwork(&mut s, &leaf, img, artwork, fontdb, index)?;
                continue;
            }
            let c = leaf.transform.as_coeffs();
            let (mime, bytes) = match &img.svg_artwork {
                Some(artwork) => ("image/svg+xml", &artwork.source),
                None => ("image/png", &img.png),
            };
            s += &format!(
                "  <image transform=\"matrix({} {} {} {} {} {})\" width=\"{}\" height=\"{}\" xlink:href=\"data:{};base64,{}\"/>\n",
                c[0], c[1], c[2], c[3], c[4], c[5], img.width_mm, img.height_mm, mime, b64(bytes)
            );
            continue;
        }
        let paths = if only_cut_lines { leaf.cut_paths() } else { leaf.world_paths() };
        if paths.is_empty() {
            continue;
        }
        // colour, plus an opacity attribute when it isn't opaque
        let paint = |c: Option<crate::doc::Rgba>, what: &str| match c {
            None => "\"none\"".to_string(),
            Some(c) if c.3 == 255 => format!("\"{}\"", c.rgb_hex()),
            Some(c) => format!("\"{}\" {what}-opacity=\"{:.3}\"", c.rgb_hex(), c.3 as f64 / 255.0),
        };
        let fill = if only_cut_lines { paint(None, "fill") } else { paint(leaf.style.fill, "fill") };
        let stroke = paint(if print { None } else { leaf.style.stroke }, "stroke");
        s += &format!(
            "  <path d=\"{}\" fill={} fill-rule=\"evenodd\" stroke={} stroke-width=\"{}\"/>\n",
            svg_d(&paths),
            fill,
            stroke,
            leaf.style.stroke_width.max(0.05)
        );
    }
    if print {
        s += "  <g id=\"registration_marks\" fill=\"#000000\" fill-rule=\"evenodd\">\n";
        for path in crate::regmarks::print_marks(page) {
            s += &format!("    <path d=\"{}\"/>\n", svg_d(&[path]));
        }
        s += "  </g>\n";
    }
    s += "</svg>\n";
    Ok(s)
}

fn inline_svg_artwork(
    out: &mut String,
    leaf: &Shape,
    image: &ImageData,
    artwork: &SvgArtwork,
    fontdb: &Arc<fontdb::Database>,
    index: usize,
) -> Result<()> {
    let mut opt = svg_options(&artwork.source, Some(fontdb.clone()));
    opt.image_href_resolver.resolve_string = Box::new(|_, _| None);
    let tree = usvg::Tree::from_data(&artwork.source, &opt)
        .with_context(|| format!("Couldn't read SVG artwork {}", leaf.display_name()))?;
    if tree.root().children().is_empty() {
        return Ok(());
    }
    // Normalize CSS and prefix resource IDs before lifting the artwork into the
    // export, so separate imports can carry gradients, clips and filters with
    // identical names.
    let prefix = format!("art{index}_");
    let svg = tree.to_string(&usvg::WriteOptions { id_prefix: Some(prefix.clone()), ..Default::default() });
    let body = svg.split_once('>').and_then(|(_, rest)| rest.trim_end().strip_suffix("</svg>"))
        .context("Couldn't assemble the editable SVG artwork")?;
    let (w, h) = (tree.size().width(), tree.size().height());
    let t = leaf.transform * Affine::scale_non_uniform(image.width_mm / f64::from(w), image.height_mm / f64::from(h));
    let [a, b, c, d, e, f] = t.as_coeffs();
    let clip = format!("cc_artwork_viewport_{index}");
    out.push_str(&format!(
        "  <defs><clipPath id=\"{clip}\"><rect width=\"{w}\" height=\"{h}\"/></clipPath></defs>\n  <g transform=\"matrix({a} {b} {c} {d} {e} {f})\"><g clip-path=\"url(#{clip})\">{body}</g></g>\n"
    ));
    Ok(())
}

fn b64(d: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in d.chunks(3) {
        let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for i in 0..4 {
            s.push(if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    s
}

// ------------------------------------------------------------------ DXF

/// Minimal ASCII DXF reader (entities section only).
pub fn import_dxf(text: &str) -> Result<Vec<Shape>> {
    let lines: Vec<&str> = text.lines().map(|l| l.trim()).collect();
    let mut pairs = vec![];
    let mut i = 0;
    while i + 1 < lines.len() {
        if let Ok(code) = lines[i].parse::<i32>() {
            pairs.push((code, lines[i + 1].to_string()));
        }
        i += 2;
    }
    // detect units ($INSUNITS 1 = inch, 4 = mm)
    let mut scale = 1.0;
    for w in pairs.windows(2) {
        if w[0].1 == "$INSUNITS" && w[1].0 == 70 && w[1].1.trim() == "1" {
            scale = 25.4;
        }
    }
    let mut paths: Vec<BezPath> = vec![];
    let mut k = 0;
    let get = |ent: &[(i32, String)], code: i32| -> Vec<f64> {
        ent.iter().filter(|p| p.0 == code).filter_map(|p| p.1.trim().parse().ok()).collect()
    };
    let mut in_entities = false;
    while k < pairs.len() {
        let (code, val) = &pairs[k];
        if *code == 2 && val == "ENTITIES" {
            in_entities = true;
        }
        if *code == 0 && val == "ENDSEC" {
            in_entities = false;
        }
        if *code != 0 || !in_entities {
            k += 1;
            continue;
        }
        let kind = val.clone();
        let start = k + 1;
        let mut end = start;
        while end < pairs.len() && pairs[end].0 != 0 {
            end += 1;
        }
        let ent = &pairs[start..end];
        match kind.as_str() {
            "LINE" => {
                let (x1, y1, x2, y2) = (get(ent, 10), get(ent, 20), get(ent, 11), get(ent, 21));
                if !x1.is_empty() && !y1.is_empty() && !x2.is_empty() && !y2.is_empty() {
                    paths.push(geom::polyline_path(&[Point::new(x1[0], y1[0]), Point::new(x2[0], y2[0])], false));
                }
            }
            "LWPOLYLINE" => {
                let (xs, ys) = (get(ent, 10), get(ent, 20));
                let closed = get(ent, 70).first().map(|f| (*f as i32) & 1 == 1).unwrap_or(false);
                let pts: Vec<Point> = xs.iter().zip(ys.iter()).map(|(x, y)| Point::new(*x, *y)).collect();
                if pts.len() > 1 {
                    paths.push(geom::polyline_path(&pts, closed));
                }
            }
            "POLYLINE" => {
                let closed = get(ent, 70).first().map(|f| (*f as i32) & 1 == 1).unwrap_or(false);
                let mut pts = vec![];
                let mut j = end;
                while j < pairs.len() {
                    if pairs[j].0 == 0 && pairs[j].1 == "VERTEX" {
                        let mut e2 = j + 1;
                        while e2 < pairs.len() && pairs[e2].0 != 0 {
                            e2 += 1;
                        }
                        let v = &pairs[j + 1..e2];
                        if let (Some(x), Some(y)) = (get(v, 10).first().copied(), get(v, 20).first().copied()) {
                            pts.push(Point::new(x, y));
                        }
                        j = e2;
                    } else if pairs[j].0 == 0 && pairs[j].1 == "SEQEND" {
                        break;
                    } else {
                        j += 1;
                    }
                }
                end = j;
                if pts.len() > 1 {
                    paths.push(geom::polyline_path(&pts, closed));
                }
            }
            "CIRCLE" => {
                if let (Some(x), Some(y), Some(r)) =
                    (get(ent, 10).first().copied(), get(ent, 20).first().copied(), get(ent, 40).first().copied())
                {
                    paths.push(geom::circle_path(Point::new(x, y), r));
                }
            }
            "ARC" => {
                if let (Some(x), Some(y), Some(r), Some(a0), Some(a1)) = (
                    get(ent, 10).first().copied(),
                    get(ent, 20).first().copied(),
                    get(ent, 40).first().copied(),
                    get(ent, 50).first().copied(),
                    get(ent, 51).first().copied(),
                ) {
                    let mut sweep = a1 - a0;
                    if sweep <= 0.0 {
                        sweep += 360.0;
                    }
                    let arc = kurbo::Arc::new(Point::new(x, y), (r, r), a0.to_radians(), sweep.to_radians(), 0.0);
                    paths.push(arc.to_path(0.01));
                }
            }
            "SPLINE" => {
                let (xs, ys) = (get(ent, 10), get(ent, 20));
                let pts: Vec<Point> = xs.iter().zip(ys.iter()).map(|(x, y)| Point::new(*x, *y)).collect();
                if pts.len() > 1 {
                    let pl = Polyline { pts, closed: false };
                    paths.push(geom::smooth_polyline(&pl, 180.0));
                }
            }
            _ => {}
        }
        k = end;
    }
    if paths.is_empty() {
        bail!("No supported entities found in DXF");
    }
    // DXF is y-up: flip into page space and move to origin
    let bb = geom::paths_bbox(&paths).unwrap();
    let a = Affine::scale(scale) * Affine::new([1.0, 0.0, 0.0, -1.0, -bb.x0, bb.y1]);
    Ok(paths
        .into_iter()
        .map(|mut p| {
            p.apply_affine(a);
            Shape::new_path(0, p, Style { stroke: Some(Rgba::BLACK), ..Style::default() })
        })
        .collect())
}

pub fn export_dxf(page: &Page) -> String {
    let mut s = String::from("0\nSECTION\n2\nHEADER\n9\n$INSUNITS\n70\n4\n0\nENDSEC\n0\nSECTION\n2\nENTITIES\n");
    for shape in &page.shapes {
        if !page.is_visible(shape) {
            continue;
        }
        for leaf in shape.leaves() {
            if leaf.is_image() {
                continue;
            }
            for pl in geom::flatten_all(&leaf.world_paths(), 0.02) {
                s += "0\nPOLYLINE\n8\n0\n66\n1\n70\n";
                s += if pl.closed { "1\n" } else { "0\n" };
                for p in &pl.pts {
                    s += &format!("0\nVERTEX\n8\n0\n10\n{:.4}\n20\n{:.4}\n", p.x, page.height - p.y);
                }
                s += "0\nSEQEND\n";
            }
        }
    }
    s += "0\nENDSEC\n0\nEOF\n";
    s
}

// ------------------------------------------------------------------ PDF (print & cut)

/// Write a single-page vector PDF of the printable artwork plus registration marks.
pub fn export_print_pdf(page: &Page, path: &Path) -> Result<()> {
    crate::regmarks::validate_brother_print(page)?;
    let mm = 72.0 / 25.4;
    let (w, h) = (page.width * mm, page.height * mm);
    let mut content = String::new();
    let mut images = vec![];
    // PDF y-up: flip
    content += &format!("1 0 0 -1 0 {h} cm {mm} 0 0 {mm} 0 0 cm\n");
    let path_ops = |paths: &[BezPath]| -> String {
        let mut o = String::new();
        for p in paths {
            for el in p.elements() {
                match el {
                    PathEl::MoveTo(p) => o += &format!("{:.3} {:.3} m\n", p.x, p.y),
                    PathEl::LineTo(p) => o += &format!("{:.3} {:.3} l\n", p.x, p.y),
                    PathEl::QuadTo(c, p) => o += &format!("{:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c\n", c.x, c.y, c.x, c.y, p.x, p.y),
                    PathEl::CurveTo(a, b, p) => o += &format!("{:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c\n", a.x, a.y, b.x, b.y, p.x, p.y),
                    PathEl::ClosePath => o += "h\n",
                }
            }
        }
        o
    };
    for shape in &page.shapes {
        if !page.is_visible(shape) {
            continue;
        }
        for leaf in shape.leaves() {
            if leaf.hidden || leaf.style.no_print {
                continue;
            }
            if let ShapeKind::Image(img) = &leaf.kind {
                let dec = image::load_from_memory(&img.png)?.into_rgba8();
                let name = format!("Im{}", images.len());
                let c = leaf.transform.as_coeffs();
                content += &format!(
                    "q {} {} {} {} {} {} cm {} 0 0 {} 0 0 cm 1 0 0 -1 0 1 cm /{} Do Q\n",
                    c[0], c[1], c[2], c[3], c[4], c[5], img.width_mm, img.height_mm, name
                );
                images.push(dec);
                continue;
            }
            let paths = leaf.world_paths();
            if let Some(f) = leaf.style.fill {
                content += &format!("{:.3} {:.3} {:.3} rg\n", f.0 as f64 / 255.0, f.1 as f64 / 255.0, f.2 as f64 / 255.0);
                content += &path_ops(&paths);
                content += "f*\n";
            }
        }
    }
    let marks = crate::regmarks::print_marks(page);
    if !marks.is_empty() {
        content += "0 0 0 rg\n";
        content += &path_ops(&marks);
        content += "f\n";
    }

    // assemble objects
    let mut objs: Vec<Vec<u8>> = vec![];
    objs.push(b"<< /Type /Catalog /Pages 2 0 R >>".to_vec());
    objs.push(b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec());
    let mut xobjs = String::new();
    for i in 0..images.len() {
        xobjs += &format!("/Im{i} {} 0 R ", 5 + i);
    }
    objs.push(
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {w:.2} {h:.2}] /Contents 4 0 R /Resources << /XObject << {xobjs}>> >> >>"
        )
        .into_bytes(),
    );
    let mut stream = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
    stream.extend(content.as_bytes());
    stream.extend(b"\nendstream");
    objs.push(stream);
    let mut masks = vec![];
    for img in &images {
        let (w, h) = img.dimensions();
        let mask = if img.pixels().any(|p| p.0[3] < 255) {
            let id = 5 + images.len() + masks.len();
            let alpha: Vec<_> = img.pixels().map(|p| p.0[3]).collect();
            masks.push(pdf_image_stream(&alpha, w, h, "DeviceGray", None)?);
            Some(id)
        } else {
            None
        };
        let rgb: Vec<_> = img.pixels().flat_map(|p| [p.0[0], p.0[1], p.0[2]]).collect();
        objs.push(pdf_image_stream(&rgb, w, h, "DeviceRGB", mask)?);
    }
    objs.extend(masks);
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = vec![];
    for (i, o) in objs.iter().enumerate() {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n", i + 1).as_bytes());
        out.extend(o);
        out.extend(b"\nendobj\n");
    }
    let xref = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
    for off in offsets {
        out.extend(format!("{:010} 00000 n \n", off).as_bytes());
    }
    out.extend(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n", objs.len() + 1, xref).as_bytes());
    std::fs::write(path, out)?;
    Ok(())
}

fn pdf_image_stream(pixels: &[u8], width: u32, height: u32, color_space: &str, mask: Option<usize>) -> Result<Vec<u8>> {
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    z.write_all(pixels)?;
    let data = z.finish()?;
    let mask = mask.map_or_else(String::new, |id| format!(" /SMask {id} 0 R"));
    let mut obj = format!(
        "<< /Type /XObject /Subtype /Image /Width {width} /Height {height} /ColorSpace /{color_space} /BitsPerComponent 8 /Filter /FlateDecode /Length {}{mask} >>\nstream\n",
        data.len()
    ).into_bytes();
    obj.extend(data);
    obj.extend(b"\nendstream");
    Ok(obj)
}

#[cfg(test)]
mod svg_artwork_tests {
    use super::*;

    const ILLUSTRATOR_SVG: &[u8] = br#"<!-- Generator: Adobe Illustrator -->
<svg xmlns="http://www.w3.org/2000/svg" width="144px" height="144px" viewBox="0 0 144 144">
  <style>.faint { opacity: .04 }</style>
  <g class="faint"><path fill-rule="nonzero" d="M52 52h24v24H52z M68 52h24v24H68z"/></g>
</svg>"#;

    #[test]
    fn illustrator_artwork_retains_size_opacity_and_vector_source() {
        let art = import_svg_artwork(ILLUSTRATOR_SVG, None).unwrap();
        let ShapeKind::Image(img) = &art.kind else { panic!("expected printable artwork") };
        assert_eq!((img.width_mm, img.height_mm), (50.8, 50.8));
        assert_eq!(img.svg_artwork.as_ref().unwrap().source.as_slice(), ILLUSTRATOR_SVG);
        let preview = image::load_from_memory(&img.png).unwrap().into_rgba8();
        let alpha = |x: u32| preview.get_pixel(x * img.px_w / 144, 60 * img.px_h / 144).0[3];
        assert_eq!(alpha(44), 0);
        assert!((9..=11).contains(&alpha(60)));
        assert_eq!(alpha(72), alpha(60), "nonzero overlap retains group opacity");

        let mut page = Page::new("SVG artboard", 50.8, 50.8);
        page.regmarks.enable_brother();
        page.shapes.push(art);
        let mut doc = Document::default();
        doc.pages[0] = page;
        let reopened: Document = serde_json::from_slice(&serde_json::to_vec(&doc).unwrap()).unwrap();
        let svg = export_print_svg(reopened.page()).unwrap();
        assert!(svg.contains(&format!("data:image/svg+xml;base64,{}", b64(ILLUSTRATOR_SVG))));
        assert!(svg.contains("width=\"50.8mm\" height=\"50.8mm\""));
        assert_eq!(svg.matches("<path ").count(), 4, "the embedded artwork remains separate from the targets");
        let mut plan = crate::cutjob::JobPlan::default();
        crate::cutjob::sync_plan(&mut plan, reopened.page());
        assert!(crate::fcm::export(reopened.page(), &plan).unwrap_err().to_string().contains("Nothing to cut"));
    }

    #[test]
    fn artwork_and_paths_share_illustrator_scaling_without_rescaling_other_svg() {
        let illustrator = import_svg(ILLUSTRATOR_SVG, None).unwrap();
        assert!((illustrator[0].bbox().unwrap().width() - 40.0 * 25.4 / 72.0).abs() < 0.001);
        let source = std::str::from_utf8(ILLUSTRATOR_SVG).unwrap();
        let plain = source.replace("<!-- Generator: Adobe Illustrator -->", "");
        let ShapeKind::Image(img) = import_svg_artwork(plain.as_bytes(), None).unwrap().kind else { panic!("expected artwork") };
        assert_eq!(img.width_mm, 38.1);
        let units = source.replace("144px", "50.8mm");
        let ShapeKind::Image(img) = import_svg_artwork(units.as_bytes(), None).unwrap().kind else { panic!("expected artwork") };
        assert!((img.width_mm - 50.8).abs() < 0.001);
    }

    #[test]
    fn illustrator_svg_and_vector_pdf_preserve_artwork_as_paths() {
        let fontdb = Arc::new(fontdb::Database::new());
        let art = import_svg_artwork(ILLUSTRATOR_SVG, None).unwrap();
        let mut page = Page::new("Vector print", 50.8, 76.2);
        page.regmarks.enable_brother();
        page.shapes.push(art);
        let hidden_print = Style { fill: Some(Rgba::RED), no_print: true, ..Default::default() };
        page.shapes.push(Shape::new_path(2, geom::rect_path(kurbo::Rect::new(12.0, 12.0, 30.0, 30.0)), hidden_print));

        let svg = export_illustrator_svg(&page, &fontdb).unwrap();
        assert!(svg.contains("version=\"1.0\" xmlns="));
        assert!(svg.contains("width=\"144.00000000pt\" height=\"216.00000000pt\""));
        assert!(svg.contains("opacity=\"0.04\""));
        assert!(svg.contains("id=\"registration_marks\""));
        assert!(!svg.contains("<image"));
        assert!(!svg.contains("#ff0000"));

        let pdf = lopdf::Document::load_mem(&export_vector_print_pdf(&page, &fontdb).unwrap()).unwrap();
        assert_eq!(pdf.get_pages().len(), 1);
        assert!(!pdf.objects.values().any(|obj| {
            obj.as_stream().is_ok_and(|s| matches!(s.dict.get(b"Subtype").and_then(lopdf::Object::as_name), Ok(b"Image")))
        }));
        let (_, page_id) = pdf.get_pages().into_iter().next().unwrap();
        let dimensions = pdf.get_dictionary(page_id).unwrap().get(b"MediaBox").unwrap().as_array().unwrap();
        let point = |i: usize| dimensions[i].as_float().unwrap();
        assert!((point(2) - 144.0).abs() < 0.01 && (point(3) - 216.0).abs() < 0.01);
    }
}

// ------------------------------------------------------------------ G-code

#[derive(Clone, Debug, PartialEq)]
pub struct GcodeOptions {
    /// Z height for travel moves (pen up), mm.
    pub travel_z: f64,
    /// Z height for cutting / drawing (pen down), mm.
    pub cut_z: f64,
    /// Cutting feed rate, mm/min.
    pub feed: f64,
    /// Travel (pen-up) feed rate, mm/min.
    pub travel_feed: f64,
    /// Use M3/M5 (spindle/laser on-off) instead of Z moves.
    pub use_spindle: bool,
    /// Spindle speed / laser power for M3 S….
    pub spindle_power: f64,
    /// Flatten curves to this tolerance, mm.
    pub tolerance: f64,
}

impl Default for GcodeOptions {
    fn default() -> Self {
        GcodeOptions {
            travel_z: 3.0,
            cut_z: -1.0,
            feed: 800.0,
            travel_feed: 2000.0,
            use_spindle: false,
            spindle_power: 1000.0,
            tolerance: 0.05,
        }
    }
}

/// Export the page's cut lines as G-code. Y is measured from the bottom-left.
pub fn export_gcode(page: &Page, opt: &GcodeOptions) -> String {
    let mut g = String::new();
    g += "; CutCraft G-code\n";
    g += "G21 ; mm\nG90 ; absolute\nG17 ; XY plane\n";
    let up = |g: &mut String| {
        if opt.use_spindle {
            *g += "M5 ; tool up\n";
        } else {
            *g += &format!("G0 Z{:.3} F{:.0}\n", opt.travel_z, opt.travel_feed);
        }
    };
    let down = |g: &mut String| {
        if opt.use_spindle {
            *g += &format!("M3 S{:.0} ; tool down\n", opt.spindle_power);
        } else {
            *g += &format!("G1 Z{:.3} F{:.0}\n", opt.cut_z, opt.feed);
        }
    };
    up(&mut g);
    let y = |p: Point| page.height - p.y;
    for shape in &page.shapes {
        if !page.is_visible(shape) {
            continue;
        }
        for leaf in shape.leaves() {
            if leaf.hidden || leaf.is_image() {
                continue;
            }
            for pl in geom::flatten_all(&leaf.cut_paths(), opt.tolerance) {
                if pl.pts.is_empty() {
                    continue;
                }
                let mut pts = pl.pts.clone();
                if pl.closed {
                    pts.push(pts[0]);
                }
                g += &format!("G0 X{:.3} Y{:.3} F{:.0}\n", pts[0].x, y(pts[0]), opt.travel_feed);
                down(&mut g);
                for p in &pts[1..] {
                    g += &format!("G1 X{:.3} Y{:.3} F{:.0}\n", p.x, y(*p), opt.feed);
                }
                up(&mut g);
            }
        }
    }
    g += "G0 X0 Y0\nM2 ; end\n";
    g
}
