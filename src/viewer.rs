// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

//! The viewer: a PDF viewer drawn on a Day `canvas`. Hayro reads the document and draws its
//! pages (`src/document.rs`), and everything a reader sees and does is here: laying pages out,
//! scrolling and zooming, selecting text, searching, and following links.
//!
//! The piece (`src/lib.rs`) hands the viewer [`Command`]s and takes its [`Report`]s, which it
//! carries to the app's bindings.
//!
//! A document lives on a worker thread, because drawing a page takes long enough to stall
//! scrolling. The UI thread keeps what it needs to draw and hit-test: page sizes, page images,
//! and the text of the pages in view. It asks the worker for the rest through a job queue,
//! and the worker answers through `day_reactive::on_main`. The web has one thread, so there
//! the same worker takes one job from the queue each time the page's event loop comes around.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use day_core::frame::{FrameClock, FrameHandle};
use day_core::{Bitmap, BuildCx, Piece, RNode};
use day_pieces::{Decorate, Dimension, Drag, Draw, Pan, Pinch, canvas};
use day_reactive::{Scope, Signal, Trigger};
use day_spec::{
    Color, Cursor, DragPhase, Ink, Key, KeyEvent, KeyPhase, Point, PointerKind, Rect, Shape, Size,
    SystemColor,
};

use crate::document::Document;
use crate::{
    Command, PdfAnnotation, PdfAnnotationId, PdfAnnotationKind, PdfLayout, PdfMatches,
    PdfOutlineItem, PdfSource, PdfZoom, Report, ReportFn, Start,
};

// ---------------------------------------------------------------------------------------------
// What the viewer reads from a document
// ---------------------------------------------------------------------------------------------

/// A page's text in reading order, with a rectangle for each character in page points from
/// the page's top-left corner.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct PageText {
    pub chars: Vec<char>,
    pub rects: Vec<Rect>,
}

/// A link on a page: where it sits, and the page or the address it leads to.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Link {
    pub area: Rect,
    pub page: Option<usize>,
    pub address: String,
}

/// An annotation as the document holds it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Mark {
    /// Where it sits in the page's own list.
    pub position: usize,
    pub kind: PdfAnnotationKind,
    pub color: Color,
    pub bounds: Rect,
    /// The runs of text a markup covers; empty for other kinds.
    pub areas: Vec<Rect>,
    /// Its comment.
    pub text: String,
}

/// Why a document did not open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OpenError {
    /// It wants a password, or the one given is wrong.
    Locked,
    Failed(String),
}

// ---------------------------------------------------------------------------------------------
// Geometry: where pages sit, pure of any state
// ---------------------------------------------------------------------------------------------

/// The space around the pages and between them, in Day points.
const MARGIN: f64 = 12.0;
const GAP: f64 = 12.0;

/// Where the pages sit at one scale. `frames` are in the scrolled content's own space; a page
/// a paged layout is not showing has none.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Geometry {
    /// Day points per page point.
    pub scale: f64,
    pub frames: Vec<Option<Rect>>,
    /// The size of everything that scrolls, never smaller than the view.
    pub content: Size,
}

/// The rows of pages a layout shows, each a range of page indexes.
fn rows(count: usize, layout: PdfLayout, current: usize) -> Vec<(usize, usize)> {
    let columns = layout.columns();
    if count == 0 {
        return Vec::new();
    }
    if layout.is_continuous() {
        (0..count)
            .step_by(columns)
            .map(|first| (first, (first + columns).min(count)))
            .collect()
    } else {
        let first = row_start(current.min(count - 1), layout);
        vec![(first, (first + columns).min(count))]
    }
}

/// The first page of the row a page sits in.
fn row_start(page: usize, layout: PdfLayout) -> usize {
    page - page % layout.columns()
}

/// How many places a row has across: the layout's columns, or one for a document of a single
/// page, which has no facing page to leave room for.
fn places(count: usize, layout: PdfLayout) -> usize {
    layout.columns().min(count.max(1))
}

/// The width of one place in a row, in page points: its widest page. Facing pages meet in the
/// middle of the view, so each side gets this much, and a last page on its own keeps the left
/// side at the size its neighbors above have.
fn place_width(pages: &[Size], (first, end): (usize, usize)) -> f64 {
    pages[first..end]
        .iter()
        .map(|p| p.width)
        .fold(0.0, f64::max)
}

/// The scale a zoom setting means for these pages in this view.
pub(crate) fn scale_for(
    pages: &[Size],
    layout: PdfLayout,
    zoom: PdfZoom,
    view: Size,
    current: usize,
) -> f64 {
    let fitted = match zoom {
        PdfZoom::Scale(scale) => scale,
        PdfZoom::FitWidth | PdfZoom::FitPage => {
            let rows = rows(pages.len(), layout, current);
            let places = places(pages.len(), layout);
            let gaps = GAP * (places - 1) as f64;
            let room = (view.width - 2.0 * MARGIN - gaps).max(1.0);
            let widest = rows
                .iter()
                .map(|&row| place_width(pages, row) * places as f64)
                .fold(0.0, f64::max);
            if widest <= 0.0 {
                return 1.0;
            }
            let mut scale = room / widest;
            if zoom == PdfZoom::FitPage {
                let first = row_start(current.min(pages.len() - 1), layout);
                let end = (first + layout.columns()).min(pages.len());
                let tallest = pages[first..end]
                    .iter()
                    .map(|p| p.height)
                    .fold(0.0, f64::max);
                if tallest > 0.0 {
                    scale = scale.min((view.height - 2.0 * MARGIN).max(1.0) / tallest);
                }
            }
            scale
        }
    };
    fitted.clamp(PdfZoom::MIN_SCALE, PdfZoom::MAX_SCALE)
}

/// Lay the pages out at a scale. One column centers each page; two columns share the middle,
/// so a last page on its own keeps the left place.
pub(crate) fn lay_out(
    pages: &[Size],
    layout: PdfLayout,
    scale: f64,
    view: Size,
    current: usize,
) -> Geometry {
    let rows = rows(pages.len(), layout, current);
    let places = places(pages.len(), layout);
    let width_of = |&row: &(usize, usize)| {
        place_width(pages, row) * scale * places as f64 + GAP * (places - 1) as f64
    };
    let height_of = |&(first, end): &(usize, usize)| {
        pages[first..end]
            .iter()
            .map(|p| p.height * scale)
            .fold(0.0, f64::max)
    };
    let widest = rows.iter().map(width_of).fold(0.0, f64::max);
    let content_width = (widest + 2.0 * MARGIN).max(view.width);
    let mut frames = vec![None; pages.len()];
    let mut y = MARGIN;
    // A page (or spread) shorter than the view sits in its middle.
    if !layout.is_continuous()
        && let Some(row) = rows.first()
    {
        y = y.max((view.height - height_of(row)) / 2.0);
    }
    let middle = content_width / 2.0;
    for row in &rows {
        let row_height = height_of(row);
        for page in row.0..row.1 {
            let size = Size::new(pages[page].width * scale, pages[page].height * scale);
            let x = if places == 1 {
                middle - size.width / 2.0
            } else if page == row.0 {
                middle - GAP / 2.0 - size.width
            } else {
                middle + GAP / 2.0
            };
            frames[page] = Some(Rect::new(
                x,
                y + (row_height - size.height) / 2.0,
                size.width,
                size.height,
            ));
        }
        y += row_height + GAP;
    }
    let content_height = if rows.is_empty() {
        view.height
    } else {
        (y - GAP + MARGIN).max(view.height)
    };
    Geometry {
        scale,
        frames,
        content: Size::new(content_width, content_height),
    }
}

impl Geometry {
    /// The pages with a frame, in order.
    fn shown(&self) -> impl Iterator<Item = (usize, Rect)> + '_ {
        self.frames
            .iter()
            .enumerate()
            .filter_map(|(page, frame)| frame.map(|frame| (page, frame)))
    }

    /// The page under a place in the content, and the point on it in page points.
    fn locate(&self, at: Point) -> Option<(usize, Point)> {
        self.shown()
            .find(|(_, frame)| contains(frame, at))
            .map(|(page, frame)| (page, self.point_on(&frame, at)))
    }

    /// The page nearest a place in the content, and the point on it (which may lie off the
    /// page's edge).
    fn nearest(&self, at: Point) -> Option<(usize, Point)> {
        self.shown()
            .min_by(|(_, a), (_, b)| distance(a, at).total_cmp(&distance(b, at)))
            .map(|(page, frame)| (page, self.point_on(&frame, at)))
    }

    fn point_on(&self, frame: &Rect, at: Point) -> Point {
        Point::new(
            (at.x - frame.origin.x) / self.scale,
            (at.y - frame.origin.y) / self.scale,
        )
    }

    /// A rectangle on a page, in the content's space.
    fn rect_on(&self, page: usize, rect: &Rect) -> Option<Rect> {
        self.frames.get(page).copied().flatten().map(|frame| {
            Rect::new(
                frame.origin.x + rect.origin.x * self.scale,
                frame.origin.y + rect.origin.y * self.scale,
                rect.size.width * self.scale,
                rect.size.height * self.scale,
            )
        })
    }
}

fn contains(rect: &Rect, at: Point) -> bool {
    at.x >= rect.min_x() && at.x < rect.max_x() && at.y >= rect.min_y() && at.y < rect.max_y()
}

fn intersects(a: &Rect, b: &Rect) -> bool {
    a.min_x() < b.max_x() && b.min_x() < a.max_x() && a.min_y() < b.max_y() && b.min_y() < a.max_y()
}

/// The part two rectangles share.
fn intersection(a: &Rect, b: &Rect) -> Option<Rect> {
    let (x, y) = (a.min_x().max(b.min_x()), a.min_y().max(b.min_y()));
    let (right, bottom) = (a.max_x().min(b.max_x()), a.max_y().min(b.max_y()));
    (right > x && bottom > y).then(|| Rect::new(x, y, right - x, bottom - y))
}

/// Whether `outer` holds all of `inner`, to within a hundredth of a point.
fn covers(outer: &Rect, inner: &Rect) -> bool {
    const SLACK: f64 = 0.01;
    outer.min_x() <= inner.min_x() + SLACK
        && outer.min_y() <= inner.min_y() + SLACK
        && outer.max_x() >= inner.max_x() - SLACK
        && outer.max_y() >= inner.max_y() - SLACK
}

/// How far a point lies outside a rectangle; zero inside it.
fn distance(rect: &Rect, at: Point) -> f64 {
    let dx = (rect.min_x() - at.x).max(at.x - rect.max_x()).max(0.0);
    let dy = (rect.min_y() - at.y).max(at.y - rect.max_y()).max(0.0);
    dx.hypot(dy)
}

fn union(a: &Rect, b: &Rect) -> Rect {
    let x = a.min_x().min(b.min_x());
    let y = a.min_y().min(b.min_y());
    Rect::new(
        x,
        y,
        a.max_x().max(b.max_x()) - x,
        a.max_y().max(b.max_y()) - y,
    )
}

/// Where the view is scrolled to, in a form that holds through a change of scale or size: the
/// point `at` of page `page` sits at the place `lead` in the view.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Position {
    pub page: usize,
    pub at: Point,
    pub lead: Point,
}

impl Position {
    /// The top of a page, under the margin.
    fn top_of(page: usize) -> Position {
        Position {
            page,
            at: Point::ZERO,
            lead: Point::new(0.0, MARGIN),
        }
    }

    /// The scroll offset this position means, kept inside the content.
    pub(crate) fn offset(&self, geometry: &Geometry, view: Size) -> Point {
        let frame = geometry
            .frames
            .get(self.page)
            .copied()
            .flatten()
            .or_else(|| geometry.shown().next().map(|(_, frame)| frame))
            .unwrap_or(Rect::ZERO);
        clamp_offset(
            Point::new(
                frame.origin.x + self.at.x * geometry.scale - self.lead.x,
                frame.origin.y + self.at.y * geometry.scale - self.lead.y,
            ),
            geometry,
            view,
        )
    }

