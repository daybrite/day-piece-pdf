// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

//! day-piece-pdf: a PDF viewer for Day apps.
//!
//! An external Day Piece with no native half. [Hayro](https://github.com/LaurenzV/hayro), a PDF
//! renderer written in Rust, reads a document and rasterizes its pages, and this crate draws
//! the viewer around them on a Day `canvas`: pages that scroll or turn, zoom, text selection,
//! search, links, the table of contents, and the annotations a document carries. The same
//! code draws the same pixels on every platform Day has, the web included.
//!
//! ```ignore
//! let page = Signal::new(0);
//! let pages = Signal::new(0);
//! let query = Signal::new(String::new());
//! let found = Signal::new(PdfMatches::default());
//! let viewer = PdfController::new();
//! pdf(PdfSource::path("/books/manual.pdf"))
//!     .page(page)             // the page in view, both ways
//!     .page_count(pages)
//!     .layout(PdfLayout::Continuous)
//!     .find(PdfFind::new(query).matches(found))
//!     .controller(viewer)     // viewer.next_page(), viewer.find_next(), viewer.copy(), …
//! ```
//!
//! The viewer reads documents and does not write them. It shows the highlights, notes, and
//! other annotations a document came with and lists them ([`Pdf::annotations`]); it adds none
//! and saves nothing.
//!
//! Page coordinates are PDF points (1/72 inch) from the page's top-left corner, y down, the way
//! Day lays out everything else.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;

use day_core::{BuildCx, Piece, RNode};
use day_pieces::{Decorated, IntoReactive, Reactive};
use day_reactive::{AnyBinding, Binding, Signal, watch};
use day_spec::{Color, Rect};

// The document: Hayro's parser and rasterizer, asked for what the viewer needs.
mod document;
// The viewer: everything a reader sees and does, drawn on a canvas.
mod viewer;

// ---------------------------------------------------------------------------------------------
// The vocabulary
// ---------------------------------------------------------------------------------------------

/// Where the document comes from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PdfSource {
    /// No document: the viewer is empty.
    #[default]
    None,
    /// A file on disk, such as the path a file picker returned. On the web, where there is no
    /// disk, a picker's path names the picked file's bytes, and the viewer reads those.
    Path(PathBuf),
    /// The document's bytes, such as a bundled asset or a download.
    Bytes(Arc<Vec<u8>>),
}

impl PdfSource {
    /// A file on disk.
    pub fn path(path: impl Into<PathBuf>) -> Self {
        PdfSource::Path(path.into())
    }

    /// The document's bytes.
    pub fn bytes(bytes: impl Into<Arc<Vec<u8>>>) -> Self {
        PdfSource::Bytes(bytes.into())
    }

    /// Whether there is no document.
    pub fn is_none(&self) -> bool {
        matches!(self, PdfSource::None)
    }
}

impl From<PathBuf> for PdfSource {
    fn from(path: PathBuf) -> Self {
        PdfSource::Path(path)
    }
}

impl From<&Path> for PdfSource {
    fn from(path: &Path) -> Self {
        PdfSource::Path(path.to_path_buf())
    }
}

impl From<Arc<Vec<u8>>> for PdfSource {
    fn from(bytes: Arc<Vec<u8>>) -> Self {
        PdfSource::Bytes(bytes)
    }
}

impl From<Vec<u8>> for PdfSource {
    fn from(bytes: Vec<u8>) -> Self {
        PdfSource::Bytes(Arc::new(bytes))
    }
}

impl<T: Into<PdfSource>> From<Option<T>> for PdfSource {
    fn from(source: Option<T>) -> Self {
        source.map_or(PdfSource::None, Into::into)
    }
}

/// How the pages are laid out and moved through.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PdfLayout {
    /// One column of pages that scrolls from the first to the last.
    #[default]
    Continuous,
    /// One page at a time; moving on replaces it with the next.
    SinglePage,
    /// Facing pages, two at a time.
    TwoUp,
    /// Facing pages in a scrolling column.
    TwoUpContinuous,
}

impl PdfLayout {
    /// Whether the layout scrolls through every page, as opposed to showing one spread.
    pub fn is_continuous(self) -> bool {
        matches!(self, PdfLayout::Continuous | PdfLayout::TwoUpContinuous)
    }

