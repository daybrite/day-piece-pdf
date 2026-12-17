// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

//! The document: Hayro behind the viewer (`src/viewer.rs`). Hayro is a PDF renderer written in
//! Rust, so the same code reads and draws a document on every platform Day has, the web
//! included.
//!
//! Hayro (<https://github.com/LaurenzV/hayro>) parses a document and rasterizes its pages on
//! the CPU. This file asks it for what the viewer needs: page sizes, page images, the text
//! with a rectangle for each character, links, the table of contents, and the annotations a
//! document carries. Hayro reads documents and does not write them.
//!
//! Coordinates leave this file in page points from the page's top-left corner, the way the
//! viewer lays pages out. A PDF measures from the bottom-left corner of a box that need not
//! start at zero and may be rotated; the page's initial transform accounts for all three.

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use day_spec::{Color, Rect, Size};
use hayro::hayro_interpret::font::{FontData, FontQuery, Glyph, GlyphRun};
use hayro::hayro_interpret::hayro_cmap::{BfString, CidFamily};
use hayro::hayro_interpret::{
    BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
    InterpreterCache, InterpreterSettings, SoftMask, TransformExt, interpret_page,
};
use hayro::hayro_syntax::object::{Array, Dict, MaybeRef, Object, ObjectIdentifier};
use hayro::hayro_syntax::page::Page;
use hayro::hayro_syntax::{DecryptionError, LoadPdfError, Pdf};
use hayro::kurbo::{Affine, BezPath};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::vello_cpu::{Pixmap, RasterizerSettings, RenderContext, Resources, TargetInit};
use hayro::{RenderCache, RenderSettings, render_into};

use crate::viewer::{Link, Mark, OpenError, PageText};
use crate::{PdfAnnotationKind, PdfOutlineItem, PdfSource};

/// The color listed for an annotation that names none: the yellow of a highlighter.
const UNCOLORED: Color = Color::rgba(1.0, 0.84, 0.0, 1.0);

/// Hayro is young and a document is untrusted input, so a panic inside it fails the one call
/// that hit it. Without this the viewer's worker thread would end and every later page with it.
fn guarded<T>(what: &str, f: impl FnOnce() -> T) -> Option<T> {
    catch_unwind(AssertUnwindSafe(f))
        .inspect_err(|_| log::error!("day-piece-pdf: Hayro stopped while {what}"))
        .ok()
}

/// Hayro's settings for one document. Hayro carries stand-ins for the fourteen standard fonts
/// and uses them for any font a document names and does not carry. A Chinese, Japanese, or
/// Korean font has no stand-in among them and its text would be missing from the page, so
/// those come from the system's fonts.
fn settings() -> InterpreterSettings {
    let mut settings = InterpreterSettings::default();
    let standard = settings.font_resolver.clone();
    // A font file is tens of megabytes: one is read once and kept while the document is open.
    let read: Mutex<Vec<(CidFamily, Option<SystemFont>)>> = Mutex::new(Vec::new());
    settings.font_resolver = Arc::new(move |query| {
        if let FontQuery::Fallback(wanted) = query
            && let Some(collection) = &wanted.character_collection
            && !cjk_fonts(&collection.family).is_empty()
        {
            let mut read = read.lock().unwrap_or_else(PoisonError::into_inner);
            let known = read.iter().find(|(family, _)| *family == collection.family);
            let font = if let Some((_, font)) = known {
                font.clone()
            } else {
                let font = system_font(&collection.family);
                read.push((collection.family.clone(), font.clone()));
                font
            };
            if font.is_some() {
                return font;
            }
        }
        standard(query)
    });
    settings
}

/// A font file's bytes and the index of the face to use in it.
type SystemFont = (FontData, u32);

/// The first of a collection's fonts this system has, read whole.
fn system_font(family: &CidFamily) -> Option<SystemFont> {
    let dirs = font_dirs();
    cjk_fonts(family).iter().find_map(|(name, face)| {
        let bytes = dirs
            .iter()
            .find_map(|dir| std::fs::read(dir.join(name)).ok())?;
        log::debug!("day-piece-pdf: {name} stands in for a font the document does not carry");
        let data: FontData = Arc::new(bytes);
        Some((data, *face))
    })
}

/// Where this system keeps its fonts. The web has no files to read.
fn font_dirs() -> Vec<PathBuf> {
    if cfg!(target_os = "windows") {
        let windows = std::env::var_os("WINDIR").unwrap_or_else(|| r"C:\Windows".into());
        vec![PathBuf::from(windows).join("Fonts")]
    } else if cfg!(target_os = "macos") {
        vec!["/System/Library/Fonts".into()]
    } else if cfg!(target_os = "ios") {
        // The last is the Mac's folder, which is the one an app in a simulator reads.
        vec![
            "/System/Library/Fonts/Core".into(),
            "/System/Library/Fonts".into(),
        ]
    } else if cfg!(any(target_os = "android", target_env = "ohos")) {
        vec!["/system/fonts".into()]
    } else if cfg!(target_arch = "wasm32") {
        Vec::new()
    } else {
        // Where Debian and Ubuntu (`fonts-noto-cjk`) and Arch (`noto-fonts-cjk`) put Noto
        // Sans CJK.
        vec![
            "/usr/share/fonts/opentype/noto".into(),
            "/usr/share/fonts/noto-cjk".into(),
        ]
    }
}