    /// The position a scroll offset means, anchored at the view's top-left corner to the first
    /// page that reaches below it.
    pub(crate) fn at_offset(offset: Point, geometry: &Geometry) -> Position {
        let anchor = geometry
            .shown()
            .find(|(_, frame)| frame.max_y() > offset.y)
            .or_else(|| geometry.shown().last());
        match anchor {
            Some((page, frame)) => Position {
                page,
                at: geometry.point_on(&frame, offset),
                lead: Point::ZERO,
            },
            None => Position::top_of(0),
        }
    }
}

fn clamp_offset(offset: Point, geometry: &Geometry, view: Size) -> Point {
    Point::new(
        offset
            .x
            .clamp(0.0, (geometry.content.width - view.width).max(0.0)),
        offset
            .y
            .clamp(0.0, (geometry.content.height - view.height).max(0.0)),
    )
}

/// Whether half of a page's height is in view.
fn half_in_view(frame: &Rect, offset: Point, view: Size) -> bool {
    let seen = (offset.y + view.height).min(frame.max_y()) - offset.y.max(frame.min_y());
    seen >= frame.size.height / 2.0
}

/// The page a reader would say they are on in a scrolling layout. At the end of the document
/// that is the last row of pages, so scrolling can always reach the last page number. Before
/// the end it is the first page with half of itself in view, which is the page at the top of
/// the view even when the pages are short enough for several to show. When no page has that
/// much in view (one magnified past twice the view's height), it is the page across the
/// middle of the view.
fn page_in_view(geometry: &Geometry, layout: PdfLayout, offset: Point, view: Size) -> usize {
    let last = geometry.shown().last().map_or(0, |(page, _)| page);
    let range = geometry.content.height - view.height;
    if range > 0.5 && offset.y >= range - 0.5 {
        return row_start(last, layout);
    }
    let middle = offset.y + view.height / 2.0;
    geometry
        .shown()
        .find(|(_, frame)| half_in_view(frame, offset, view))
        .or_else(|| {
            geometry
                .shown()
                .find(|(_, frame)| frame.max_y() + GAP / 2.0 > middle)
        })
        .map_or(last, |(page, _)| page)
}

/// Whether a page a jump named is still the one to report: half of it is in view, or it is
/// across the middle of the view.
fn still_in_view(geometry: &Geometry, page: usize, offset: Point, view: Size) -> bool {
    let Some(frame) = geometry.frames.get(page).copied().flatten() else {
        return false;
    };
    let middle = offset.y + view.height / 2.0;
    half_in_view(&frame, offset, view) || (frame.min_y() <= middle && middle <= frame.max_y())
}

// ---------------------------------------------------------------------------------------------
// Text: carets, runs and searching, over a page's characters
// ---------------------------------------------------------------------------------------------

/// A character as a search compares it: lower case, and any white space a space.
pub(crate) fn folded(c: char) -> char {
    if c.is_whitespace() {
        ' '
    } else {
        c.to_lowercase().next().unwrap_or(c)
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '\''
}

fn same_line(a: &Rect, b: &Rect) -> bool {
    let overlap = a.max_y().min(b.max_y()) - a.min_y().max(b.min_y());
    overlap > 0.5 * a.size.height.min(b.size.height)
}

impl PageText {
    fn drawn(&self, index: usize) -> Option<&Rect> {
        self.rects
            .get(index)
            .filter(|rect| rect.size.width > 0.0 && rect.size.height > 0.0)
    }

    /// The character under a point.
    pub(crate) fn char_at(&self, at: Point) -> Option<usize> {
        (0..self.chars.len()).find(|&index| self.drawn(index).is_some_and(|r| contains(r, at)))
    }

    /// The place between characters nearest a point: an index from 0 to the text's length.
    pub(crate) fn caret_at(&self, at: Point) -> Option<usize> {
        // The nearest character on the nearest line: a line the point is level with counts as
        // no distance away, so a press in a margin picks the line beside it.
        let (index, rect) = (0..self.chars.len())
            .filter_map(|index| self.drawn(index).map(|rect| (index, rect)))
            .min_by(|(_, a), (_, b)| {
                let key = |rect: &Rect| {
                    let dy = (rect.min_y() - at.y).max(at.y - rect.max_y()).max(0.0);
                    let dx = (rect.min_x() - at.x).max(at.x - rect.max_x()).max(0.0);
                    (dy, dx)
                };
                let (a, b) = (key(a), key(b));
                a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1))
            })?;
        Some(if at.x > rect.center().x {
            index + 1
        } else {
            index
        })
    }

    /// The word around a character, as a range.
    pub(crate) fn word_at(&self, index: usize) -> (usize, usize) {
        if !self.chars.get(index).copied().is_some_and(is_word) {
            return (index, (index + 1).min(self.chars.len()));
        }
        let start = (0..index)
            .rev()
            .find(|&i| !is_word(self.chars[i]))
            .map_or(0, |i| i + 1);
        let end = (index..self.chars.len())
            .find(|&i| !is_word(self.chars[i]))
            .unwrap_or(self.chars.len());
        (start, end)
    }

    /// The rectangles that cover a range of characters, one for each line it touches.
    pub(crate) fn line_rects(&self, from: usize, to: usize) -> Vec<Rect> {
        let mut lines: Vec<Rect> = Vec::new();
        for index in from..to.min(self.chars.len()) {
            let Some(rect) = self.drawn(index) else {
                continue;
            };
            match lines.last_mut() {
                Some(line) if same_line(line, rect) && rect.min_x() >= line.min_x() - 1.0 => {
                    *line = union(line, rect);
                }
                _ => lines.push(*rect),
            }
        }
        lines
    }

    pub(crate) fn string(&self, from: usize, to: usize) -> String {
        let to = to.min(self.chars.len());
        self.chars[from.min(to)..to].iter().collect()
    }

    /// Where `needle` (already [`folded`]) occurs, as ranges that do not overlap.
    pub(crate) fn occurrences(&self, needle: &[char]) -> Vec<(usize, usize)> {
        let mut found = Vec::new();
        if needle.is_empty() || needle.len() > self.chars.len() {
            return found;
        }
        let hay: Vec<char> = self.chars.iter().map(|c| folded(*c)).collect();
        let mut at = 0;
        while at + needle.len() <= hay.len() {
            if hay[at..at + needle.len()] == *needle {
                found.push((at, at + needle.len()));
                at += needle.len();
            } else {
                at += 1;
            }
        }
        found
    }

    /// The text whose characters sit in any of `areas`: what a markup covers.
    pub(crate) fn covered(&self, areas: &[Rect]) -> String {
        let mut text = String::new();
        let mut gap = false;
        for (index, c) in self.chars.iter().enumerate() {
            let inside = self
                .drawn(index)
                .is_some_and(|rect| areas.iter().any(|area| contains(area, rect.center())));
            if inside {
                if gap && !text.is_empty() && !text.ends_with(' ') {
                    text.push(' ');
                }
                gap = false;
                text.push(if c.is_whitespace() { ' ' } else { *c });
            } else if !text.is_empty() {
                gap = true;
            }
        }
        text.trim().to_owned()
    }
}

// ---------------------------------------------------------------------------------------------
// The worker: the thread a document lives on
// ---------------------------------------------------------------------------------------------

/// A place a search matched.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Match {
    pub page: usize,
    pub start: usize,
    pub end: usize,
    pub rects: Vec<Rect>,
    pub text: String,
}

enum Job {
    Open {
        serial: u64,
        source: PdfSource,
        password: String,
    },
    Close,
    Render {
        serial: u64,
        page: usize,
        scale: f64,
        region: Option<Rect>,
    },
    Text {
        serial: u64,
        page: usize,
    },
    Find {
        serial: u64,
        find: u64,
        query: String,
    },
    Stop,
}

impl Job {
    fn serial(&self) -> u64 {
        match self {
            Job::Open { serial, .. }
            | Job::Render { serial, .. }
            | Job::Text { serial, .. }
            | Job::Find { serial, .. } => *serial,
            Job::Close | Job::Stop => 0,
        }
    }
}

enum Reply {
    Opened {
        serial: u64,
        sizes: Vec<Size>,
        outline: Vec<PdfOutlineItem>,
    },
    Locked {
        serial: u64,
    },
    Failed {
        serial: u64,
        message: String,
    },
    /// A page's image, whole or of a region; empty when the page could not be drawn.
    Page {
        serial: u64,
        page: usize,
        scale: f64,
        region: Option<Rect>,
        image: Vec<u8>,
    },
    Text {
        serial: u64,
        page: usize,
        text: PageText,
        links: Vec<Link>,
    },
    /// The annotations the document carries.
    Marks {
        serial: u64,
        list: Vec<PdfAnnotation>,
    },
    Found {
        serial: u64,
        find: u64,
        matches: Vec<Match>,
    },
}

/// The jobs waiting for the worker. The UI thread drops the ones a newer state made pointless
/// (a page scrolled out of view, a superseded search) before the worker reaches them.
struct Queue {
    jobs: Mutex<VecDeque<Job>>,
    wake: Condvar,
    /// The newest search; an older one stops between pages.
    find: AtomicU64,
}

impl Queue {
    fn push(&self, job: Job) {
        self.jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(job);
        self.wake.notify_one();
    }

    /// Queue a job. A page image asked for again replaces the one still waiting: only the
    /// newest scale or region is worth drawing.
    fn push_newest(&self, job: Job) {
        if let Job::Render { page, region, .. } = &job {
            let (page, detail) = (*page, region.is_some());
            self.jobs
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(|waiting| {
                    !matches!(waiting, Job::Render { page: p, region: r, .. }
                        if *p == page && r.is_some() == detail)
                });
        }
        self.push(job);
    }

    /// Drop the waiting page work `keep` does not want.
    fn prune(&self, keep: impl Fn(usize) -> bool) {
        self.jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|job| match job {
                Job::Render { page, .. } | Job::Text { page, .. } => keep(*page),
                _ => true,
            });
    }

    /// The next job, waiting until there is one.
    #[cfg(not(any(target_arch = "wasm32", test)))]
    fn take(&self) -> Job {
        let mut jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(job) = jobs.pop_front() {
                return job;
            }
            jobs = self.wake.wait(jobs).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// The next job, if one is waiting.
    #[cfg(any(target_arch = "wasm32", test))]
    fn next(&self) -> Option<Job> {
        self.jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
    }
}

/// The annotations of every page that has any. A markup with no comment of its own lists the
/// text it covers.
fn annotations(document: &Document) -> Vec<PdfAnnotation> {
    let mut list = Vec::new();
    for page in 0..document.page_count() {
        let marks = document.annotations(page);
        let needs_text = marks
            .iter()
            .any(|mark| mark.text.is_empty() && !mark.areas.is_empty());
        let text = needs_text.then(|| document.text(page)).flatten();
        for mark in marks {
            let words = if mark.text.is_empty() {
                text.as_ref()
                    .map_or_else(String::new, |text| text.covered(&mark.areas))
            } else {
                mark.text
            };
            list.push(PdfAnnotation {
                id: PdfAnnotationId {
                    page,
                    position: mark.position,
                },
                page,
                kind: mark.kind,
                color: mark.color,
                bounds: mark.bounds,
                text: words.trim().to_owned(),
            });
        }
    }
    list
}

fn search(document: &Document, query: &str, find: u64, queue: &Queue) -> Option<Vec<Match>> {
    let needle: Vec<char> = query.chars().map(folded).collect();
    let mut matches = Vec::new();
    for page in 0..document.page_count() {
        if queue.find.load(Ordering::Relaxed) != find {
            return None;
        }
        let Some(text) = document.text(page) else {
            continue;
        };
        for (start, end) in text.occurrences(&needle) {
            matches.push(Match {
                page,
                start,
                end,
                rects: text.line_rects(start, end),
                text: text.string(start, end),
            });
        }
    }
    Some(matches)
}

/// What carries out the jobs: one document at a time, jobs in the order they were asked for.
#[derive(Default)]
struct Worker {
    /// The open document, with the serial of the request that opened it.
    open: Option<(u64, Document)>,
}