    /// How many pages sit side by side.
    pub fn columns(self) -> usize {
        match self {
            PdfLayout::Continuous | PdfLayout::SinglePage => 1,
            PdfLayout::TwoUp | PdfLayout::TwoUpContinuous => 2,
        }
    }
}

/// How large the pages are drawn.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum PdfZoom {
    /// The page's width fills the viewer.
    #[default]
    FitWidth,
    /// The whole page fits in the viewer.
    FitPage,
    /// A fixed scale: `1.0` draws one PDF point as one Day point.
    Scale(f64),
}

impl PdfZoom {
    /// The smallest scale the viewer zooms out to.
    pub const MIN_SCALE: f64 = 0.1;
    /// The largest scale the viewer zooms in to.
    pub const MAX_SCALE: f64 = 10.0;
}

/// What the viewer is showing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PdfState {
    /// No document.
    #[default]
    Empty,
    /// The document is being opened.
    Loading,
    /// The document is open and its pages are on screen.
    Ready,
    /// The document is encrypted and needs a password ([`Pdf::password`]).
    Locked,
    /// The document could not be opened; the text says why.
    Failed(String),
}

impl PdfState {
    /// The locale-independent label a script can assert on.
    pub fn label(&self) -> &'static str {
        match self {
            PdfState::Empty => "empty",
            PdfState::Loading => "loading",
            PdfState::Ready => "ready",
            PdfState::Locked => "locked",
            PdfState::Failed(_) => "failed",
        }
    }
}

/// The kind of an annotation in the document.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PdfAnnotationKind {
    /// A highlight over text.
    Highlight,
    /// A line under text.
    Underline,
    /// A line through text.
    Strikethrough,
    /// A note pinned to a point on the page.
    Note,
    /// A freehand stroke.
    Ink,
    /// Text typed onto the page.
    FreeText,
    /// Any other annotation the document carries: a shape, a stamp, a signature.
    Other,
}

impl PdfAnnotationKind {
    /// The locale-independent label a script can assert on.
    pub fn label(self) -> &'static str {
        match self {
            PdfAnnotationKind::Highlight => "highlight",
            PdfAnnotationKind::Underline => "underline",
            PdfAnnotationKind::Strikethrough => "strikethrough",
            PdfAnnotationKind::Note => "note",
            PdfAnnotationKind::Ink => "ink",
            PdfAnnotationKind::FreeText => "text",
            PdfAnnotationKind::Other => "other",
        }
    }
}

/// Names one annotation in the open document: its page and its place in that page's list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PdfAnnotationId {
    page: usize,
    position: usize,
}

/// One annotation the document carries.
#[derive(Clone, Debug, PartialEq)]
pub struct PdfAnnotation {
    pub id: PdfAnnotationId,
    /// The page it sits on, from 0.
    pub page: usize,
    pub kind: PdfAnnotationKind,
    pub color: Color,
    /// Where it sits on the page, in points from the page's top-left corner.
    pub bounds: Rect,
    /// A note's text. For a markup with no comment of its own, the text it covers.
    pub text: String,
}

/// One entry of the document's table of contents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PdfOutlineItem {
    pub title: String,
    /// The page the entry leads to, from 0.
    pub page: usize,
    /// How deep the entry is nested: 0 for a chapter, 1 for a section in it.
    pub depth: usize,
}

/// The result of a search: how many places match, and which one is shown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PdfMatches {
    pub count: usize,
    /// The match the viewer has scrolled to, from 0.
    pub current: Option<usize>,
}

/// A search through the document's text: the query, and where the result is reported.
///
/// ```ignore
/// let query = Signal::new(String::new());
/// let found = Signal::new(PdfMatches::default());
/// pdf(source).find(PdfFind::new(query).matches(found))
/// ```
#[must_use]
pub struct PdfFind {
    query: Reactive<String>,
    matches: Option<AnyBinding<PdfMatches>>,
}

impl PdfFind {
    /// Search for `query`: a constant, a `Signal<String>` or a closure. Every match is marked
    /// and the first is scrolled into view; an empty query clears the search. The search
    /// ignores the difference between capital and small letters.
    pub fn new<M>(query: impl IntoReactive<String, M>) -> Self {
        PdfFind {
            query: query.into_reactive(),
            matches: None,
        }
    }

    /// Where the match count and the current match are reported.
    pub fn matches(mut self, matches: impl Binding<PdfMatches>) -> Self {
        self.matches = Some(AnyBinding::new(matches));
        self
    }
}