/// The system fonts that can stand in for a font of one of Adobe's four CJK character
/// collections, best first: a file name and the index of the face in it. No other collection
/// has any.
fn cjk_fonts(family: &CidFamily) -> &'static [(&'static str, u32)] {
    // Noto Sans CJK is one file with a face for each language.
    const NOTO: &str = "NotoSansCJK-Regular.ttc";
    let apple = cfg!(target_vendor = "apple");
    let windows = cfg!(target_os = "windows");
    match family {
        CidFamily::AdobeJapan1 if apple => &[
            ("ヒラギノ角ゴシック W3.ttc", 0),
            ("HiraginoKakuGothic.ttc", 0),
            ("Hiragino Sans GB.ttc", 0),
        ],
        CidFamily::AdobeGB1 if apple => &[
            ("Hiragino Sans GB.ttc", 0),
            ("STHeiti Light.ttc", 1),
            ("HiraginoKakuGothic.ttc", 0),
        ],
        CidFamily::AdobeCNS1 if apple => &[
            ("STHeiti Light.ttc", 0),
            ("Hiragino Sans GB.ttc", 0),
            ("HiraginoKakuGothic.ttc", 0),
        ],
        CidFamily::AdobeKorea1 if apple => &[("AppleSDGothicNeo.ttc", 0)],
        CidFamily::AdobeJapan1 if windows => &[("msgothic.ttc", 0), ("YuGothR.ttc", 0)],
        CidFamily::AdobeGB1 if windows => &[("msyh.ttc", 0), ("simsun.ttc", 0)],
        CidFamily::AdobeCNS1 if windows => &[("msjh.ttc", 0), ("mingliu.ttc", 0)],
        CidFamily::AdobeKorea1 if windows => &[("malgun.ttf", 0)],
        CidFamily::AdobeJapan1 => &[(NOTO, 0)],
        CidFamily::AdobeKorea1 => &[(NOTO, 1)],
        CidFamily::AdobeGB1 => &[(NOTO, 2)],
        CidFamily::AdobeCNS1 => &[(NOTO, 3)],
        _ => &[],
    }
}

/// Read a file a [`PdfSource::Path`] names.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
fn read_file(path: &Path) -> std::io::Result<Vec<u8>> {
    std::fs::read(path)
}

/// Read a file a [`PdfSource::Path`] names. A browser has no file system: the path a file
/// picker returns there names bytes Day holds for the picked file, and `FileUrl` reads them.
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
fn read_file(path: &Path) -> std::io::Result<Vec<u8>> {
    day_pieces::FileUrl::new(path.to_string_lossy()).read()
}

/// An open document. It is created, used and dropped on the viewer's worker thread.
pub(crate) struct Document {
    pdf: Pdf,
    /// Each page's index by its object, which is how a destination names a page.
    page_of: BTreeMap<ObjectIdentifier, usize>,
    settings: InterpreterSettings,
}

/// The longest side of an image Hayro draws, in pixels: its canvas counts in 16 bits.
const LONGEST: f64 = 16_384.0;

impl Document {
    /// Open a document with a password (empty for none).
    pub(crate) fn open(source: &PdfSource, password: &str) -> Result<Document, OpenError> {
        let bytes = match source {
            PdfSource::None => return Err(OpenError::Failed(String::new())),
            PdfSource::Path(path) => Arc::new(read_file(path).map_err(|error| {
                OpenError::Failed(format!("The document could not be read: {error}"))
            })?),
            PdfSource::Bytes(bytes) => bytes.clone(),
        };
        let loaded = guarded("opening the document", move || {
            Pdf::new_with_password(bytes, password)
        })
        .ok_or_else(|| OpenError::Failed("The document could not be read.".to_owned()))?;
        let pdf = loaded.map_err(|error| match error {
            LoadPdfError::Decryption(DecryptionError::PasswordProtected) => OpenError::Locked,
            LoadPdfError::Decryption(_) => {
                OpenError::Failed("The document's encryption is not supported.".to_owned())
            }
            LoadPdfError::Invalid => {
                OpenError::Failed("The file is not a PDF document.".to_owned())
            }
        })?;
        let page_of = pdf
            .pages()
            .iter()
            .enumerate()
            .filter_map(|(index, page)| Some((page.raw().obj_id()?, index)))
            .collect();
        Ok(Document {
            pdf,
            page_of,
            settings: settings(),
        })
    }

    pub(crate) fn page_count(&self) -> usize {
        self.pdf.pages().len()
    }

    /// A page's size in points.
    pub(crate) fn page_size(&self, page: usize) -> Size {
        self.pdf.pages().get(page).map_or(Size::ZERO, |page| {
            let (width, height) = page.render_dimensions();
            Size::new(f64::from(width), f64::from(height))
        })
    }