impl Worker {
    /// Carry out one job and post what it answers. `false` once the worker is told to stop.
    fn run(&mut self, job: Job, queue: &Queue, post: &dyn Fn(Reply)) -> bool {
        match job {
            Job::Stop => return false,
            Job::Close => self.open = None,
            Job::Open {
                serial,
                source,
                password,
            } => {
                self.open = None;
                match Document::open(&source, &password) {
                    Ok(document) => {
                        let count = document.page_count();
                        post(Reply::Opened {
                            serial,
                            sizes: (0..count).map(|page| document.page_size(page)).collect(),
                            outline: document.outline(),
                        });
                        post(Reply::Marks {
                            serial,
                            list: annotations(&document),
                        });
                        self.open = Some((serial, document));
                    }
                    Err(OpenError::Locked) => post(Reply::Locked { serial }),
                    Err(OpenError::Failed(message)) => post(Reply::Failed { serial, message }),
                }
            }
            job => {
                let Some((serial, document)) = self.open.as_ref() else {
                    return true;
                };
                if job.serial() != *serial {
                    return true;
                }
                let serial = *serial;
                match job {
                    Job::Render {
                        page,
                        scale,
                        region,
                        ..
                    } => post(Reply::Page {
                        serial,
                        page,
                        scale,
                        region,
                        image: document.render(page, scale, region).unwrap_or_default(),
                    }),
                    Job::Text { page, .. } => post(Reply::Text {
                        serial,
                        page,
                        text: document.text(page).unwrap_or_default(),
                        links: document.links(page),
                    }),
                    Job::Find { find, query, .. } => {
                        if let Some(matches) = search(document, &query, find, queue) {
                            post(Reply::Found {
                                serial,
                                find,
                                matches,
                            });
                        }
                    }
                    Job::Open { .. } | Job::Close | Job::Stop => {}
                }
            }
        }
        true
    }
}

// ---------------------------------------------------------------------------------------------
// The viewer: state on the UI thread
// ---------------------------------------------------------------------------------------------

/// What is painted behind the pages, and over them.
const BACKDROP: Ink = Ink::adaptive(
    Color::rgba(0.88, 0.88, 0.89, 1.0),
    Color::rgba(0.16, 0.16, 0.17, 1.0),
);
const PAGE_EDGE: Color = Color::rgba(0.0, 0.0, 0.0, 0.18);
const MATCH: Color = Color::rgba(1.0, 0.84, 0.0, 0.40);
const CURRENT_MATCH: Color = Color::rgba(1.0, 0.55, 0.0, 0.55);
const THUMB: Color = Color::rgba(0.45, 0.45, 0.47, 0.55);

/// The scroll thumb: how wide it draws, and how wide a strip takes a drag.
const THUMB_WIDTH: f64 = 6.0;
const THUMB_STRIP: f64 = 16.0;
const THUMB_MIN: f64 = 32.0;

/// The longest side of a whole page's image, in pixels. A page that wants more (a deep zoom,
/// a very large window) keeps an image this size and gets the part in view drawn over it at
/// full sharpness, so the images a viewer holds grow with its window and not with the zoom.
const PAGE_LIMIT: f64 = 2200.0;
/// The longest side of the image of the part in view, in pixels.
const DETAIL_LIMIT: f64 = 4096.0;
/// A page image is drawn again when the scale it was drawn at is this far off.
const TILE_TOLERANCE: f64 = 0.02;
/// How far a paged layout is pushed past its edge before it turns the page.
const TURN_DISTANCE: f64 = 90.0;
/// How long, in seconds, a second press at one place or a second push past a page's edge
/// counts as the first one again.
const REPEAT_SECS: f64 = 0.35;
/// A glide after a finger lets go: the share of its speed it loses each second, as an
/// exponent, and the speed in points a second at which it stops.
const GLIDE_DRAG: f64 = 2.0;
const GLIDE_SLOWEST: f64 = 30.0;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Phase {
    Empty,
    Loading,
    Ready,
    Locked,
    Failed(String),
}

struct Tile {
    /// The pixels-per-point it was drawn at.
    scale: f64,
    /// The part of the page it shows, in page points; `None` for the whole page.
    region: Option<Rect>,
    bitmap: Bitmap,
}

/// The selected text: a range from one caret to another, the runs it covers and its words.
#[derive(Clone, Debug, PartialEq)]
struct Selection {
    from: (usize, usize),
    to: (usize, usize),
    rects: Vec<(usize, Rect)>,
    text: String,
}

/// What a drag in progress is doing.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Dragging {
    Nothing,
    /// Selecting text from this caret.
    Text((usize, usize)),
    /// Moving the scroll thumb, held this far below its top.
    Thumb(f64),
    /// A finger moving the pages, which have followed it this far.
    Scroll(Point),
}

/// What a change wants done once the state is no longer borrowed: reports to the app, jobs
/// for the worker, a redraw.
#[derive(Default)]
struct Out {
    reports: Vec<Report>,
    jobs: Vec<Job>,
    /// Page work the worker need not do any more: keep only these pages.
    keep: Option<(usize, usize)>,
    redraw: bool,
    copy: Option<String>,
}

impl Out {
    fn report(&mut self, report: Report) {
        self.reports.push(report);
    }
}

struct State {
    device: f64,
    serial: u64,
    phase: Phase,
    source: PdfSource,
    password: String,
    pages: Vec<Size>,
    /// The annotations the document carries, which is where a command finds one by its id.
    marks: Vec<PdfAnnotation>,
    layout: PdfLayout,
    zoom: PdfZoom,
    position: Position,
    current: usize,
    /// The page a jump named. It stays the page in view until the reader scrolls or it leaves
    /// the view, so a jump to a page reports that page even where the document's end keeps
    /// the page from reaching the top of the view.
    pinned: Option<usize>,
    /// A page asked for before the document was open.
    pending_page: Option<usize>,
    /// Each page near the view, whole, at no more than [`PAGE_LIMIT`].
    tiles: BTreeMap<usize, Tile>,
    /// The part in view of each page that wants more pixels than its whole image has.
    details: BTreeMap<usize, Tile>,
    /// Page images asked of the worker and not back yet, with the scale asked for.
    asked: BTreeMap<usize, f64>,
    details_asked: BTreeMap<usize, (Rect, f64)>,
    failed: BTreeSet<usize>,
    texts: BTreeMap<usize, Rc<PageText>>,
    links: BTreeMap<usize, Vec<Link>>,
    texts_asked: BTreeSet<usize>,
    selection: Option<Selection>,
    /// The page Select All was asked for before its text arrived. The selection is made when
    /// the text does, while that page is still the one in view.
    select_all: Option<usize>,
    query: String,
    find: u64,
    searching: bool,
    matches: Vec<Match>,
    current_match: Option<usize>,
    dragging: Dragging,
    /// The scale a pinch began at.
    pinch: Option<f64>,
    /// The last press handled as a click, so a toolkit that reports one press as both a tap
    /// and a drag that never moved acts on it once.
    clicked: Option<(f64, Point)>,
    /// How far a paged layout has been pushed past its edge, and when it last turned.
    push: f64,
    turned: Option<f64>,
}

impl State {
    fn new(device: f64) -> State {
        State {
            device,
            serial: 0,
            phase: Phase::Empty,
            source: PdfSource::None,
            password: String::new(),
            pages: Vec::new(),
            marks: Vec::new(),
            layout: PdfLayout::Continuous,
            zoom: PdfZoom::FitWidth,
            position: Position::top_of(0),
            current: 0,
            pinned: None,
            pending_page: None,
            tiles: BTreeMap::new(),
            details: BTreeMap::new(),
            asked: BTreeMap::new(),
            details_asked: BTreeMap::new(),
            failed: BTreeSet::new(),
            texts: BTreeMap::new(),
            links: BTreeMap::new(),
            texts_asked: BTreeSet::new(),
            selection: None,
            select_all: None,
            query: String::new(),
            find: 0,
            searching: false,
            matches: Vec::new(),
            current_match: None,
            dragging: Dragging::Nothing,
            pinch: None,
            clicked: None,
            push: 0.0,
            turned: None,
        }
    }

    fn ready(&self) -> bool {
        self.phase == Phase::Ready
    }

    fn geometry(&self, view: Size) -> Geometry {
        let scale = scale_for(&self.pages, self.layout, self.zoom, view, self.current);
        lay_out(&self.pages, self.layout, scale, view, self.current)
    }

    // ---- Documents ----------------------------------------------------------------------

    /// Forget the document and everything read from it.
    fn clear(&mut self) {
        self.pages.clear();
        self.marks.clear();
        self.position = Position::top_of(0);
        self.current = 0;
        self.pinned = None;
        self.tiles.clear();
        self.details.clear();
        self.asked.clear();
        self.details_asked.clear();
        self.failed.clear();
        self.texts.clear();
        self.links.clear();
        self.texts_asked.clear();
        self.selection = None;
        self.select_all = None;
        self.matches.clear();
        self.current_match = None;
        self.searching = false;
        self.dragging = Dragging::Nothing;
    }

    fn open(&mut self, source: PdfSource, out: &mut Out) {
        self.serial += 1;
        self.clear();
        // Nothing read from the last document outlives it in the app's bindings.
        out.report(Report::Outline(Vec::new()));
        out.report(Report::Annotations(Vec::new()));
        self.report_matches(out);
        self.report_selection(out);
        self.source = source;
        out.redraw = true;
        if self.source.is_none() {
            self.phase = Phase::Empty;
            out.jobs.push(Job::Close);
            out.report(Report::Empty);
        } else {
            self.phase = Phase::Loading;
            out.jobs.push(Job::Open {
                serial: self.serial,
                source: self.source.clone(),
                password: self.password.clone(),
            });
            out.report(Report::Loading);
        }
    }

    // ---- The view -----------------------------------------------------------------------

    /// Bring the view in line with the state: settle the scroll position, name the page in
    /// view, and ask for the images and text of the pages it shows.
    fn refresh(&mut self, view: Size, out: &mut Out) {
        out.redraw = true;
        if !self.ready() || view.width <= 0.0 || view.height <= 0.0 {
            return;
        }
        let geometry = self.geometry(view);
        let offset = self.position.offset(&geometry, view);
        self.position = Position::at_offset(offset, &geometry);
        if self.layout.is_continuous() {
            self.pinned = self
                .pinned
                .filter(|page| still_in_view(&geometry, *page, offset, view));
            let now = self
                .pinned
                .unwrap_or_else(|| page_in_view(&geometry, self.layout, offset, view));
            if now != self.current {
                self.current = now;
                out.report(Report::Page(now));
            }
        }
        // A Select All waiting for a page's text is for that page alone.
        self.select_all = self.select_all.filter(|page| *page == self.current);
        // The pages in view, and half a view either side so a scroll finds them drawn.
        let reach = Rect::new(
            offset.x,
            offset.y - view.height / 2.0,
            view.width,
            view.height * 2.0,
        );
        let near: Vec<usize> = geometry
            .shown()
            .filter(|(_, frame)| intersects(frame, &reach))
            .map(|(page, _)| page)
            .collect();
        let (Some(&first), Some(&last)) = (near.first(), near.last()) else {
            return;
        };
        let seen = Rect::new(offset.x, offset.y, view.width, view.height);
        // The part in view is drawn with a quarter of the view to spare each way, so a short
        // scroll stays inside it.
        let spare = view.height.min(view.width) / 4.0;
        let ahead = Rect::new(
            seen.origin.x - spare,
            seen.origin.y - spare,
            seen.size.width + 2.0 * spare,
            seen.size.height + 2.0 * spare,
        );
        for &page in &near {
            let size = self.pages[page];
            let longest = size.width.max(size.height).max(1.0);
            let sharp = geometry.scale * self.device;
            let wanted = sharp.min(PAGE_LIMIT / longest);
            let close = |scale: f64| (scale / wanted - 1.0).abs() < TILE_TOLERANCE;
            let drawn = self.tiles.get(&page).is_some_and(|tile| close(tile.scale));
            let coming = self.asked.get(&page).copied().is_some_and(close);
            if !drawn && !coming && !self.failed.contains(&page) {
                self.asked.insert(page, wanted);
                out.jobs.push(Job::Render {
                    serial: self.serial,
                    page,
                    scale: wanted,
                    region: None,
                });
            }
            // A page whose whole image is short of the screen's sharpness gets the part in
            // view drawn over it.
            let frame = geometry.frames[page].unwrap_or(Rect::ZERO);
            let on_page = |part: Rect| {
                Rect::new(
                    (part.origin.x - frame.origin.x) / geometry.scale,
                    (part.origin.y - frame.origin.y) / geometry.scale,
                    part.size.width / geometry.scale,
                    part.size.height / geometry.scale,
                )
            };
            let needed = (sharp > wanted * (1.0 + TILE_TOLERANCE))
                .then(|| intersection(&frame, &seen))
                .flatten()
                .map(on_page);
            let detail = needed.zip(intersection(&frame, &ahead).map(on_page));
            if let Some((needed, region)) = detail {
                let side = region.size.width.max(region.size.height).max(1.0);
                let scale = sharp.min(DETAIL_LIMIT / side);
                let fits = |have: &Rect, at: f64| {
                    covers(have, &needed) && (at / scale - 1.0).abs() < TILE_TOLERANCE
                };
                let drawn = self
                    .details
                    .get(&page)
                    .is_some_and(|tile| fits(&tile.region.unwrap_or(Rect::ZERO), tile.scale));
                let coming = self
                    .details_asked
                    .get(&page)
                    .is_some_and(|(region, at)| fits(region, *at));
                if !drawn && !coming && !self.failed.contains(&page) {
                    self.details_asked.insert(page, (region, scale));
                    out.jobs.push(Job::Render {
                        serial: self.serial,
                        page,
                        scale,
                        region: Some(region),
                    });
                }
            } else {
                self.details.remove(&page);
                self.details_asked.remove(&page);
            }
            if !self.texts.contains_key(&page) && self.texts_asked.insert(page) {
                out.jobs.push(Job::Text {
                    serial: self.serial,
                    page,
                });
            }
        }
        // Pages out of reach give their images and text back, all but the next one either
        // way, which a turn of the page shows at once.
        let keep = (first.saturating_sub(1), last + 1);
        let kept = |page: &usize| (keep.0..=keep.1).contains(page);
        let selected = self
            .selection
            .as_ref()
            .map_or((1, 0), |selection| (selection.from.0, selection.to.0));
        self.tiles.retain(|page, _| kept(page));
        self.asked.retain(|page, _| kept(page));
        self.details.retain(|page, _| near.contains(page));
        self.details_asked.retain(|page, _| near.contains(page));
        self.links.retain(|page, _| kept(page));
        self.texts
            .retain(|page, _| kept(page) || (selected.0..=selected.1).contains(page));
        self.texts_asked.retain(|page| kept(page));
        out.keep = Some(keep);
    }