// ---------------------------------------------------------------------------------------------
// Between the piece and its viewer
// ---------------------------------------------------------------------------------------------

/// The state a viewer starts in.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Start {
    pub source: PdfSource,
    pub password: String,
    pub page: usize,
    pub layout: PdfLayout,
    pub zoom: PdfZoom,
    pub query: String,
}

impl Start {
    /// The start as the commands that reach it. The source comes after the settings, so the
    /// document opens into them.
    pub(crate) fn commands(&self) -> Vec<Command> {
        let mut commands = vec![Command::Layout(self.layout), Command::Zoom(self.zoom)];
        if !self.password.is_empty() {
            commands.push(Command::Password(self.password.clone()));
        }
        commands.push(Command::Open(self.source.clone()));
        if self.page > 0 {
            commands.push(Command::GoTo(self.page));
        }
        if !self.query.is_empty() {
            commands.push(Command::Find(self.query.clone()));
        }
        commands
    }
}

/// What the piece and a [`PdfController`] ask of a viewer.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Command {
    /// Show this document, replacing the one open.
    Open(PdfSource),
    /// The password for an encrypted document; unlocks the one waiting, if any.
    Password(String),
    /// Bring a page into view.
    GoTo(usize),
    /// Move by a number of pages (or spreads, in a two-up layout); negative moves back.
    Step(i32),
    Layout(PdfLayout),
    Zoom(PdfZoom),
    /// Multiply the scale: above 1 zooms in, below 1 zooms out.
    ZoomBy(f64),
    /// Search for this text; empty clears the search.
    Find(String),
    /// Move to the next match, or with `false` the previous one.
    FindStep(bool),
    /// Bring an annotation into view.
    Reveal(PdfAnnotationId),
    SelectAll,
    /// Select the text of the current search match.
    SelectMatch,
    ClearSelection,
    /// Put the selected text on the clipboard.
    Copy,
}

/// What a viewer tells the piece, which carries it to the app's bindings.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Report {
    /// No document is open.
    Empty,
    /// A document is being opened.
    Loading,
    /// The document is open, with this many pages.
    Ready(usize),
    /// The document needs a password.
    Locked,
    /// The document could not be opened.
    Failed(String),
    /// Another page came into view.
    Page(usize),
    Zoom(PdfZoom),
    /// The selected text; empty when nothing is selected.
    Selection(String),
    Matches(PdfMatches),
    Annotations(Vec<PdfAnnotation>),
    Outline(Vec<PdfOutlineItem>),
    /// The reader followed a link out of the document, to this address.
    Link(String),
}

/// What takes a viewer's reports.
pub(crate) type ReportFn = Rc<dyn Fn(Report)>;

// ---------------------------------------------------------------------------------------------
// The controller
// ---------------------------------------------------------------------------------------------

/// Commands for the viewer it is attached to with [`Pdf::controller`]: turn pages, zoom, step
/// through search results, copy the selection. A command sent while no viewer is attached does
/// nothing.
///
/// ```ignore
/// let viewer = PdfController::new();
/// toolbar_button(id!(next), res::str::next_page()).action(move || viewer.next_page());
/// ```
#[derive(Clone, Copy)]
pub struct PdfController {
    viewer: Signal<Option<Weak<viewer::Viewer>>>,
}

impl Default for PdfController {
    fn default() -> Self {
        Self::new()
    }
}

impl PdfController {
    /// A controller, attached to nothing yet.
    #[track_caller]
    pub fn new() -> Self {
        PdfController {
            viewer: Signal::new(None),
        }
    }

    fn send(self, command: &Command) {
        let viewer = day_reactive::untrack(|| self.viewer.try_get())
            .flatten()
            .and_then(|viewer| viewer.upgrade());
        if let Some(viewer) = viewer {
            viewer.apply(command);
        }
    }

    /// Bring a page into view, counting from 0.
    pub fn go_to(self, page: usize) {
        self.send(&Command::GoTo(page));
    }

    /// Move on by one page, or one spread in a two-up layout.
    pub fn next_page(self) {
        self.send(&Command::Step(1));
    }

    /// Move back by one page, or one spread in a two-up layout.
    pub fn previous_page(self) {
        self.send(&Command::Step(-1));
    }

    /// Zoom in by one step.
    pub fn zoom_in(self) {
        self.send(&Command::ZoomBy(1.25));
    }