    /// The page drawn at `scale` pixels per point, as an image file Day's decoder reads: all
    /// of it, or the part in `region` (page points from the page's top-left corner).
    pub(crate) fn render(&self, page: usize, scale: f64, region: Option<Rect>) -> Option<Vec<u8>> {
        let pages = self.pdf.pages();
        let page = pages.get(page)?;
        let (width, height) = page.render_dimensions();
        let area =
            region.unwrap_or_else(|| Rect::new(0.0, 0.0, f64::from(width), f64::from(height)));
        let pixels = |points: f64| (points * scale).round().clamp(1.0, LONGEST) as u16;
        let (wide, high) = (pixels(area.size.width), pixels(area.size.height));
        let transform = Affine::translate((-area.origin.x * scale, -area.origin.y * scale))
            * Affine::scale(scale)
            * page.initial_transform(true).to_kurbo();
        guarded("drawing a page", || {
            let mut context = RenderContext::new(wide, high);
            // A cache for this one drawing. Hayro's caches borrow the document and never
            // shrink, so one kept for the document's life would grow with every page seen.
            let cache = RenderCache::new();
            render_into(
                page,
                &cache,
                &self.settings,
                &RenderSettings::default(),
                &mut context,
                transform,
            );
            context.flush();
            let mut pixmap = Pixmap::new(wide, high);
            context.render_with(
                &mut pixmap,
                &mut Resources::default(),
                RasterizerSettings {
                    // Paper is white; a PDF page paints only what is printed on it.
                    target_init: TargetInit::Clear(WHITE),
                    ..Default::default()
                },
            );
            bitmap_file(&pixmap)
        })
    }

    /// The page's text in reading order, with a rectangle for each character.
    pub(crate) fn text(&self, page: usize) -> Option<PageText> {
        let pages = self.pdf.pages();
        let page = pages.get(page)?;
        let (width, height) = page.render_dimensions();
        guarded("reading a page's text", || {
            let cache = InterpreterCache::new();
            let mut context = Context::new(
                page.initial_transform(true).to_kurbo(),
                hayro::kurbo::Rect::new(0.0, 0.0, f64::from(width), f64::from(height)),
                &cache,
                page.xref(),
                self.settings.clone(),
            );
            let mut reader = TextReader::default();
            interpret_page(page, &mut context, &mut reader);
            assemble(&reader.glyphs)
        })
    }