    fn go_to(&mut self, page: usize, view: Size, out: &mut Out) {
        if !self.ready() {
            self.pending_page = Some(page);
            return;
        }
        let page = page.min(self.pages.len().saturating_sub(1));
        if !self.layout.is_continuous() {
            let row = row_start(page, self.layout);
            if row != self.current {
                self.current = row;
                out.report(Report::Page(row));
            }
        }
        self.position = Position::top_of(row_start(page, self.layout));
        self.pinned = Some(row_start(page, self.layout));
        self.refresh(view, out);
    }

    fn step(&mut self, by: i32, view: Size, out: &mut Out) {
        if !self.ready() {
            return;
        }
        let columns = self.layout.columns();
        let row = row_start(self.current, self.layout);
        let target = if by < 0 {
            row.saturating_sub(columns * by.unsigned_abs() as usize)
        } else {
            row + columns * by.unsigned_abs() as usize
        };
        self.go_to(target, view, out);
    }

    fn set_layout(&mut self, layout: PdfLayout, view: Size, out: &mut Out) {
        if layout == self.layout {
            return;
        }
        let page = self.current;
        self.layout = layout;
        if self.ready() {
            self.current = row_start(page, layout);
            self.position = Position::top_of(self.current);
            self.pinned = Some(self.current);
            self.refresh(view, out);
            out.report(Report::Page(self.current));
        }
    }

    /// Change the zoom, keeping the place under `about` (a point in the view) where it is.
    fn set_zoom(&mut self, zoom: PdfZoom, about: Option<Point>, view: Size, out: &mut Out) {
        if self.ready()
            && let Some(about) = about
        {
            let geometry = self.geometry(view);
            let offset = self.position.offset(&geometry, view);
            let place = Point::new(offset.x + about.x, offset.y + about.y);
            if let Some((page, at)) = geometry.nearest(place) {
                self.position = Position {
                    page,
                    at,
                    lead: about,
                };
            }
        }
        self.zoom = zoom;
        out.report(Report::Zoom(zoom));
        self.refresh(view, out);
    }

    fn zoom_by(&mut self, factor: f64, about: Point, view: Size, out: &mut Out) {
        if !self.ready() {
            return;
        }
        let scale =
            (self.geometry(view).scale * factor).clamp(PdfZoom::MIN_SCALE, PdfZoom::MAX_SCALE);
        self.set_zoom(PdfZoom::Scale(scale), Some(about), view, out);
    }

    fn scroll_by(&mut self, delta: Point, view: Size, out: &mut Out) {
        if !self.ready() {
            return;
        }
        let geometry = self.geometry(view);
        let offset = self.position.offset(&geometry, view);
        let wanted = Point::new(offset.x + delta.x, offset.y + delta.y);
        let settled = clamp_offset(wanted, &geometry, view);
        self.position = Position::at_offset(settled, &geometry);
        if settled != offset {
            // The reader moved the pages, so the page in view is the one the view shows.
            self.pinned = None;
        }
        if !self.layout.is_continuous() {
            // Pushing on past the top or bottom of a page turns it.
            let over = wanted.y - settled.y;
            if over == 0.0 {
                self.push = 0.0;
            } else {
                self.push += over;
                let now = now();
                let rested = self.turned.is_none_or(|at| now - at > REPEAT_SECS);
                if self.push.abs() > TURN_DISTANCE && rested {
                    let by = if self.push > 0.0 { 1 } else { -1 };
                    self.push = 0.0;
                    self.turned = Some(now);
                    self.step(by, view, out);
                    return;
                }
            }
        }
        self.refresh(view, out);
    }

    /// Scroll so a rectangle on a page is in view, a third of the way down.
    fn reveal(&mut self, page: usize, rect: &Rect, view: Size, out: &mut Out) {
        if !self.layout.is_continuous() {
            let row = row_start(page, self.layout);
            if row != self.current {
                self.current = row;
                self.position = Position::top_of(row);
                out.report(Report::Page(row));
            }
        }
        let geometry = self.geometry(view);
        let offset = self.position.offset(&geometry, view);
        let Some(target) = geometry.rect_on(page, rect) else {
            return;
        };
        let seen = Rect::new(offset.x, offset.y, view.width, view.height).inset(24.0);
        let inside = target.min_x() >= seen.min_x()
            && target.max_x() <= seen.max_x()
            && target.min_y() >= seen.min_y()
            && target.max_y() <= seen.max_y();
        // The page revealed is the page in view, wherever on it the place is.
        self.pinned = Some(row_start(page, self.layout));
        if !inside {
            let across = target.min_x() >= seen.min_x() && target.max_x() <= seen.max_x();
            self.position = Position {
                page,
                at: rect.origin,
                lead: Point::new(
                    if across {
                        target.min_x() - offset.x
                    } else {
                        view.width / 4.0
                    },
                    view.height / 3.0,
                ),
            };
        }
        self.refresh(view, out);
    }

    // ---- Selection ----------------------------------------------------------------------

    fn report_selection(&self, out: &mut Out) {
        let text = self
            .selection
            .as_ref()
            .map_or_else(String::new, |selection| selection.text.trim().to_owned());
        out.report(Report::Selection(text));
    }

    fn clear_selection(&mut self, out: &mut Out) {
        self.select_all = None;
        if self.selection.take().is_some() {
            out.redraw = true;
            self.report_selection(out);
        }
    }

    /// The caret under (or nearest) a place in the view, as a page and an index into its text.
    fn caret_at(&self, at: Point, view: Size) -> Option<(usize, usize)> {
        let geometry = self.geometry(view);
        let offset = self.position.offset(&geometry, view);
        let (page, point) = geometry.nearest(Point::new(offset.x + at.x, offset.y + at.y))?;
        let caret = self.texts.get(&page)?.caret_at(point)?;
        Some((page, caret))
    }

    /// Select from one caret to another, over the pages whose text is at hand.
    fn select(&mut self, a: (usize, usize), b: (usize, usize)) {
        self.select_all = None;
        let (from, to) = if a <= b { (a, b) } else { (b, a) };
        let mut rects = Vec::new();
        let mut text = String::new();
        for page in from.0..=to.0 {
            let Some(words) = self.texts.get(&page) else {
                continue;
            };
            let start = if page == from.0 { from.1 } else { 0 };
            let end = if page == to.0 {
                to.1
            } else {
                words.chars.len()
            };
            rects.extend(
                words
                    .line_rects(start, end)
                    .into_iter()
                    .map(|rect| (page, rect)),
            );
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&words.string(start, end));
        }
        self.selection = (!rects.is_empty()).then_some(Selection {
            from,
            to,
            rects,
            text,
        });
    }

    /// Select all the text of a page, or wait for the text when the worker has yet to send it.
    fn select_page(&mut self, page: usize, out: &mut Out) {
        if let Some(length) = self.texts.get(&page).map(|text| text.chars.len()) {
            self.select((page, 0), (page, length));
            out.redraw = true;
            self.report_selection(out);
        } else if self.ready() {
            self.select_all = Some(page);
            if self.texts_asked.insert(page) {
                out.jobs.push(Job::Text {
                    serial: self.serial,
                    page,
                });
            }
        }
    }

    // ---- Search -------------------------------------------------------------------------

    fn find(&mut self, query: &str, queue: &Queue, out: &mut Out) {
        query.clone_into(&mut self.query);
        self.find += 1;
        queue.find.store(self.find, Ordering::Relaxed);
        self.matches.clear();
        self.current_match = None;
        self.searching = false;
        out.redraw = true;
        if self.ready() && !query.is_empty() {
            self.searching = true;
            out.jobs.push(Job::Find {
                serial: self.serial,
                find: self.find,
                query: query.to_owned(),
            });
        }
        self.report_matches(out);
    }

    fn report_matches(&self, out: &mut Out) {
        let count = if self.searching {
            0
        } else {
            self.matches.len()
        };
        let current = self.current_match.filter(|index| *index < count);
        out.report(Report::Matches(PdfMatches { count, current }));
    }

    fn show_match(&mut self, view: Size, out: &mut Out) {
        let Some(found) = self.current_match.and_then(|i| self.matches.get(i)) else {
            return;
        };
        let (page, rect) = (found.page, found.rects.first().copied());
        if let Some(rect) = rect {
            self.reveal(page, &rect, view, out);
        }
    }

    // ---- Presses ------------------------------------------------------------------------

    /// A press that did not move: follow a link, or let go of the selection.
    fn click(&mut self, at: Point, view: Size, out: &mut Out) {
        let now = now();
        if self.clicked.is_some_and(|(when, place)| {
            now - when < REPEAT_SECS && (place.x - at.x).abs() < 4.0 && (place.y - at.y).abs() < 4.0
        }) {
            return;
        }
        self.clicked = Some((now, at));
        if !self.ready() {
            return;
        }
        let geometry = self.geometry(view);
        let offset = self.position.offset(&geometry, view);
        let located = geometry.locate(Point::new(offset.x + at.x, offset.y + at.y));
        let link = located.and_then(|(page, point)| {
            self.links
                .get(&page)?
                .iter()
                .find(|link| contains(&link.area, point))
                .cloned()
        });
        match link {
            Some(Link {
                page: Some(page), ..
            }) => self.go_to(page, view, out),
            Some(link) if !link.address.is_empty() => out.report(Report::Link(link.address)),
            _ => self.clear_selection(out),
        }
    }

    /// What the pointer should look like over a place in the view.
    fn cursor_at(&self, at: Point, view: Size) -> Cursor {
        if !self.ready() {
            return Cursor::Default;
        }
        let geometry = self.geometry(view);
        let offset = self.position.offset(&geometry, view);
        let Some((page, point)) = geometry.locate(Point::new(offset.x + at.x, offset.y + at.y))
        else {
            return Cursor::Default;
        };
        if self
            .links
            .get(&page)
            .is_some_and(|links| links.iter().any(|link| contains(&link.area, point)))
        {
            Cursor::Pointer
        } else if self
            .texts
            .get(&page)
            .is_some_and(|text| text.char_at(point).is_some())
        {
            Cursor::Text
        } else {
            Cursor::Default
        }
    }

    /// The scroll thumb's frame in the view, when the content is taller than the view and the
    /// view is tall enough to hold a thumb.
    fn thumb(geometry: &Geometry, offset: Point, view: Size) -> Option<Rect> {
        let range = geometry.content.height - view.height;
        let track = view.height - 8.0;
        if range <= 0.5 || track < THUMB_MIN {
            return None;
        }
        let length = (track * view.height / geometry.content.height).clamp(THUMB_MIN, track);
        let top = 4.0 + (track - length) * (offset.y / range);
        Some(Rect::new(
            view.width - THUMB_WIDTH - 3.0,
            top,
            THUMB_WIDTH,
            length,
        ))
    }
}