    /// Zoom out by one step.
    pub fn zoom_out(self) {
        self.send(&Command::ZoomBy(0.8));
    }

    /// Move to the next match of the search ([`Pdf::find`]).
    pub fn find_next(self) {
        self.send(&Command::FindStep(true));
    }

    /// Move to the previous match of the search.
    pub fn find_previous(self) {
        self.send(&Command::FindStep(false));
    }

    /// Bring an annotation into view.
    pub fn reveal(self, id: PdfAnnotationId) {
        self.send(&Command::Reveal(id));
    }

    /// Select all the text of the page in view.
    pub fn select_all(self) {
        self.send(&Command::SelectAll);
    }

    /// Select the text of the current search match ([`Pdf::find`]), so it can be copied.
    pub fn select_match(self) {
        self.send(&Command::SelectMatch);
    }

    /// Drop the text selection.
    pub fn clear_selection(self) {
        self.send(&Command::ClearSelection);
    }

    /// Put the selected text on the clipboard.
    pub fn copy(self) {
        self.send(&Command::Copy);
    }
}

// ---------------------------------------------------------------------------------------------
// The piece
// ---------------------------------------------------------------------------------------------

/// What [`Pdf::on_link`] calls with a link's address.
type LinkFn = Rc<dyn Fn(&str)>;

/// A PDF viewer. Bind the page in view with `.page(signal)`, pick a layout with `.layout(..)`,
/// search with `.find(..)`, and send it commands through a [`PdfController`].
#[must_use]
pub struct Pdf {
    source: Reactive<PdfSource>,
    password: Reactive<String>,
    layout: Reactive<PdfLayout>,
    page: Option<AnyBinding<usize>>,
    page_count: Option<AnyBinding<usize>>,
    zoom: Option<AnyBinding<PdfZoom>>,
    state: Option<AnyBinding<PdfState>>,
    selection: Option<AnyBinding<String>>,
    find: Option<PdfFind>,
    annotations: Option<AnyBinding<Vec<PdfAnnotation>>>,
    outline: Option<AnyBinding<Vec<PdfOutlineItem>>>,
    controller: Option<PdfController>,
    on_link: Option<LinkFn>,
}

/// `pdf(source)`: a viewer showing `source`, a constant, a `Signal<PdfSource>` or a closure.
/// When the source changes the viewer opens the new document. The viewer fills the space it
/// is offered; constrain it with `.frame(w, h)`.
pub fn pdf<M>(source: impl IntoReactive<PdfSource, M>) -> Pdf {
    Pdf {
        source: source.into_reactive(),
        password: Reactive::Const(String::new()),
        layout: Reactive::Const(PdfLayout::Continuous),
        page: None,
        page_count: None,
        zoom: None,
        state: None,
        selection: None,
        find: None,
        annotations: None,
        outline: None,
        controller: None,
        on_link: None,
    }
}

#[day_pieces::builder(PdfBuilder)]
impl Pdf {
    /// The password for an encrypted document: a constant, a `Signal<String>` or a closure. A
    /// document that needs one reports [`PdfState::Locked`] until the right one arrives.
    pub fn password<M>(mut self, password: impl IntoReactive<String, M>) -> Self {
        self.password = password.into_reactive();
        self
    }

    /// How the pages are laid out: a constant, a `Signal<PdfLayout>` or a closure.
    pub fn layout<M>(mut self, layout: impl IntoReactive<PdfLayout, M>) -> Self {
        self.layout = layout.into_reactive();
        self
    }

    /// The page in view, from 0, both ways: it follows the reader's scrolling, and a value
    /// the app writes brings that page into view.
    pub fn page(mut self, page: impl Binding<usize>) -> Self {
        self.page = Some(AnyBinding::new(page));
        self
    }

    /// Where the document's page count is reported; 0 while no document is open.
    pub fn page_count(mut self, count: impl Binding<usize>) -> Self {
        self.page_count = Some(AnyBinding::new(count));
        self
    }

    /// The zoom, both ways: it follows a pinch as [`PdfZoom::Scale`], and a value the app
    /// writes zooms there. Without the binding the viewer fits the page width.
    pub fn zoom(mut self, zoom: impl Binding<PdfZoom>) -> Self {
        self.zoom = Some(AnyBinding::new(zoom));
        self
    }

    /// Where the viewer reports what it is showing.
    pub fn state(mut self, state: impl Binding<PdfState>) -> Self {
        self.state = Some(AnyBinding::new(state));
        self
    }