    pub(crate) fn links(&self, page: usize) -> Vec<Link> {
        let pages = self.pdf.pages();
        let Some(page) = pages.get(page) else {
            return Vec::new();
        };
        let to_view = page.initial_transform(true).to_kurbo();
        guarded("reading a page's links", || {
            annotations_of(page)
                .filter(|(_, annotation)| name_of(annotation, "Subtype") == b"Link")
                .filter_map(|(_, annotation)| {
                    let area = view_rect(&annotation, to_view)?;
                    let (page, address) = self.target(&annotation)?;
                    Some(Link {
                        area,
                        page,
                        address,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
    }

    /// The table of contents, each entry followed by the entries under it.
    pub(crate) fn outline(&self) -> Vec<PdfOutlineItem> {
        guarded("reading the table of contents", || {
            let mut items = Vec::new();
            let root = self
                .catalog()
                .and_then(|catalog| catalog.get::<Dict<'_>>("Outlines"))
                .and_then(|outlines| outlines.get::<Dict<'_>>("First"));
            if let Some(first) = root {
                let mut seen = BTreeSet::new();
                self.outline_level(first, 0, &mut seen, &mut items);
            }
            items
        })
        .unwrap_or_default()
    }

    /// The annotations a page carries, less its links and form fields.
    pub(crate) fn annotations(&self, page: usize) -> Vec<Mark> {
        let pages = self.pdf.pages();
        let Some(page) = pages.get(page) else {
            return Vec::new();
        };
        let to_view = page.initial_transform(true).to_kurbo();
        guarded("reading a page's annotations", || {
            annotations_of(page)
                .filter_map(|(position, annotation)| mark(position, &annotation, to_view))
                .collect()
        })
        .unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------------------------
// Page images
// ---------------------------------------------------------------------------------------------

/// The pixels as a BMP file, the one image format every platform's decoder reads that holds
/// pixels as they are, so writing it costs one pass over them and no compression. The page is
/// opaque, so its premultiplied pixels are its colors.
fn bitmap_file(pixmap: &Pixmap) -> Vec<u8> {
    const HEADER: usize = 54;
    let (width, height) = (usize::from(pixmap.width()), usize::from(pixmap.height()));
    let pixels = pixmap.data_as_u8_slice();
    let row = width * 4;
    let mut file = Vec::with_capacity(HEADER + pixels.len());
    file.extend_from_slice(b"BM");
    file.extend_from_slice(&((HEADER + pixels.len()) as u32).to_le_bytes());
    file.extend_from_slice(&[0; 4]);
    file.extend_from_slice(&(HEADER as u32).to_le_bytes());
    // BITMAPINFOHEADER: 40 bytes, one plane, 32 bits a pixel, no compression.
    file.extend_from_slice(&40u32.to_le_bytes());
    file.extend_from_slice(&(width as i32).to_le_bytes());
    file.extend_from_slice(&(height as i32).to_le_bytes());
    file.extend_from_slice(&1u16.to_le_bytes());
    file.extend_from_slice(&32u16.to_le_bytes());
    file.extend_from_slice(&0u32.to_le_bytes());
    file.extend_from_slice(&(pixels.len() as u32).to_le_bytes());
    // 72 pixels to the inch, in pixels to the meter.
    file.extend_from_slice(&2835i32.to_le_bytes());
    file.extend_from_slice(&2835i32.to_le_bytes());
    file.extend_from_slice(&[0; 8]);
    // A BMP's rows run from the bottom up, and its pixels are blue, green, red, alpha.
    for line in pixels.chunks_exact(row.max(1)).rev() {
        for [red, green, blue, _] in line.as_chunks::<4>().0 {
            file.extend_from_slice(&[*blue, *green, *red, 255]);
        }
    }
    file
}

// ---------------------------------------------------------------------------------------------
// Text
// ---------------------------------------------------------------------------------------------

/// How far a glyph's box reaches above and below its baseline, in thousandths of the font
/// size. A document's fonts carry their own figures, and these are close to most of them.
const ASCENT: f64 = 800.0;
const DESCENT: f64 = -210.0;
/// The advance assumed for a glyph whose font gives none.
const ADVANCE: f64 = 500.0;

/// One glyph as the page shows it: the text it stands for and the box it occupies, in page
/// points from the page's top-left corner.
struct Shown {
    text: String,
    rect: Rect,
}

/// A [`Device`] that keeps the text and drops the drawing.
#[derive(Default)]
struct TextReader {
    glyphs: Vec<Shown>,
}

impl Device<'_> for TextReader {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'_>, _: &DrawMode) {}

    fn push_clip_path(&mut self, _: &ClipPath) {}

    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'_>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }

    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, '_>, props: DrawProps<'_>, _: &DrawMode) {
        for glyph in run.glyphs() {
            let Some(text) = glyph.as_unicode() else {
                continue;
            };
            let text = match text {
                BfString::Char(c) => c.to_string(),
                BfString::String(s) => s,
            };
            let advance = match &**glyph {
                Glyph::Outline(outline) => outline.advance_width(),
                Glyph::Type3(drawn) => drawn.advance_width(),
            }
            .map_or(ADVANCE, f64::from);
            // Glyph space counts a thousand units to the font size.
            let placed = props.transform * glyph.transform();
            let corners = [
                (0.0, DESCENT),
                (advance, DESCENT),
                (advance, ASCENT),
                (0.0, ASCENT),
            ]
            .map(|corner| placed * hayro::kurbo::Point::from(corner));
            let Some(rect) = bounds(&corners) else {
                continue;
            };
            self.glyphs.push(Shown { text, rect });
        }
    }

    fn draw_image(&mut self, _: Image<'_, '_>, _: ImageDrawProps<'_>) {}

    fn pop_clip(&mut self) {}

    fn pop_transparency_group(&mut self) {}
}

/// The rectangle around some points, when they are all finite.
fn bounds(points: &[hayro::kurbo::Point]) -> Option<Rect> {
    if points.iter().any(|p| !p.x.is_finite() || !p.y.is_finite()) {
        return None;
    }
    let fold = |pick: fn(&hayro::kurbo::Point) -> f64, start: f64, by: fn(f64, f64) -> f64| {
        points.iter().map(pick).fold(start, by)
    };
    let left = fold(|p| p.x, f64::INFINITY, f64::min);
    let right = fold(|p| p.x, f64::NEG_INFINITY, f64::max);
    let top = fold(|p| p.y, f64::INFINITY, f64::min);
    let bottom = fold(|p| p.y, f64::NEG_INFINITY, f64::max);
    Some(Rect::new(left, top, right - left, bottom - top))
}

/// Whether two glyph boxes sit on one line: each covers the middle of the other's height.
fn on_one_line(a: &Rect, b: &Rect) -> bool {
    let middle = |r: &Rect| r.origin.y + r.size.height / 2.0;
    let holds = |r: &Rect, y: f64| y >= r.origin.y && y <= r.origin.y + r.size.height;
    holds(a, middle(b)) && holds(b, middle(a))
}

/// Turn the glyphs a page shows, in the order its content shows them, into text a reader can
/// select and search: a space where two words stand apart, and a line break where the next
/// glyph starts a new line. A PDF positions glyphs and has neither.
fn assemble(glyphs: &[Shown]) -> PageText {
    let mut text = PageText::default();
    let mut last: Option<Rect> = None;
    for glyph in glyphs {
        let rect = glyph.rect;
        let letters: Vec<char> = glyph
            .text
            .chars()
            .map(|c| if c == '\u{a0}' { ' ' } else { c })
            .filter(|c| !c.is_control())
            .collect();
        if letters.is_empty() {
            continue;
        }
        if let Some(before) = last {
            let right = before.origin.x + before.size.width;
            let gap = rect.origin.x - right;
            let height = rect.size.height.min(before.size.height);
            // A glyph well to the left of where the last one ended begins a new line even
            // at the same height: the next column, or a line that overprints the last.
            let line_goes_on = on_one_line(&before, &rect) && gap > -height;
            let spaced = text.chars.last().is_some_and(|c| c.is_whitespace());
            if !line_goes_on {
                if text.chars.last() != Some(&'\n') {
                    text.chars.push('\n');
                    text.rects
                        .push(Rect::new(right, before.origin.y, 0.0, before.size.height));
                }
            } else if gap > height * 0.18 && !spaced && letters[0] != ' ' {
                text.chars.push(' ');
                text.rects
                    .push(Rect::new(right, rect.origin.y, gap, rect.size.height));
            }
        }
        // A ligature stands for several letters, which share its box evenly.
        let share = rect.size.width / letters.len() as f64;
        for (index, letter) in letters.iter().enumerate() {
            text.chars.push(*letter);
            text.rects.push(Rect::new(
                rect.origin.x + share * index as f64,
                rect.origin.y,
                share,
                rect.size.height,
            ));
        }
        last = Some(rect);
    }
    text
}

// ---------------------------------------------------------------------------------------------
// Annotations, links and the table of contents
// ---------------------------------------------------------------------------------------------

/// A page's annotations with each one's place in the page's list.
fn annotations_of<'a>(page: &Page<'a>) -> impl Iterator<Item = (usize, Dict<'a>)> + use<'a> {
    page.raw()
        .get::<Array<'a>>("Annots")
        .into_iter()
        .flat_map(|list| list.iter::<Object<'a>>().enumerate().collect::<Vec<_>>())
        .filter_map(|(position, object)| Some((position, object.into_dict()?)))
}

/// The name a dictionary holds under `key`, empty when it holds none.
fn name_of(dict: &Dict<'_>, key: &str) -> Vec<u8> {
    dict.get::<hayro::hayro_syntax::object::Name<'_>>(key)
        .map_or_default(|name| name.as_ref().to_vec())
}

/// A rectangle given in the page's own space, as the viewer sees it.
fn to_view_rect(rect: hayro::hayro_syntax::object::Rect, to_view: Affine) -> Option<Rect> {
    let corners = [
        (rect.x0, rect.y0),
        (rect.x1, rect.y0),
        (rect.x1, rect.y1),
        (rect.x0, rect.y1),
    ]
    .map(|corner| to_view * hayro::kurbo::Point::from(corner));
    bounds(&corners)
}

/// Where an annotation sits on the page.
fn view_rect(annotation: &Dict<'_>, to_view: Affine) -> Option<Rect> {
    to_view_rect(
        annotation.get::<hayro::hayro_syntax::object::Rect>("Rect")?,
        to_view,
    )
}

/// An annotation's color: gray, RGB or CMYK by how many numbers it gives.
fn color_of(annotation: &Dict<'_>) -> Option<Color> {
    let parts = annotation.get::<Vec<f64>>("C")?;
    let part = |index: usize| parts.get(index).copied().unwrap_or(0.0).clamp(0.0, 1.0);
    match parts.len() {
        1 => Some(Color::rgba(part(0), part(0), part(0), 1.0)),
        3 => Some(Color::rgba(part(0), part(1), part(2), 1.0)),
        4 => {
            let ink = |index: usize| (1.0 - part(index)) * (1.0 - part(3));
            Some(Color::rgba(ink(0), ink(1), ink(2), 1.0))
        }
        _ => None,
    }
}

/// An annotation as the viewer lists it. Links, form fields and the pop-up windows of notes
/// are not marks a reader made.
fn mark(position: usize, annotation: &Dict<'_>, to_view: Affine) -> Option<Mark> {
    let kind = match name_of(annotation, "Subtype").as_slice() {
        b"Highlight" => PdfAnnotationKind::Highlight,
        b"Underline" | b"Squiggly" => PdfAnnotationKind::Underline,
        b"StrikeOut" => PdfAnnotationKind::Strikethrough,
        b"Text" => PdfAnnotationKind::Note,
        b"Ink" => PdfAnnotationKind::Ink,
        b"FreeText" => PdfAnnotationKind::FreeText,
        b"Link" | b"Popup" | b"Widget" | b"" => return None,
        _ => PdfAnnotationKind::Other,
    };
    let bounds = view_rect(annotation, to_view)?;
    // A markup covers runs of text, each given as the four corners of a quadrilateral.
    let areas = annotation
        .get::<Vec<f64>>("QuadPoints")
        .unwrap_or_default()
        .as_chunks::<8>()
        .0
        .iter()
        .filter_map(|quad| {
            let corners = [
                (quad[0], quad[1]),
                (quad[2], quad[3]),
                (quad[4], quad[5]),
                (quad[6], quad[7]),
            ]
            .map(|corner| to_view * hayro::kurbo::Point::from(corner));
            self::bounds(&corners)
        })
        .collect();
    let text = annotation
        .get::<hayro::hayro_syntax::object::String<'_>>("Contents")
        .map_or_default(|contents| text_string(contents.as_bytes()));
    Some(Mark {
        position,
        kind,
        color: color_of(annotation).unwrap_or(UNCOLORED),
        bounds,
        areas,
        text,
    })
}

/// How many steps a chain of destinations, a name tree or the table of contents is followed
/// before a document is taken to be going in circles.
const DEPTH: usize = 32;
const OUTLINE_ITEMS: usize = 20_000;

impl Document {
    fn catalog(&self) -> Option<Dict<'_>> {
        let xref = self.pdf.xref();
        xref.get::<Dict<'_>>(xref.root_id())
    }

    /// Where a link or an outline item leads: a page of this document, or an address.
    fn target(&self, item: &Dict<'_>) -> Option<(Option<usize>, String)> {
        if let Some(destination) = item.get::<Object<'_>>("Dest") {
            return Some((Some(self.page_at(&destination, 0)?), String::new()));
        }
        let action = item.get::<Dict<'_>>("A")?;
        match name_of(&action, "S").as_slice() {
            b"GoTo" => {
                let destination = action.get::<Object<'_>>("D")?;
                Some((Some(self.page_at(&destination, 0)?), String::new()))
            }
            b"URI" => {
                let address = action.get::<hayro::hayro_syntax::object::String<'_>>("URI")?;
                let address = String::from_utf8_lossy(address.as_bytes())
                    .trim()
                    .to_owned();
                (!address.is_empty()).then_some((None, address))
            }
            _ => None,
        }
    }

    /// The page a destination names: an array that starts with the page, a dictionary that
    /// holds one, or the name of one in the document's list of destinations.
    fn page_at(&self, destination: &Object<'_>, depth: usize) -> Option<usize> {
        if depth > DEPTH {
            return None;
        }
        match destination {
            Object::Array(array) => match array.raw_iter().next()? {
                MaybeRef::Ref(page) => self.page_of.get(&page.into()).copied(),
                // A destination in another document counts its pages instead.
                MaybeRef::NotRef(Object::Number(number)) => {
                    let index = number.as_f64();
                    (index >= 0.0 && (index as usize) < self.page_count()).then_some(index as usize)
                }
                MaybeRef::NotRef(_) => None,
            },
            Object::Dict(dict) => self.page_at(&dict.get::<Object<'_>>("D")?, depth + 1),
            Object::Name(name) => self.named(name.as_ref(), depth),
            Object::String(name) => self.named(name.as_bytes(), depth),
            _ => None,
        }
    }

    /// Look a destination up by name: in the catalog's old dictionary of them, or in its tree.
    fn named(&self, name: &[u8], depth: usize) -> Option<usize> {
        let catalog = self.catalog()?;
        if let Some(found) = catalog
            .get::<Dict<'_>>("Dests")
            .and_then(|all| all.get::<Object<'_>>(name))
        {
            return self.page_at(&found, depth + 1);
        }
        let tree = catalog.get::<Dict<'_>>("Names")?.get::<Dict<'_>>("Dests")?;
        let found = in_name_tree(&tree, name, 0)?;
        self.page_at(&found, depth + 1)
    }

    /// One level of the table of contents: an item, the items under it, then the item after
    /// it.
    fn outline_level(
        &self,
        first: Dict<'_>,
        depth: usize,
        seen: &mut BTreeSet<ObjectIdentifier>,
        items: &mut Vec<PdfOutlineItem>,
    ) {
        let mut next = Some(first);
        while let Some(item) = next {
            // An item listed twice is a loop in a broken document.
            if items.len() >= OUTLINE_ITEMS || item.obj_id().is_some_and(|id| !seen.insert(id)) {
                return;
            }
            let title = item
                .get::<hayro::hayro_syntax::object::String<'_>>("Title")
                .map_or_default(|title| text_string(title.as_bytes()));
            let page = self.target(&item).and_then(|(page, _)| page).unwrap_or(0);
            let title: String = title
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            items.push(PdfOutlineItem {
                title: title.trim().to_owned(),
                page,
                depth,
            });
            if depth < DEPTH
                && let Some(child) = item.get::<Dict<'_>>("First")
            {
                self.outline_level(child, depth + 1, seen, items);
            }
            next = item.get::<Dict<'_>>("Next");
        }
    }
}

/// Find a name in a name tree: a node lists names with their values, or child nodes with the
/// range of names each holds.
fn in_name_tree<'a>(node: &Dict<'a>, name: &[u8], depth: usize) -> Option<Object<'a>> {
    if depth > DEPTH {
        return None;
    }
    if let Some(names) = node.get::<Array<'a>>("Names") {
        let mut entries = names.iter::<Object<'a>>();
        while let (Some(key), Some(value)) = (entries.next(), entries.next()) {
            if let Object::String(key) = key
                && key.as_bytes() == name
            {
                return Some(value);
            }
        }
    }
    let kids = node.get::<Array<'a>>("Kids")?;
    for kid in kids.iter::<Dict<'a>>() {
        let within = kid
            .get::<Array<'a>>("Limits")
            .map(|limits| {
                limits
                    .iter::<hayro::hayro_syntax::object::String<'a>>()
                    .map(|limit| limit.as_bytes().to_vec())
                    .collect::<Vec<_>>()
            })
            .is_none_or(|limits| match limits.as_slice() {
                [least, greatest] => least.as_slice() <= name && name <= greatest.as_slice(),
                _ => true,
            });
        if within && let Some(found) = in_name_tree(&kid, name, depth + 1) {
            return Some(found);
        }
    }
    None
}

/// Read a PDF text string: UTF-16 or UTF-8 when it starts with the mark of one, else the
/// format's own single-byte encoding, which is Latin-1 but for two runs of punctuation.
fn text_string(bytes: &[u8]) -> String {
    let utf16 = |bytes: &[u8], read: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| read(*pair))
            .collect();
        String::from_utf16_lossy(&units)
    };
    match bytes {
        [0xfe, 0xff, rest @ ..] => utf16(rest, u16::from_be_bytes),
        [0xff, 0xfe, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xef, 0xbb, 0xbf, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => bytes.iter().map(|byte| doc_encoded(*byte)).collect(),
    }
}

/// One character of `PDFDocEncoding`.
fn doc_encoded(byte: u8) -> char {
    const LOW: [char; 8] = [
        '\u{2d8}', '\u{2c7}', '\u{2c6}', '\u{2d9}', '\u{2dd}', '\u{2db}', '\u{2da}', '\u{2dc}',
    ];
    const HIGH: [char; 33] = [
        '\u{2022}', '\u{2020}', '\u{2021}', '\u{2026}', '\u{2014}', '\u{2013}', '\u{192}',
        '\u{2044}', '\u{2039}', '\u{203a}', '\u{2212}', '\u{2030}', '\u{201e}', '\u{201c}',
        '\u{201d}', '\u{2018}', '\u{2019}', '\u{201a}', '\u{2122}', '\u{fb01}', '\u{fb02}',
        '\u{141}', '\u{152}', '\u{160}', '\u{178}', '\u{17d}', '\u{131}', '\u{142}', '\u{153}',
        '\u{161}', '\u{17e}', '\u{fffd}', '\u{20ac}',
    ];
    match byte {
        0x18..=0x1f => LOW[usize::from(byte - 0x18)],
        0x80..=0xa0 => HIGH[usize::from(byte - 0x80)],
        _ => char::from(byte),
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use day_spec::{Rect, Size};

    use hayro::hayro_interpret::font::{FontQuery, StandardFont};
    use hayro::hayro_interpret::hayro_cmap::CidFamily;

    use super::{Document, Shown, assemble, cjk_fonts, settings, text_string};
    use crate::viewer::{OpenError, folded};
    use crate::{PdfAnnotationKind, PdfSource};

    fn asset(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("demo/resource/assets")
            .join(name)
    }

    fn sample() -> Document {
        match Document::open(&PdfSource::path(asset("sample.pdf")), "") {
            Ok(document) => document,
            Err(error) => panic!("the sample did not open: {error:?}"),
        }
    }

    #[test]
    fn the_cjk_collections_have_system_fonts_and_the_rest_keep_hayros() {
        for family in [
            CidFamily::AdobeJapan1,
            CidFamily::AdobeGB1,
            CidFamily::AdobeCNS1,
            CidFamily::AdobeKorea1,
        ] {
            assert!(!cjk_fonts(&family).is_empty(), "{family:?}");
        }
        assert_eq!(cjk_fonts(&CidFamily::AdobeIdentity), []);
        let resolve = settings().font_resolver;
        assert!(resolve(&FontQuery::Standard(StandardFont::Helvetica)).is_some());
    }

    /// How often a search for `word` finds it on a page.
    fn found(document: &Document, page: usize, word: &str) -> usize {
        let needle: Vec<char> = word.chars().map(folded).collect();
        document
            .text(page)
            .map_or(0, |text| text.occurrences(&needle).len())
    }

    /// A number a BMP header holds at `at`.
    fn header(image: &[u8], at: usize) -> i32 {
        i32::from_le_bytes([image[at], image[at + 1], image[at + 2], image[at + 3]])
    }

    #[test]
    fn the_sample_has_six_pages_and_one_is_wider() {
        let document = sample();
        assert_eq!(document.page_count(), 6);
        assert_eq!(document.page_size(0), Size::new(612.0, 792.0));
        assert_eq!(document.page_size(5), Size::new(792.0, 432.0));
    }

    #[test]
    fn a_page_is_drawn_at_the_scale_asked_for() {
        let document = sample();
        let whole = document.render(0, 0.5, None).expect("the first page");
        assert_eq!(&whole[..2], b"BM");
        assert_eq!((header(&whole, 18), header(&whole, 22)), (306, 396));
        assert_eq!(whole.len(), 54 + 306 * 396 * 4);
        // The paper is white where nothing is printed: the page's bottom-left corner, which
        // is where a BMP's pixels start.
        assert_eq!(&whole[54..58], [255, 255, 255, 255]);
        // Something is printed: not every pixel is white.
        let (pixels, _) = whole[54..].as_chunks::<4>();
        assert!(pixels.iter().any(|pixel| pixel[..3] != [255, 255, 255]));

        let region = Rect::new(72.0, 72.0, 100.0, 50.0);
        let part = document.render(0, 2.0, Some(region)).expect("a region");
        assert_eq!((header(&part, 18), header(&part, 22)), (200, 100));
    }

    #[test]
    fn text_comes_with_a_rectangle_for_each_character() {
        let document = sample();
        let text = document.text(2).expect("the third page's text");
        assert_eq!(text.chars.len(), text.rects.len());
        assert_eq!(found(&document, 2, "lantern"), 5);
        assert_eq!(found(&document, 0, "lantern"), 0);
        // Every character sits on the page.
        let page = document.page_size(2);
        for rect in &text.rects {
            assert!(rect.origin.x >= 0.0 && rect.origin.x + rect.size.width <= page.width);
            assert!(rect.origin.y >= 0.0 && rect.origin.y + rect.size.height <= page.height);
        }
    }

    #[test]
    fn words_are_set_apart_and_lines_are_broken() {
        let glyph = |text: &str, x: f64, y: f64| Shown {
            text: text.to_owned(),
            rect: Rect::new(x, y, 6.0, 10.0),
        };
        let text = assemble(&[
            glyph("a", 10.0, 10.0),
            glyph("b", 16.0, 10.0),
            // A gap wider than a fifth of the line's height sets a word apart.
            glyph("c", 26.0, 10.0),
            // The next line.
            glyph("d", 10.0, 24.0),
            // A ligature is two letters in one box.
            glyph("fi", 16.0, 24.0),
        ]);
        assert_eq!(text.chars.iter().collect::<String>(), "ab c\ndfi");
        assert_eq!(text.chars.len(), text.rects.len());
        assert_eq!(text.rects[6], Rect::new(16.0, 24.0, 3.0, 10.0));
        assert_eq!(text.rects[7], Rect::new(19.0, 24.0, 3.0, 10.0));
    }

    #[test]
    fn the_outline_lists_the_chapters() {
        let document = sample();
        let outline = document.outline();
        assert_eq!(outline.len(), 13);
        assert_eq!(outline[0].depth, 0);
        assert!(outline.iter().any(|item| item.depth == 1));
        assert!(outline.iter().all(|item| item.page < 6));
        assert!(outline.iter().all(|item| !item.title.is_empty()));
    }

    #[test]
    fn the_first_page_links_to_the_chapters_and_to_the_web() {
        let document = sample();
        let links = document.links(0);
        let mut pages: Vec<usize> = links.iter().filter_map(|link| link.page).collect();
        pages.sort_unstable();
        assert_eq!(pages, [1, 2, 3, 4, 5]);
        assert!(
            links
                .iter()
                .any(|link| link.address.contains("daybrite.dev"))
        );
    }

    #[test]
    fn the_sample_carries_a_highlight_and_a_note() {
        let document = sample();
        let marks: Vec<PdfAnnotationKind> = (0..document.page_count())
            .flat_map(|page| document.annotations(page))
            .map(|mark| mark.kind)
            .collect();
        assert!(marks.contains(&PdfAnnotationKind::Highlight));
        assert!(marks.contains(&PdfAnnotationKind::Note));
    }

    #[test]
    fn a_protected_document_wants_its_password() {
        let locked = PdfSource::path(asset("locked.pdf"));
        assert!(matches!(
            Document::open(&locked, ""),
            Err(OpenError::Locked)
        ));
        assert!(matches!(
            Document::open(&locked, "night"),
            Err(OpenError::Locked)
        ));
        let Ok(document) = Document::open(&locked, "day") else {
            panic!("the password did not open the document");
        };
        assert_eq!(document.page_count(), 6);
        assert_eq!(found(&document, 2, "lantern"), 5);
    }

    #[test]
    fn a_document_held_in_memory_opens_without_a_file() {
        let bytes = std::fs::read(asset("sample.pdf")).expect("the sample is read");
        let Ok(document) = Document::open(&PdfSource::bytes(bytes), "") else {
            panic!("the bytes did not open");
        };
        assert_eq!(document.page_count(), 6);
    }

    #[test]
    fn a_file_that_is_not_a_pdf_says_why() {
        let Err(OpenError::Failed(message)) =
            Document::open(&PdfSource::path(asset("../../Cargo.toml")), "")
        else {
            panic!("a manifest opened as a document");
        };
        assert_ne!(message, "");
    }

    #[test]
    fn text_strings_are_read_in_their_encoding() {
        assert_eq!(text_string(b"Plain"), "Plain");
        assert_eq!(
            text_string(&[0xfe, 0xff, 0x00, 0x41, 0x20, 0x14]),
            "A\u{2014}"
        );
        assert_eq!(text_string(&[0xef, 0xbb, 0xbf, 0xc3, 0xa9]), "\u{e9}");
        // The format's own encoding: a bullet, a dash, and Latin-1 above them.
        assert_eq!(text_string(&[0x80, 0x84, 0xe9]), "\u{2022}\u{2014}\u{e9}");
    }
}