thread_local! {
    /// The live viewers, by id: how a worker's reply finds its viewer on the UI thread.
    #[allow(
        clippy::missing_const_for_thread_local,
        reason = "a false positive on Android and HarmonyOS, whose thread-local model expands \
                  this `const` block to a form Clippy reads as lazy"
    )]
    static VIEWERS: RefCell<BTreeMap<u64, Weak<Viewer>>> = const { RefCell::new(BTreeMap::new()) };
    #[allow(
        clippy::missing_const_for_thread_local,
        reason = "the same false positive as on `VIEWERS`"
    )]
    static NEXT_VIEWER: Cell<u64> = const { Cell::new(1) };
}

/// Seconds on a clock that only goes forward. Day's frame clock is the one every target has;
/// the web has no `Instant`.
fn now() -> f64 {
    day_core::frame::now_secs()
}

/// The device pixels in a Day point on the main display, which is how sharp page images need
/// to be.
fn device_scale() -> f64 {
    let monitors = day_core::windows::monitors();
    monitors
        .iter()
        .find(|monitor| monitor.primary)
        .or_else(|| monitors.first())
        .map_or(1.0, |monitor| monitor.scale)
        .clamp(1.0, 3.0)
}

/// The state behind one `pdf` piece.
pub(crate) struct Viewer {
    id: u64,
    queue: Arc<Queue>,
    emit: ReportFn,
    redraw: Trigger,
    cursor: Signal<Cursor>,
    /// The size the canvas was last drawn at.
    view: Cell<Size>,
    state: RefCell<State>,
    /// The window's frame clock, which paces the glide after a finger lets go.
    clock: FrameClock,
    /// The glide in progress, if any.
    glide: RefCell<Option<FrameHandle>>,
    /// The web has one thread, so the worker lives here and [`Viewer::pump`] runs it. The
    /// tests run it the same way, which keeps them on one thread.
    #[cfg(any(target_arch = "wasm32", test))]
    worker: RefCell<Worker>,
    /// Whether a turn of the pump is already on its way.
    #[cfg(any(target_arch = "wasm32", test))]
    pumping: Cell<bool>,
}

impl Viewer {
    fn new(emit: ReportFn) -> Rc<Viewer> {
        let id = NEXT_VIEWER.with(|next| next.replace(next.get() + 1));
        let queue = Arc::new(Queue {
            jobs: Mutex::new(VecDeque::new()),
            wake: Condvar::new(),
            find: AtomicU64::new(0),
        });
        let viewer = Rc::new(Viewer {
            id,
            queue: queue.clone(),
            emit,
            redraw: Trigger::new(),
            cursor: Signal::new(Cursor::Default),
            view: Cell::new(Size::ZERO),
            state: RefCell::new(State::new(device_scale())),
            clock: FrameClock::current(),
            glide: RefCell::new(None),
            #[cfg(any(target_arch = "wasm32", test))]
            worker: RefCell::new(Worker::default()),
            #[cfg(any(target_arch = "wasm32", test))]
            pumping: Cell::new(false),
        });
        VIEWERS.with(|viewers| viewers.borrow_mut().insert(id, Rc::downgrade(&viewer)));
        #[cfg(not(any(target_arch = "wasm32", test)))]
        {
            let spawned = std::thread::Builder::new()
                .name("day-pdf".to_owned())
                .spawn(move || {
                    let mut worker = Worker::default();
                    let post = |reply| day_reactive::on_main(move || deliver(id, reply));
                    while worker.run(queue.take(), &queue, &post) {}
                });
            if let Err(error) = spawned {
                log::error!("day-piece-pdf: could not start the document thread: {error}");
            }
        }
        viewer
    }

    /// Carry out the next waiting job once the event loop comes around, and again after it
    /// while jobs wait, so the page stays responsive between two of them.
    #[cfg(any(target_arch = "wasm32", test))]
    fn pump(&self) {
        if self.pumping.replace(true) {
            return;
        }
        let id = self.id;
        day_reactive::on_main_delayed(0, move || {
            let Some(viewer) = viewer(id) else {
                return;
            };
            viewer.pumping.set(false);
            // Where a posted call runs at once, a reply can ask for more work while its own
            // job is still running. That work waits in the queue for this job to end.
            let Ok(mut worker) = viewer.worker.try_borrow_mut() else {
                return;
            };
            let Some(job) = viewer.queue.next() else {
                return;
            };
            let post = |reply| day_reactive::on_main(move || deliver(id, reply));
            let goes_on = worker.run(job, &viewer.queue, &post);
            drop(worker);
            if goes_on {
                viewer.pump();
            }
        });
    }

    /// The node is gone: stop the worker and forget the viewer.
    fn close(&self) {
        self.queue.prune(|_| false);
        self.queue.push(Job::Stop);
        VIEWERS.with(|viewers| viewers.borrow_mut().remove(&self.id));
    }

    /// Change the state, then do what the change asked for with the state no longer borrowed:
    /// a report runs app code, which may send this viewer its next command.
    fn change<R>(&self, f: impl FnOnce(&mut State, Size, &mut Out) -> R) -> R {
        let mut out = Out::default();
        let result = f(&mut self.state.borrow_mut(), self.view.get(), &mut out);
        if let Some((first, last)) = out.keep {
            self.queue.prune(|page| (first..=last).contains(&page));
        }
        for job in out.jobs {
            self.queue.push_newest(job);
        }
        if out.redraw {
            self.redraw.notify();
        }
        if let Some(text) = out.copy
            && !day_part_clipboard::set_text(&text)
        {
            log::warn!("day-piece-pdf: the selection could not be copied");
        }
        for report in out.reports {
            (self.emit)(report);
        }
        // After the reports, so what the jobs answer is told after what asked for them.
        #[cfg(any(target_arch = "wasm32", test))]
        self.pump();
        result
    }

    /// Carry out a command from the piece or its controller.
    pub(crate) fn apply(&self, command: &Command) {
        let queue = self.queue.clone();
        self.change(|state, view, out| match command {
            Command::Open(source) => {
                queue.prune(|_| false);
                state.open(source.clone(), out);
            }
            Command::Password(password) => {
                password.clone_into(&mut state.password);
                if state.phase == Phase::Locked {
                    let source = state.source.clone();
                    state.open(source, out);
                }
            }
            Command::GoTo(page) => state.go_to(*page, view, out),
            Command::Step(by) => state.step(*by, view, out),
            Command::Layout(layout) => state.set_layout(*layout, view, out),
            Command::Zoom(zoom) => {
                let middle = Point::new(view.width / 2.0, view.height / 2.0);
                // A fitted zoom keeps the top of the view; a scale keeps its middle.
                let about = matches!(zoom, PdfZoom::Scale(_)).then_some(middle);
                state.set_zoom(*zoom, about, view, out);
            }
            Command::ZoomBy(factor) => {
                let middle = Point::new(view.width / 2.0, view.height / 2.0);
                state.zoom_by(*factor, middle, view, out);
            }
            Command::Find(query) => state.find(query, &queue, out),
            Command::FindStep(forward) => {
                let count = state.matches.len();
                if count > 0 && !state.searching {
                    let at = state.current_match.unwrap_or(0);
                    state.current_match = Some(if *forward {
                        (at + 1) % count
                    } else {
                        (at + count - 1) % count
                    });
                    state.show_match(view, out);
                    state.report_matches(out);
                }
            }
            Command::Reveal(id) => {
                let found = state.marks.iter().find(|mark| mark.id == *id);
                if let Some((page, bounds)) = found.map(|mark| (mark.page, mark.bounds)) {
                    state.reveal(page, &bounds, view, out);
                }
            }
            Command::SelectAll => state.select_page(state.current, out),
            Command::SelectMatch => {
                if let Some(found) = state.current_match.and_then(|i| state.matches.get(i)) {
                    state.select_all = None;
                    state.selection = Some(Selection {
                        from: (found.page, found.start),
                        to: (found.page, found.end),
                        rects: found.rects.iter().map(|r| (found.page, *r)).collect(),
                        text: found.text.clone(),
                    });
                    out.redraw = true;
                    state.report_selection(out);
                }
            }
            Command::ClearSelection => state.clear_selection(out),
            Command::Copy => out.copy = state.selection.as_ref().map(|s| s.text.clone()),
        });
    }

    /// Take in a worker's reply.
    fn receive(self: &Rc<Self>, reply: Reply) {
        if let Reply::Page {
            serial,
            page,
            scale,
            region,
            image,
        } = reply
        {
            if self.state.borrow().serial != serial {
                return;
            }
            // The answer to the request still wanted; a later one for the page supersedes it.
            let settle = move |state: &mut State| match region {
                None => {
                    if state.asked.get(&page) == Some(&scale) {
                        state.asked.remove(&page);
                    }
                }
                Some(region) => {
                    if state.details_asked.get(&page) == Some(&(region, scale)) {
                        state.details_asked.remove(&page);
                    }
                }
            };
            if image.is_empty() {
                self.change(|state, _, _| {
                    settle(state);
                    state.failed.insert(page);
                });
                return;
            }
            let viewer = Rc::downgrade(self);
            day_core::decode_image_async(Arc::new(image), move |decoded| {
                let Some(viewer) = viewer.upgrade() else {
                    return;
                };
                viewer.change(|state, _, out| {
                    if state.serial != serial {
                        return;
                    }
                    settle(state);
                    match decoded {
                        Ok(bitmap) => {
                            let tile = Tile {
                                scale,
                                region,
                                bitmap,
                            };
                            if region.is_some() {
                                state.details.insert(page, tile);
                            } else {
                                state.tiles.insert(page, tile);
                            }
                            out.redraw = true;
                        }
                        Err(error) => {
                            log::warn!("day-piece-pdf: page {page} did not decode: {error}");
                            state.failed.insert(page);
                        }
                    }
                });
            });
            return;
        }
        let queue = self.queue.clone();
        self.change(|state, view, out| match reply {
            Reply::Opened {
                serial,
                sizes,
                outline,
            } if serial == state.serial => {
                state.pages = sizes;
                state.phase = Phase::Ready;
                state.current = 0;
                state.position = Position::top_of(0);
                out.report(Report::Ready(state.pages.len()));
                out.report(Report::Outline(outline));
                out.report(Report::Zoom(state.zoom));
                state.report_selection(out);
                match state.pending_page.take() {
                    Some(page) if page > 0 => state.go_to(page, view, out),
                    _ => state.refresh(view, out),
                }
                out.report(Report::Page(state.current));
                let query = state.query.clone();
                state.find(&query, &queue, out);
            }
            Reply::Locked { serial } if serial == state.serial => {
                state.phase = Phase::Locked;
                out.redraw = true;
                out.report(Report::Locked);
            }
            Reply::Failed { serial, message } if serial == state.serial => {
                state.phase = Phase::Failed(message.clone());
                out.redraw = true;
                out.report(Report::Failed(message));
            }
            Reply::Text {
                serial,
                page,
                text,
                links,
            } if serial == state.serial => {
                state.texts.insert(page, Rc::new(text));
                state.links.insert(page, links);
                // The Select All that came before this text.
                if state.select_all == Some(page) {
                    state.select_page(page, out);
                }
            }
            Reply::Marks { serial, list } if serial == state.serial => {
                state.marks.clone_from(&list);
                out.report(Report::Annotations(list));
            }
            Reply::Found {
                serial,
                find,
                matches,
            } if serial == state.serial && find == state.find => {
                state.searching = false;
                state.matches = matches;
                // The first match at or after the page being read, as a reader expects.
                state.current_match = (!state.matches.is_empty()).then(|| {
                    state
                        .matches
                        .iter()
                        .position(|found| found.page >= state.current)
                        .unwrap_or(0)
                });
                state.show_match(view, out);
                out.redraw = true;
                state.report_matches(out);
            }
            // A reply for a document that has since been replaced.
            _ => {}
        });
    }