    /// Where the selected text is reported; empty while nothing is selected.
    pub fn selection(mut self, selection: impl Binding<String>) -> Self {
        self.selection = Some(AnyBinding::new(selection));
        self
    }

    /// Search the document's text.
    pub fn find(mut self, find: PdfFind) -> Self {
        self.find = Some(find);
        self
    }

    /// Where the annotations the document carries are reported when it opens: its highlights,
    /// notes, and other marks, each with its page, its place, and its text.
    pub fn annotations(mut self, annotations: impl Binding<Vec<PdfAnnotation>>) -> Self {
        self.annotations = Some(AnyBinding::new(annotations));
        self
    }

    /// Where the document's table of contents is reported when it opens.
    pub fn outline(mut self, outline: impl Binding<Vec<PdfOutlineItem>>) -> Self {
        self.outline = Some(AnyBinding::new(outline));
        self
    }

    /// Attach a controller, so the app can send this viewer commands.
    pub fn controller(mut self, controller: PdfController) -> Self {
        self.controller = Some(controller);
        self
    }

    /// Called with the address when the reader follows a link out of the document. Without
    /// it the platform opens the link.
    pub fn on_link(mut self, f: impl Fn(&str) + 'static) -> Self {
        self.on_link = Some(Rc::new(f));
        self
    }
}

/// Write to `binding` only when the value differs, so a report that repeats the current state
/// wakes nothing.
fn settle<T: PartialEq + 'static>(binding: Option<AnyBinding<T>>, value: T) {
    if let Some(binding) = binding
        && binding.get_untracked() != value
    {
        binding.set(value);
    }
}

/// Send a command whenever a reactive input changes from the value last sent.
fn follow<T: Clone + PartialEq + 'static>(
    viewer: &Rc<viewer::Viewer>,
    input: Reactive<T>,
    seed: T,
    command: impl Fn(T) -> Command + 'static,
) {
    if let Reactive::Dyn(read) = input {
        let viewer = Rc::downgrade(viewer);
        let last = RefCell::new(seed);
        watch(
            move || read(),
            move |now, _| {
                if *last.borrow() == *now {
                    return;
                }
                last.replace(now.clone());
                if let Some(viewer) = viewer.upgrade() {
                    viewer.apply(&command(now.clone()));
                }
            },
        );
    }
}

impl Piece for Pdf {
    fn build(self, cx: &mut BuildCx) -> RNode {
        let Pdf {
            source,
            password,
            layout,
            page,
            page_count,
            zoom,
            state,
            selection,
            find,
            annotations,
            outline,
            controller,
            on_link,
        } = self;
        let (query, matches) = match find {
            Some(find) => (find.query, find.matches),
            None => (Reactive::Const(String::new()), None),
        };
        let start = Start {
            source: source.get_untracked(),
            password: password.get_untracked(),
            page: page.map_or(0, AnyBinding::get_untracked),
            layout: layout.get_untracked(),
            zoom: zoom.map_or(PdfZoom::FitWidth, AnyBinding::get_untracked),
            query: query.get_untracked(),
        };

        // The page and the zoom are two-way. `shown` holds the value the viewer last reported,
        // so the write that carries a report into the binding is not sent back as a command.
        let shown_page = Rc::new(Cell::new(start.page));
        let shown_zoom = Rc::new(Cell::new(start.zoom));
        let report: ReportFn = {
            let shown_page = shown_page.clone();
            let shown_zoom = shown_zoom.clone();
            Rc::new(move |report| match report {
                Report::Empty => {
                    settle(state, PdfState::Empty);
                    settle(page_count, 0);
                }
                // A document's page count is unknown until it is open.
                Report::Loading => {
                    settle(state, PdfState::Loading);
                    settle(page_count, 0);
                }
                Report::Ready(count) => {
                    settle(page_count, count);
                    settle(state, PdfState::Ready);
                }
                Report::Locked => settle(state, PdfState::Locked),
                Report::Failed(message) => settle(state, PdfState::Failed(message)),
                Report::Page(index) => {
                    shown_page.set(index);
                    settle(page, index);
                }
                Report::Zoom(now) => {
                    shown_zoom.set(now);
                    settle(zoom, now);
                }
                Report::Selection(text) => settle(selection, text),
                Report::Matches(found) => settle(matches, found),
                Report::Annotations(list) => settle(annotations, list),
                Report::Outline(list) => settle(outline, list),
                Report::Link(address) => match &on_link {
                    Some(on_link) => on_link(&address),
                    None => day_core::open_url(&address),
                },
            })
        };

        let (node, viewer) = viewer::build(cx, &start, report);
        if let Some(controller) = controller {
            controller.viewer.set(Some(Rc::downgrade(&viewer)));
        }

        follow(&viewer, source, start.source.clone(), Command::Open);
        follow(&viewer, password, start.password.clone(), Command::Password);
        follow(&viewer, layout, start.layout, Command::Layout);
        follow(&viewer, query, start.query.clone(), Command::Find);

        if let Some(page) = page {
            let viewer = Rc::downgrade(&viewer);
            watch(
                move || page.get(),
                move |now, _| {
                    if shown_page.replace(*now) != *now
                        && let Some(viewer) = viewer.upgrade()
                    {
                        viewer.apply(&Command::GoTo(*now));
                    }
                },
            );
        }
        if let Some(zoom) = zoom {
            let viewer = Rc::downgrade(&viewer);
            watch(
                move || zoom.get(),
                move |now, _| {
                    if shown_zoom.replace(*now) != *now
                        && let Some(viewer) = viewer.upgrade()
                    {
                        viewer.apply(&Command::Zoom(*now));
                    }
                },
            );
        }
        node
    }
}