    // ---- Input --------------------------------------------------------------------------

    fn panned(&self, pan: &Pan) {
        // A pan reports how far the content should move, which is the scroll offset's
        // opposite.
        let delta = Point::new(-pan.delta.x, -pan.delta.y);
        self.change(|state, view, out| state.scroll_by(delta, view, out));
    }

    fn pinched(&self, pinch: &Pinch) {
        self.change(|state, view, out| {
            if !state.ready() {
                return;
            }
            let shown = state.geometry(view).scale;
            if pinch.phase == DragPhase::Began {
                state.pinch = Some(shown);
            }
            // A pinch reports its whole scale since it began; a lone change (a wheel with a
            // modifier) reports its own step.
            let base = state.pinch.unwrap_or(shown);
            let about = if pinch.location == Point::ZERO {
                Point::new(view.width / 2.0, view.height / 2.0)
            } else {
                pinch.location
            };
            let scale = (base * pinch.scale).clamp(PdfZoom::MIN_SCALE, PdfZoom::MAX_SCALE);
            if (scale / shown - 1.0).abs() > 0.001 {
                state.set_zoom(PdfZoom::Scale(scale), Some(about), view, out);
            }
            if pinch.phase == DragPhase::Ended {
                state.pinch = None;
            }
        });
    }

    /// A drag. A finger on the page (`touch`) moves it, as it does in every scrolling view on
    /// a touch screen; a mouse drags out a selection. Two fingers pan and pinch either way.
    fn dragged(&self, drag: &Drag, touch: bool) {
        if drag.phase == DragPhase::Began {
            self.glide.replace(None);
        }
        let mut released = None;
        self.change(|state, view, out| {
            if !state.ready() {
                return;
            }
            let press = Point::new(
                drag.location.x - drag.translation.x,
                drag.location.y - drag.translation.y,
            );
            if drag.phase == DragPhase::Began {
                let geometry = state.geometry(view);
                let offset = state.position.offset(&geometry, view);
                let thumb = State::thumb(&geometry, offset, view);
                state.dragging = match thumb {
                    Some(thumb) if press.x >= view.width - THUMB_STRIP => {
                        Dragging::Thumb((press.y - thumb.min_y()).clamp(0.0, thumb.size.height))
                    }
                    _ if touch => Dragging::Scroll(Point::ZERO),
                    _ => state
                        .caret_at(press, view)
                        .map_or(Dragging::Nothing, Dragging::Text),
                };
                if !touch {
                    state.clear_selection(out);
                }
            }
            match state.dragging {
                Dragging::Scroll(followed) => {
                    let by = Point::new(
                        followed.x - drag.translation.x,
                        followed.y - drag.translation.y,
                    );
                    state.dragging = Dragging::Scroll(drag.translation);
                    state.scroll_by(by, view, out);
                    if drag.phase == DragPhase::Ended && state.layout.is_continuous() {
                        released = Some(Point::new(-drag.velocity.x, -drag.velocity.y));
                    }
                }
                Dragging::Thumb(held) => {
                    let geometry = state.geometry(view);
                    let offset = state.position.offset(&geometry, view);
                    if let Some(thumb) = State::thumb(&geometry, offset, view) {
                        let travel = (view.height - 8.0 - thumb.size.height).max(1.0);
                        let range = geometry.content.height - view.height;
                        let top = (drag.location.y - held - 4.0).clamp(0.0, travel);
                        let wanted = Point::new(offset.x, range * top / travel);
                        state.position = Position::at_offset(wanted, &geometry);
                        state.pinned = None;
                        state.refresh(view, out);
                    }
                }
                Dragging::Text(anchor) => {
                    if let Some(head) = state.caret_at(drag.location, view) {
                        state.select(anchor, head);
                        out.redraw = true;
                    }
                }
                Dragging::Nothing => {}
            }
            if drag.phase == DragPhase::Ended {
                let moved = drag.translation.x.abs() > 3.0 || drag.translation.y.abs() > 3.0;
                let selecting = matches!(state.dragging, Dragging::Text(_));
                state.dragging = Dragging::Nothing;
                if selecting && state.selection.is_some() {
                    state.report_selection(out);
                } else if !moved {
                    state.click(press, view, out);
                }
            }
        });
        if let Some(velocity) = released {
            self.glide(velocity);
        }
    }

    fn tapped(&self, at: Point) {
        self.change(|state, view, out| state.click(at, view, out));
    }

    /// A double press selects the word under it.
    fn double_tapped(&self, at: Point) {
        self.change(|state, view, out| {
            if !state.ready() {
                return;
            }
            let geometry = state.geometry(view);
            let offset = state.position.offset(&geometry, view);
            let Some((page, point)) = geometry.locate(Point::new(offset.x + at.x, offset.y + at.y))
            else {
                return;
            };
            let Some(text) = state.texts.get(&page).cloned() else {
                return;
            };
            if let Some(index) = text.char_at(point) {
                let (start, end) = text.word_at(index);
                state.select((page, start), (page, end));
                out.redraw = true;
                state.report_selection(out);
            }
        });
    }

    /// Let the pages run on after a finger lets go of them, slowing as they go.
    fn glide(&self, velocity: Point) {
        if velocity.x.hypot(velocity.y) < GLIDE_SLOWEST {
            return;
        }
        let id = self.id;
        let mut velocity = velocity;
        let handle = self.clock.subscribe(move |frame| {
            let Some(viewer) = viewer(id) else {
                return std::ops::ControlFlow::Break(());
            };
            // A frame that was long in coming moves the pages no further than one that was not.
            let passed = frame.delta.as_secs_f64().min(0.05);
            let by = Point::new(velocity.x * passed, velocity.y * passed);
            let mut stopped = false;
            viewer.change(|state, view, out| {
                let before = state.position;
                state.scroll_by(by, view, out);
                // The pages have reached an end and can go no further.
                stopped = passed > 0.0 && state.position == before;
            });
            let slowed = (-GLIDE_DRAG * passed).exp();
            velocity = Point::new(velocity.x * slowed, velocity.y * slowed);
            if stopped || velocity.x.hypot(velocity.y) < GLIDE_SLOWEST {
                std::ops::ControlFlow::Break(())
            } else {
                std::ops::ControlFlow::Continue(())
            }
        });
        self.glide.replace(Some(handle));
    }

    fn hovered(&self, at: Option<Point>) {
        let cursor = at.map_or(Cursor::Default, |at| {
            self.state.borrow().cursor_at(at, self.view.get())
        });
        if day_reactive::untrack(|| self.cursor.get()) != cursor {
            self.cursor.set(cursor);
        }
    }

    fn keyed(&self, event: &KeyEvent) {
        if event.phase != KeyPhase::Down {
            return;
        }
        self.change(|state, view, out| match event.key {
            Key::ArrowDown => state.scroll_by(Point::new(0.0, 48.0), view, out),
            Key::ArrowUp => state.scroll_by(Point::new(0.0, -48.0), view, out),
            Key::ArrowRight => state.step(1, view, out),
            Key::ArrowLeft => state.step(-1, view, out),
            Key::PageDown => state.scroll_by(Point::new(0.0, view.height * 0.9), view, out),
            Key::PageUp => state.scroll_by(Point::new(0.0, -view.height * 0.9), view, out),
            Key::Home => state.go_to(0, view, out),
            Key::End => state.go_to(usize::MAX, view, out),
            _ => {}
        });
    }

    // ---- Drawing ------------------------------------------------------------------------

    fn draw(&self, d: &mut Draw, size: Size) {
        self.redraw.track();
        // A page reaches past the view while it scrolls, and not every toolkit's canvas keeps
        // a drawing inside its own bounds.
        d.clip(Shape::Rect(Rect::from_size(size)));
        d.fill(Shape::Rect(Rect::from_size(size)), BACKDROP);
        if size != self.view.get() {
            // The canvas has a new size: settle the view for it once this drawing is done.
            self.view.set(size);
            let id = self.id;
            day_reactive::on_main(move || {
                if let Some(viewer) = viewer(id) {
                    viewer.change(State::refresh);
                }
            });
        }
        // A drawing asked for while the state is changing draws the backdrop; the change
        // asks for another when it is done.
        let Ok(state) = self.state.try_borrow() else {
            return;
        };
        if !state.ready() {
            return;
        }
        let geometry = state.geometry(size);
        let offset = state.position.offset(&geometry, size);
        let seen = Rect::new(offset.x, offset.y, size.width, size.height);
        let in_view = |rect: &Rect| {
            Rect::new(
                rect.origin.x - offset.x,
                rect.origin.y - offset.y,
                rect.size.width,
                rect.size.height,
            )
        };
        let selection = Ink::System {
            role: SystemColor::Selection,
            alpha: Some(0.45),
        };
        for (page, frame) in geometry
            .shown()
            .filter(|(_, frame)| intersects(frame, &seen))
        {
            let paper = in_view(&frame);
            d.fill(Shape::Rect(paper), Color::WHITE);
            if let Some(tile) = state.tiles.get(&page) {
                d.image(&tile.bitmap, paper);
            }
            if let Some(tile) = state.details.get(&page)
                && let Some(part) = tile.region.and_then(|r| geometry.rect_on(page, &r))
            {
                d.image(&tile.bitmap, in_view(&part));
            }
            d.stroke(Shape::Rect(paper), PAGE_EDGE, 1.0);
            let first = state.matches.partition_point(|found| found.page < page);
            for (index, found) in state.matches[first..]
                .iter()
                .take_while(|found| found.page == page)
                .enumerate()
            {
                let paint = if state.current_match == Some(first + index) {
                    CURRENT_MATCH
                } else {
                    MATCH
                };
                for rect in &found.rects {
                    if let Some(rect) = geometry.rect_on(page, rect) {
                        d.fill(Shape::Rect(in_view(&rect)), paint);
                    }
                }
            }
            if let Some(selected) = &state.selection {
                for (_, rect) in selected.rects.iter().filter(|(on, _)| *on == page) {
                    if let Some(rect) = geometry.rect_on(page, rect) {
                        d.fill(Shape::Rect(in_view(&rect)), selection);
                    }
                }
            }
        }
        if let Some(thumb) = State::thumb(&geometry, offset, size) {
            d.fill(Shape::RoundedRect(thumb, THUMB_WIDTH / 2.0), THUMB);
        }
    }
}

fn viewer(id: u64) -> Option<Rc<Viewer>> {
    VIEWERS.with(|viewers| viewers.borrow().get(&id).and_then(Weak::upgrade))
}

fn deliver(id: u64, reply: Reply) {
    if let Some(viewer) = viewer(id) {
        viewer.receive(reply);
    }
}