// ---------------------------------------------------------------------------------------------
// Tests: the piece from its bindings to the document and back, on the mock toolkit
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use day_core::AnyPiece;
    use day_mock::MockToolkit;
    use day_pieces::Decorate;
    use day_reactive::{Signal, flush_sync};
    use day_spec::WindowOptions;

    use super::{
        PdfAnnotation, PdfAnnotationKind, PdfController, PdfFind, PdfLayout, PdfMatches,
        PdfOutlineItem, PdfSource, PdfState, PdfZoom, pdf,
    };

    /// Launch `root` on the mock toolkit. A test build runs the viewer's worker on the calling
    /// thread, the way the web does, so a document is open by the time this returns.
    fn boot(root: impl FnOnce() -> AnyPiece + 'static) {
        day_core::uninstall_tree();
        let (mock, _probe) = MockToolkit::new();
        let options = WindowOptions::default().title("test").size(800.0, 600.0);
        day_core::launch_with(mock, options, root);
        flush_sync();
    }

    fn asset(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("demo/resource/assets")
            .join(name)
    }

    /// The bundled guide: six pages, a table of contents, one highlight and one note.
    fn guide() -> PdfSource {
        PdfSource::path(asset("sample.pdf"))
    }

    #[test]
    fn a_document_opens_into_the_bindings() {
        let state = Signal::new(PdfState::Empty);
        let pages = Signal::new(0usize);
        let page = Signal::new(0usize);
        let notes: Signal<Vec<PdfAnnotation>> = Signal::new(Vec::new());
        let contents: Signal<Vec<PdfOutlineItem>> = Signal::new(Vec::new());
        boot(move || {
            pdf(guide())
                .state(state)
                .page_count(pages)
                .page(page)
                .annotations(notes)
                .outline(contents)
                .any()
        });
        assert_eq!(state.get_untracked(), PdfState::Ready);
        assert_eq!(pages.get_untracked(), 6);
        assert_eq!(page.get_untracked(), 0);
        let contents = contents.get_untracked();
        assert_eq!(contents.len(), 13);
        assert_eq!(contents[0].depth, 0);
        let kinds: Vec<PdfAnnotationKind> =
            notes.get_untracked().iter().map(|mark| mark.kind).collect();
        assert_eq!(
            kinds,
            [PdfAnnotationKind::Highlight, PdfAnnotationKind::Note]
        );
        // A highlight has no comment of its own, so it lists the words it covers.
        assert!(
            notes
                .get_untracked()
                .iter()
                .all(|mark| !mark.text.is_empty())
        );
    }

    #[test]
    fn the_page_goes_both_ways() {
        let page = Signal::new(0usize);
        let viewer = PdfController::new();
        boot(move || pdf(guide()).page(page).controller(viewer).any());
        // The app writes a page and the viewer shows it.
        page.set(3);
        flush_sync();
        viewer.next_page();
        flush_sync();
        assert_eq!(page.get_untracked(), 4);
        viewer.previous_page();
        viewer.previous_page();
        flush_sync();
        assert_eq!(page.get_untracked(), 2);
        // A page past the end is the last one.
        viewer.go_to(40);
        flush_sync();
        assert_eq!(page.get_untracked(), 5);
    }

    #[test]
    fn a_viewer_starts_on_the_page_its_binding_holds() {
        let page = Signal::new(4usize);
        let viewer = PdfController::new();
        boot(move || {
            pdf(guide())
                .page(page)
                .layout(PdfLayout::SinglePage)
                .controller(viewer)
                .any()
        });
        assert_eq!(page.get_untracked(), 4);
        viewer.next_page();
        flush_sync();
        assert_eq!(page.get_untracked(), 5);
    }

    #[test]
    fn a_two_page_layout_turns_a_spread_at_a_time() {
        let page = Signal::new(0usize);
        let layout = Signal::new(PdfLayout::SinglePage);
        let viewer = PdfController::new();
        boot(move || {
            pdf(guide())
                .page(page)
                .layout(layout)
                .controller(viewer)
                .any()
        });
        viewer.next_page();
        flush_sync();
        assert_eq!(page.get_untracked(), 1);
        layout.set(PdfLayout::TwoUp);
        flush_sync();
        // Pages 1 and 2 share a spread, which is named by its first page.
        assert_eq!(page.get_untracked(), 0);
        viewer.next_page();
        flush_sync();
        assert_eq!(page.get_untracked(), 2);
    }

    #[test]
    fn a_search_reports_its_matches_and_steps_through_them() {
        let page = Signal::new(0usize);
        let query = Signal::new(String::new());
        let found = Signal::new(PdfMatches::default());
        let selection = Signal::new(String::new());
        let viewer = PdfController::new();
        boot(move || {
            pdf(guide())
                .page(page)
                .selection(selection)
                .find(PdfFind::new(query).matches(found))
                .controller(viewer)
                .any()
        });
        query.set("lantern".to_owned());
        flush_sync();
        assert_eq!(
            found.get_untracked(),
            PdfMatches {
                count: 5,
                current: Some(0)
            }
        );
        // Every match is on the third page, which the first match brought into view.
        assert_eq!(page.get_untracked(), 2);
        viewer.find_next();
        flush_sync();
        assert_eq!(found.get_untracked().current, Some(1));
        viewer.find_previous();
        viewer.find_previous();
        flush_sync();
        assert_eq!(found.get_untracked().current, Some(4));

        viewer.select_match();
        flush_sync();
        assert_eq!(selection.get_untracked().to_lowercase(), "lantern");
        viewer.clear_selection();
        flush_sync();
        assert_eq!(selection.get_untracked(), "");

        // The guide names its one zeppelin, and has no quokka.
        query.set("ZEPPELIN".to_owned());
        flush_sync();
        assert_eq!(found.get_untracked().count, 1);
        query.set("quokka".to_owned());
        flush_sync();
        assert_eq!(found.get_untracked(), PdfMatches::default());
        query.set(String::new());
        flush_sync();
        assert_eq!(found.get_untracked(), PdfMatches::default());
    }

    #[test]
    fn an_annotation_is_brought_into_view() {
        let page = Signal::new(0usize);
        let notes: Signal<Vec<PdfAnnotation>> = Signal::new(Vec::new());
        let viewer = PdfController::new();
        boot(move || {
            pdf(guide())
                .page(page)
                .annotations(notes)
                .controller(viewer)
                .any()
        });
        let last = notes
            .get_untracked()
            .into_iter()
            .max_by_key(|mark| mark.page)
            .expect("the guide carries annotations");
        assert!(last.page > 0);
        viewer.reveal(last.id);
        flush_sync();
        assert_eq!(page.get_untracked(), last.page);
    }

    #[test]
    fn the_zoom_goes_both_ways() {
        let zoom = Signal::new(PdfZoom::FitWidth);
        let viewer = PdfController::new();
        boot(move || pdf(guide()).zoom(zoom).controller(viewer).any());
        zoom.set(PdfZoom::Scale(1.0));
        flush_sync();
        viewer.zoom_in();
        flush_sync();
        assert_eq!(zoom.get_untracked(), PdfZoom::Scale(1.25));
        viewer.zoom_out();
        flush_sync();
        assert_eq!(zoom.get_untracked(), PdfZoom::Scale(1.0));
        // The scale stops at the largest the viewer zooms to.
        zoom.set(PdfZoom::Scale(400.0));
        flush_sync();
        viewer.zoom_out();
        flush_sync();
        assert_eq!(
            zoom.get_untracked(),
            PdfZoom::Scale(PdfZoom::MAX_SCALE * 0.8)
        );
    }

    #[test]
    fn a_protected_document_waits_for_its_password() {
        let state = Signal::new(PdfState::Empty);
        let pages = Signal::new(0usize);
        let password = Signal::new(String::new());
        boot(move || {
            pdf(PdfSource::path(asset("locked.pdf")))
                .password(password)
                .state(state)
                .page_count(pages)
                .any()
        });
        assert_eq!(state.get_untracked(), PdfState::Locked);
        assert_eq!(pages.get_untracked(), 0);
        password.set("night".to_owned());
        flush_sync();
        assert_eq!(state.get_untracked(), PdfState::Locked);
        password.set("day".to_owned());
        flush_sync();
        assert_eq!(state.get_untracked(), PdfState::Ready);
        assert_eq!(pages.get_untracked(), 6);
    }

    #[test]
    fn a_new_source_replaces_the_document() {
        let source = Signal::new(PdfSource::None);
        let state = Signal::new(PdfState::Ready);
        let pages = Signal::new(9usize);
        let page = Signal::new(0usize);
        let viewer = PdfController::new();
        boot(move || {
            pdf(source)
                .state(state)
                .page_count(pages)
                .page(page)
                .controller(viewer)
                .any()
        });
        assert_eq!(state.get_untracked(), PdfState::Empty);
        assert_eq!(pages.get_untracked(), 0);

        // The bytes of a document open the way its file does.
        let bytes = std::fs::read(asset("sample.pdf")).expect("the sample is read");
        source.set(PdfSource::bytes(bytes));
        flush_sync();
        assert_eq!(state.get_untracked(), PdfState::Ready);
        assert_eq!(pages.get_untracked(), 6);
        viewer.go_to(3);
        flush_sync();
        assert_eq!(page.get_untracked(), 3);

        // A file that is not a PDF document says so, and the next document opens on its
        // first page.
        source.set(PdfSource::path(asset("../../Cargo.toml")));
        flush_sync();
        assert!(matches!(state.get_untracked(), PdfState::Failed(why) if !why.is_empty()));
        source.set(guide());
        flush_sync();
        assert_eq!(state.get_untracked(), PdfState::Ready);
        assert_eq!(page.get_untracked(), 0);

        source.set(PdfSource::None);
        flush_sync();
        assert_eq!(state.get_untracked(), PdfState::Empty);
        assert_eq!(pages.get_untracked(), 0);
    }

    #[test]
    fn a_replaced_document_leaves_nothing_behind() {
        let source = Signal::new(guide());
        let state = Signal::new(PdfState::Empty);
        let pages = Signal::new(0usize);
        let notes = Signal::new(Vec::new());
        let contents = Signal::new(Vec::new());
        let query = Signal::new("lantern".to_owned());
        let found = Signal::new(PdfMatches::default());
        let selection = Signal::new(String::new());
        let viewer = PdfController::new();
        boot(move || {
            pdf(source)
                .state(state)
                .page_count(pages)
                .annotations(notes)
                .outline(contents)
                .selection(selection)
                .find(PdfFind::new(query).matches(found))
                .controller(viewer)
                .any()
        });
        viewer.select_match();
        flush_sync();
        assert_eq!(pages.get_untracked(), 6);
        assert_eq!(notes.get_untracked().len(), 2);
        assert_eq!(contents.get_untracked().len(), 13);
        assert_eq!(found.get_untracked().count, 5);
        assert_eq!(selection.get_untracked().to_lowercase(), "lantern");

        // The protected guide has the same pages, and shows none of them before its password.
        source.set(PdfSource::path(asset("locked.pdf")));
        flush_sync();
        assert_eq!(state.get_untracked(), PdfState::Locked);
        assert_eq!(pages.get_untracked(), 0);
        assert_eq!(notes.get_untracked().len(), 0);
        assert_eq!(contents.get_untracked().len(), 0);
        assert_eq!(found.get_untracked(), PdfMatches::default());
        assert_eq!(selection.get_untracked(), "");
    }

    #[test]
    fn a_command_with_no_viewer_does_nothing() {
        let viewer = PdfController::new();
        viewer.next_page();
        viewer.copy();
    }
}