/// Build a viewer: a canvas that fills its space, wired to a [`Viewer`] that starts as `start`
/// says. `emit` takes the viewer's reports.
pub(crate) fn build(cx: &mut BuildCx, start: &Start, emit: ReportFn) -> (RNode, Rc<Viewer>) {
    let viewer = Viewer::new(emit);
    for command in start.commands() {
        viewer.apply(&command);
    }
    let v = viewer.clone();
    let on_draw = move |d: &mut Draw, size: Size| v.draw(d, size);
    let v = viewer.clone();
    let on_tap = move |at: Point| v.tapped(at);
    let v = viewer.clone();
    let on_double_tap = move |at: Point| v.double_tapped(at);
    let v = viewer.clone();
    let on_drag =
        move |drag: Drag| v.dragged(&drag, day_core::primary_pointer() == PointerKind::Touch);
    let v = viewer.clone();
    let on_pan = move |pan: Pan| v.panned(&pan);
    let v = viewer.clone();
    let on_pinch = move |pinch: Pinch| v.pinched(&pinch);
    let v = viewer.clone();
    let on_hover = move |at: Option<Point>| v.hovered(at);
    let v = viewer.clone();
    let on_key = move |event: &KeyEvent| v.keyed(event);
    // The cursor goes on the canvas itself. `.grow` wraps the canvas in the node that fills
    // the space offered, which is the node this piece answers and an app names with `.id`, so
    // the handlers go on after it: a gesture on the canvas climbs to them, and a script that
    // addresses the viewer by its id reaches them too.
    let node = canvas(on_draw)
        .cursor(viewer.cursor)
        .grow(Dimension::Both)
        .on_tap_at(on_tap)
        .on_double_tap_at(on_double_tap)
        .on_drag(on_drag)
        .on_pan(on_pan)
        .on_pinch(on_pinch)
        .on_hover(on_hover)
        .on_key(on_key)
        .build(cx);
    let closing = viewer.clone();
    Scope::current().on_cleanup(move || closing.close());
    (node, viewer)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LETTER: Size = Size::new(612.0, 792.0);
    const WIDE: Size = Size::new(792.0, 612.0);
    const VIEW: Size = Size::new(800.0, 600.0);

    fn line(text: &str, x: f64, y: f64) -> PageText {
        let chars: Vec<char> = text.chars().collect();
        let rects = (0..chars.len())
            .map(|i| Rect::new(x + 10.0 * i as f64, y, 10.0, 12.0))
            .collect();
        PageText { chars, rects }
    }

    fn two_lines() -> PageText {
        let mut text = line("Hello world", 100.0, 100.0);
        let second = line("Lantern light", 100.0, 120.0);
        text.chars.push('\n');
        text.rects.push(Rect::ZERO);
        text.chars.extend(second.chars);
        text.rects.extend(second.rects);
        text
    }

    #[test]
    fn fit_width_fills_the_view_with_the_widest_row() {
        let pages = [LETTER, LETTER, WIDE];
        let scale = scale_for(&pages, PdfLayout::Continuous, PdfZoom::FitWidth, VIEW, 0);
        assert!((scale - (800.0 - 24.0) / 792.0).abs() < 1e-9);
        let spread = scale_for(
            &pages,
            PdfLayout::TwoUpContinuous,
            PdfZoom::FitWidth,
            VIEW,
            0,
        );
        // Each side of the middle has room for the widest page, here the last one.
        assert!((spread - (800.0 - 24.0 - 12.0) / 1584.0).abs() < 1e-9);
    }

    #[test]
    fn fit_page_shows_the_whole_page() {
        let pages = [LETTER];
        let scale = scale_for(&pages, PdfLayout::SinglePage, PdfZoom::FitPage, VIEW, 0);
        assert!((scale - (600.0 - 24.0) / 792.0).abs() < 1e-9);
        let geometry = lay_out(&pages, PdfLayout::SinglePage, scale, VIEW, 0);
        let frame = geometry.frames[0].expect("the page is shown");
        assert!(frame.min_y() >= 0.0 && frame.max_y() <= 600.0);
        assert_eq!(geometry.content, VIEW);
    }

    #[test]
    fn a_scrolling_layout_stacks_every_page_and_centers_each() {
        let pages = [LETTER, WIDE];
        let geometry = lay_out(&pages, PdfLayout::Continuous, 1.0, VIEW, 0);
        let first = geometry.frames[0].expect("shown");
        let second = geometry.frames[1].expect("shown");
        assert_eq!(first.min_y(), MARGIN);
        assert_eq!(second.min_y(), MARGIN + 792.0 + GAP);
        assert!((first.center().x - second.center().x).abs() < 1e-9);
        assert_eq!(
            geometry.content.height,
            MARGIN + 792.0 + GAP + 612.0 + MARGIN
        );
    }

    #[test]
    fn a_paged_layout_shows_one_row() {
        let pages = [LETTER; 5];
        let single = lay_out(&pages, PdfLayout::SinglePage, 0.5, VIEW, 3);
        assert_eq!(
            single.shown().map(|(page, _)| page).collect::<Vec<_>>(),
            [3]
        );
        let spread = lay_out(&pages, PdfLayout::TwoUp, 0.5, VIEW, 3);
        assert_eq!(
            spread.shown().map(|(page, _)| page).collect::<Vec<_>>(),
            [2, 3]
        );
        // The last page of an odd count keeps the left place, at the size of the spreads
        // before it.
        let last = lay_out(&pages, PdfLayout::TwoUp, 0.5, VIEW, 4);
        let frame = last.frames[4].expect("shown");
        assert!(frame.max_x() < VIEW.width / 2.0);
        let fit = |current| scale_for(&pages, PdfLayout::TwoUp, PdfZoom::FitWidth, VIEW, current);
        assert!((fit(4) - fit(2)).abs() < 1e-9);
    }

    #[test]
    fn facing_pages_meet_in_the_middle() {
        let pages = [LETTER, WIDE, LETTER];
        let geometry = lay_out(&pages, PdfLayout::TwoUpContinuous, 0.5, VIEW, 0);
        let left = geometry.frames[0].expect("shown");
        let right = geometry.frames[1].expect("shown");
        let alone = geometry.frames[2].expect("shown");
        let middle = geometry.content.width / 2.0;
        assert!((left.max_x() - (middle - GAP / 2.0)).abs() < 1e-9);
        assert!((right.min_x() - (middle + GAP / 2.0)).abs() < 1e-9);
        assert!((alone.max_x() - left.max_x()).abs() < 1e-9);
        assert!(right.max_x() <= geometry.content.width - MARGIN + 1e-9);
        // A document of one page has no facing page to leave room for.
        let one = lay_out(&[LETTER], PdfLayout::TwoUp, 0.5, VIEW, 0);
        let frame = one.frames[0].expect("shown");
        assert!((frame.center().x - VIEW.width / 2.0).abs() < 1e-9);
    }

    #[test]
    fn a_position_survives_a_change_of_scale() {
        let pages = [LETTER; 4];
        let before = lay_out(&pages, PdfLayout::Continuous, 1.0, VIEW, 0);
        let offset = Point::new(0.0, 1000.0);
        let position = Position::at_offset(offset, &before);
        assert_eq!(position.page, 1);
        assert_eq!(position.offset(&before, VIEW), offset);
        // At twice the scale the same point of the same page is still at the top.
        let after = lay_out(&pages, PdfLayout::Continuous, 2.0, VIEW, 0);
        let moved = position.offset(&after, VIEW);
        let frame = after.frames[1].expect("shown");
        assert!((moved.y - (frame.min_y() + position.at.y * 2.0)).abs() < 1e-9);
    }

    #[test]
    fn an_offset_stays_inside_the_content() {
        let pages = [LETTER];
        let geometry = lay_out(&pages, PdfLayout::Continuous, 1.0, VIEW, 0);
        let far = Position {
            page: 0,
            at: Point::new(0.0, 5000.0),
            lead: Point::ZERO,
        };
        assert_eq!(
            far.offset(&geometry, VIEW).y,
            geometry.content.height - VIEW.height
        );
        assert_eq!(Position::top_of(0).offset(&geometry, VIEW), Point::ZERO);
    }

    #[test]
    fn a_page_taller_than_the_view_is_in_view_while_it_is_across_the_middle() {
        let pages = [LETTER; 3];
        let layout = PdfLayout::Continuous;
        let geometry = lay_out(&pages, layout, 1.0, VIEW, 0);
        let page = |y: f64| page_in_view(&geometry, layout, Point::new(0.0, y), VIEW);
        assert_eq!(page(0.0), 0);
        // Neither page has half of itself in view here, and the second is across the middle.
        assert_eq!(page(600.0), 1);
        assert_eq!(page(geometry.content.height - VIEW.height), 2);
    }

    #[test]
    fn short_pages_are_in_view_from_the_first_to_the_last() {
        // Four landscape pages in a tall view, as a slide deck is on a phone: two pages and
        // part of a third show at once.
        let pages = [Size::new(792.0, 612.0); 4];
        let view = Size::new(420.0, 700.0);
        let layout = PdfLayout::Continuous;
        let geometry = lay_out(&pages, layout, 0.5, view, 0);
        let page = |y: f64| page_in_view(&geometry, layout, Point::new(0.0, y), view);
        let top_of = |index: usize| geometry.frames[index].expect("shown").min_y() - GAP;
        let end = geometry.content.height - view.height;
        // The document opens on its first page, though the second is across the middle.
        assert_eq!(page(0.0), 0);
        // A jump to a page puts it at the top of the view, and that is the page in view.
        assert_eq!(page(top_of(1)), 1);
        // The end of the document is its last page, though the one before shows whole too.
        assert_eq!(page(end - 10.0), 2);
        assert_eq!(page(end), 3);
    }

    #[test]
    fn the_end_of_facing_pages_is_the_first_page_of_the_last_row() {
        let pages = [LETTER; 6];
        let layout = PdfLayout::TwoUpContinuous;
        let geometry = lay_out(&pages, layout, 0.5, VIEW, 0);
        let end = geometry.content.height - VIEW.height;
        assert_eq!(page_in_view(&geometry, layout, Point::ZERO, VIEW), 0);
        assert_eq!(
            page_in_view(&geometry, layout, Point::new(0.0, end), VIEW),
            4
        );
    }

    #[test]
    fn a_caret_lands_between_the_nearest_characters() {
        let text = two_lines();
        assert_eq!(text.caret_at(Point::new(101.0, 105.0)), Some(0));
        assert_eq!(text.caret_at(Point::new(108.0, 105.0)), Some(1));
        // Beside a line, level with it: that line's end.
        assert_eq!(text.caret_at(Point::new(500.0, 125.0)), Some(25));
        // Above everything: the first line.
        assert_eq!(text.caret_at(Point::new(90.0, 0.0)), Some(0));
    }

    #[test]
    fn a_range_draws_one_rectangle_a_line() {
        let text = two_lines();
        let rects = text.line_rects(6, 19);
        assert_eq!(rects.len(), 2);
        assert_eq!(rects[0], Rect::new(160.0, 100.0, 50.0, 12.0));
        assert_eq!(rects[1], Rect::new(100.0, 120.0, 70.0, 12.0));
        assert_eq!(text.string(6, 19), "world\nLantern");
    }

    #[test]
    fn a_search_ignores_case_and_line_breaks() {
        let text = two_lines();
        let needle: Vec<char> = "LANTERN".chars().map(folded).collect();
        assert_eq!(text.occurrences(&needle), [(12, 19)]);
        let across: Vec<char> = "world lantern".chars().map(folded).collect();
        assert_eq!(text.occurrences(&across), [(6, 19)]);
        let nothing: Vec<char> = "zeppelin".chars().map(folded).collect();
        assert_eq!(text.occurrences(&nothing), []);
    }

    #[test]
    fn a_word_is_found_around_a_character() {
        let text = two_lines();
        assert_eq!(text.word_at(7), (6, 11));
        assert_eq!(text.string(6, 11), "world");
        // A space is its own range.
        assert_eq!(text.word_at(5), (5, 6));
    }

    #[test]
    fn a_markup_lists_the_text_it_covers() {
        let text = two_lines();
        let areas = [Rect::new(160.0, 98.0, 50.0, 16.0)];
        assert_eq!(text.covered(&areas), "world");
    }

    // ---- A viewer at work: the guide, in a view of a known size ------------------------------

    use std::path::Path;

    use day_mock::MockToolkit;
    use day_pieces::Decorate;
    use day_reactive::flush_sync;
    use day_spec::{Modifiers, WindowOptions};

    use crate::PdfController;

    /// Day points to a page point when the guide's widest page, 792 points, fits [`VIEW`].
    const FITTED: f64 = 776.0 / 792.0;

    /// The bundled guide open in a viewer. A test build runs the worker on the calling thread,
    /// so the document and the text of the pages in view are there by the time [`reader`]
    /// returns.
    struct Reader {
        viewer: Rc<Viewer>,
        page: Signal<usize>,
        zoom: Signal<PdfZoom>,
        selection: Signal<String>,
        /// The addresses of the links followed out of the document.
        followed: Rc<RefCell<Vec<String>>>,
    }

    /// The guide in a viewer 800 points wide and 600 tall.
    fn reader() -> Reader {
        reader_in(VIEW)
    }

    /// The guide in a viewer of a size, which is the size of the window it fills.
    fn reader_in(view: Size) -> Reader {
        day_core::uninstall_tree();
        let (mock, _probe) = MockToolkit::new();
        let page = Signal::new(0usize);
        let zoom = Signal::new(PdfZoom::FitWidth);
        let selection = Signal::new(String::new());
        let controller = PdfController::new();
        let followed = Rc::new(RefCell::new(Vec::new()));
        let links = followed.clone();
        let guide = Path::new(env!("CARGO_MANIFEST_DIR")).join("demo/resource/assets/sample.pdf");
        let options = WindowOptions::default()
            .title("test")
            .size(view.width, view.height);
        day_core::launch_with(mock, options, move || {
            crate::pdf(PdfSource::path(guide))
                .page(page)
                .zoom(zoom)
                .selection(selection)
                .controller(controller)
                .on_link(move |address| links.borrow_mut().push(address.to_owned()))
                .any()
        });
        flush_sync();
        let viewer = controller
            .viewer
            .get_untracked()
            .and_then(|viewer| viewer.upgrade())
            .expect("the viewer is attached to its controller");
        viewer.view.set(view);
        viewer.change(State::refresh);
        flush_sync();
        Reader {
            viewer,
            page,
            zoom,
            selection,
            followed,
        }
    }

    impl Reader {
        /// Where a point on a page (in page points) is in the view.
        fn in_view(&self, page: usize, at: Point) -> Point {
            let state = self.viewer.state.borrow();
            let geometry = state.geometry(VIEW);
            let offset = state.position.offset(&geometry, VIEW);
            let frame = geometry.frames[page].expect("the page is laid out");
            Point::new(
                frame.origin.x + at.x * geometry.scale - offset.x,
                frame.origin.y + at.y * geometry.scale - offset.y,
            )
        }

        /// The characters of the first place `words` appears on a page, as rectangles in page
        /// points.
        fn letters(&self, page: usize, words: &str) -> Vec<Rect> {
            let state = self.viewer.state.borrow();
            let text = state.texts.get(&page).expect("the page's text has arrived");
            let needle: Vec<char> = words.chars().map(folded).collect();
            let (start, end) = text.occurrences(&needle)[0];
            text.rects[start..end].to_vec()
        }

        /// The middle of a rectangle on a page, in the view.
        fn middle(&self, page: usize, rect: &Rect) -> Point {
            self.in_view(
                page,
                Point::new(
                    rect.origin.x + rect.size.width / 2.0,
                    rect.origin.y + rect.size.height / 2.0,
                ),
            )
        }

        fn key(&self, key: Key) {
            self.viewer.keyed(&KeyEvent::new(key, Modifiers::NONE));
            flush_sync();
        }

        /// A drag from one place in the view to another.
        fn drag(&self, from: Point, to: Point, touch: bool) {
            let by = Point::new(to.x - from.x, to.y - from.y);
            for (phase, at, moved) in [
                (DragPhase::Began, from, Point::ZERO),
                (DragPhase::Changed, to, by),
                (DragPhase::Ended, to, by),
            ] {
                self.viewer.dragged(&Drag::new(phase, at, moved), touch);
            }
            flush_sync();
        }
    }

    #[test]
    fn the_pages_in_view_bring_their_text() {
        let reader = reader();
        let state = reader.viewer.state.borrow();
        assert!(state.ready());
        // The widest page, the sixth, fits the view's width less the margin on each side.
        assert!((state.geometry(VIEW).scale - FITTED).abs() < 1e-9);
        assert!(state.texts.contains_key(&0));
        // Five chapters and an address on the web.
        assert_eq!(state.links[&0].len(), 6);
    }

    #[test]
    fn a_double_press_selects_the_word_under_it() {
        let reader = reader();
        let word = reader.letters(0, "sample");
        reader.viewer.double_tapped(reader.middle(0, &word[2]));
        flush_sync();
        assert_eq!(reader.selection.get_untracked(), "sample");
        // A press that is not on a link lets go of the selection.
        reader
            .viewer
            .tapped(reader.in_view(0, Point::new(600.0, 780.0)));
        flush_sync();
        assert_eq!(reader.selection.get_untracked(), "");
    }

    #[test]
    fn a_mouse_drags_out_a_selection() {
        let reader = reader();
        let words = reader.letters(0, "This document");
        let (first, last) = (words[0], words[words.len() - 1]);
        let from = reader.in_view(
            0,
            Point::new(
                first.origin.x + 0.5,
                first.origin.y + first.size.height / 2.0,
            ),
        );
        let to = reader.in_view(
            0,
            Point::new(last.max_x() - 0.5, last.origin.y + last.size.height / 2.0),
        );
        reader.drag(from, to, false);
        assert_eq!(reader.selection.get_untracked(), "This document");
        assert_eq!(reader.page.get_untracked(), 0);
    }

    #[test]
    fn a_finger_moves_the_pages_and_keeps_the_selection() {
        let reader = reader();
        let word = reader.letters(0, "sample");
        reader.viewer.double_tapped(reader.middle(0, &word[2]));
        // Up by more than a page, which is 776 points tall at this scale.
        reader.drag(Point::new(400.0, 560.0), Point::new(400.0, -540.0), true);
        assert_eq!(reader.page.get_untracked(), 1);
        assert_eq!(reader.selection.get_untracked(), "sample");
    }

    #[test]
    fn a_press_on_a_link_follows_it() {
        let reader = reader();
        let links = reader.viewer.state.borrow().links[&0].clone();
        let inside = links
            .iter()
            .find(|link| link.page == Some(3))
            .expect("the first page links to the fourth");
        // The pointer shows what a press would do.
        let at = reader.middle(0, &inside.area);
        assert_eq!(
            reader.viewer.state.borrow().cursor_at(at, VIEW),
            Cursor::Pointer
        );
        reader.viewer.tapped(at);
        flush_sync();
        assert_eq!(reader.page.get_untracked(), 3);
        assert!(reader.followed.borrow().is_empty());

        reader.key(Key::Home);
        let outside = links
            .iter()
            .find(|link| !link.address.is_empty())
            .expect("the first page links to the web");
        reader.viewer.tapped(reader.middle(0, &outside.area));
        flush_sync();
        assert_eq!(*reader.followed.borrow(), ["https://daybrite.dev"]);
        assert_eq!(reader.page.get_untracked(), 0);
    }

    #[test]
    fn the_pointer_is_a_text_cursor_over_text() {
        let reader = reader();
        let word = reader.letters(0, "sample");
        let state = reader.viewer.state.borrow();
        assert_eq!(
            state.cursor_at(reader.middle(0, &word[0]), VIEW),
            Cursor::Text
        );
        let margin = reader.in_view(0, Point::new(4.0, 4.0));
        assert_eq!(state.cursor_at(margin, VIEW), Cursor::Default);
    }

    #[test]
    fn keys_move_through_the_document() {
        let reader = reader();
        reader.key(Key::ArrowRight);
        assert_eq!(reader.page.get_untracked(), 1);
        reader.key(Key::ArrowLeft);
        assert_eq!(reader.page.get_untracked(), 0);
        reader.key(Key::End);
        assert_eq!(reader.page.get_untracked(), 5);
        reader.key(Key::Home);
        assert_eq!(reader.page.get_untracked(), 0);
        // Most of a view at a time, which puts the second page across the middle.
        reader.key(Key::PageDown);
        assert_eq!(reader.page.get_untracked(), 1);
        reader.key(Key::PageUp);
        assert_eq!(reader.page.get_untracked(), 0);
        // A line at a time.
        reader.key(Key::ArrowDown);
        let state = reader.viewer.state.borrow();
        let offset = state.position.offset(&state.geometry(VIEW), VIEW);
        assert!((offset.y - 48.0).abs() < 1e-9);
    }

    #[test]
    fn two_fingers_pan_and_pinch() {
        let reader = reader();
        let middle = Point::new(400.0, 300.0);
        reader.viewer.panned(&Pan::new(
            DragPhase::Changed,
            Point::new(0.0, -1100.0),
            middle,
        ));
        flush_sync();
        assert_eq!(reader.page.get_untracked(), 1);

        for (phase, scale) in [
            (DragPhase::Began, 1.0),
            (DragPhase::Changed, 1.5),
            (DragPhase::Ended, 2.0),
        ] {
            reader.viewer.pinched(&Pinch::new(phase, scale, middle));
        }
        flush_sync();
        let PdfZoom::Scale(scale) = reader.zoom.get_untracked() else {
            panic!("a pinch leaves a scale");
        };
        assert!((scale - 2.0 * FITTED).abs() < 1e-9);
        // The place under the fingers stayed under them.
        assert_eq!(reader.page.get_untracked(), 1);
    }

    #[test]
    fn a_jump_names_its_page_until_the_reader_scrolls() {
        // A view the shape of a phone's. The fifth and sixth pages both fit in it, so the
        // document's end keeps the fifth from reaching the top of the view.
        let reader = reader_in(Size::new(400.0, 720.0));
        assert_eq!(reader.page.get_untracked(), 0);

        reader.viewer.apply(&Command::GoTo(4));
        flush_sync();
        assert_eq!(reader.page.get_untracked(), 4);
        // The next page is already in view: the pages stay where they are and the number
        // moves on, and back.
        reader.key(Key::ArrowRight);
        assert_eq!(reader.page.get_untracked(), 5);
        reader.key(Key::ArrowLeft);
        assert_eq!(reader.page.get_untracked(), 4);

        // A finger moves the pages down a little, then back up to the document's end, which
        // is its last page.
        let middle = Point::new(200.0, 360.0);
        reader
            .viewer
            .panned(&Pan::new(DragPhase::Changed, Point::new(0.0, 30.0), middle));
        flush_sync();
        assert_eq!(reader.page.get_untracked(), 4);
        reader.viewer.panned(&Pan::new(
            DragPhase::Changed,
            Point::new(0.0, -30.0),
            middle,
        ));
        flush_sync();
        assert_eq!(reader.page.get_untracked(), 5);

        reader.key(Key::Home);
        assert_eq!(reader.page.get_untracked(), 0);
    }

    #[test]
    fn select_all_takes_the_text_of_the_page_in_view() {
        let reader = reader();
        reader.viewer.apply(&Command::SelectAll);
        flush_sync();
        let all = reader.selection.get_untracked();
        assert!(all.starts_with("A Short Guide"));
        assert!(all.contains("daybrite.dev"));
        reader.viewer.apply(&Command::ClearSelection);
        flush_sync();
        assert_eq!(reader.selection.get_untracked(), "");
    }

    /// Take a page's text back out of a viewer, as when the worker has yet to send it.
    fn text_on_its_way(reader: &Reader, page: usize) -> Reply {
        let mut state = reader.viewer.state.borrow_mut();
        let text = state
            .texts
            .remove(&page)
            .expect("the page's text has arrived");
        Reply::Text {
            serial: state.serial,
            page,
            text: Rc::unwrap_or_clone(text),
            links: Vec::new(),
        }
    }

    #[test]
    fn select_all_waits_for_the_text_of_the_page() {
        let reader = reader();
        let text = text_on_its_way(&reader, 0);
        reader.viewer.apply(&Command::SelectAll);
        flush_sync();
        assert_eq!(reader.selection.get_untracked(), "");
        reader.viewer.receive(text);
        flush_sync();
        assert!(
            reader
                .selection
                .get_untracked()
                .starts_with("A Short Guide")
        );
    }

    #[test]
    fn a_page_turn_lets_go_of_a_select_all_that_is_waiting() {
        let reader = reader();
        let text = text_on_its_way(&reader, 0);
        reader.viewer.apply(&Command::SelectAll);
        reader.viewer.apply(&Command::GoTo(3));
        flush_sync();
        assert_eq!(reader.page.get_untracked(), 3);
        reader.viewer.receive(text);
        flush_sync();
        assert_eq!(reader.selection.get_untracked(), "");
    }

    #[test]
    fn a_view_too_short_for_a_scroll_thumb_has_none() {
        let reader = reader();
        let state = reader.viewer.state.borrow();
        let small = Size::new(800.0, 30.0);
        let geometry = state.geometry(small);
        assert_eq!(State::thumb(&geometry, Point::ZERO, small), None);
        assert!(State::thumb(&state.geometry(VIEW), Point::ZERO, VIEW).is_some());
    }
}
