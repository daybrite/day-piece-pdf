<!--
Copyright © The Daybrite Project
SPDX-License-Identifier: MPL-2.0
-->

# day-piece-pdf

A Day piece that shows PDF documents. [Hayro](https://github.com/LaurenzV/hayro), a PDF
renderer written in Rust, reads the document and draws its pages, and the piece draws the
viewer around them on a Day canvas. One implementation serves every platform Day has: macOS,
iOS, Android, Linux, Windows, HarmonyOS, and the web. A document looks the same on each of
them, because the same code draws it.

[Day](https://daybrite.dev/docs/) is a Rust framework for building apps with native desktop and
mobile controls, plus HTML controls on the web.

## What the viewer does

- **Pages.** One scrolling column, one page at a time, two facing pages, or facing pages in a
  scrolling column. Pages of different sizes share a document.
- **Zoom.** Fit the page's width, fit the whole page, or any scale from a tenth to ten times
  actual size. A magnified page is drawn again at its new size, so it stays sharp.
- **Text.** Select by dragging or by a double press on a word, copy the selection, and search
  the whole document with every match marked.
- **Links.** A link to a page moves the viewer there, and a link to an address goes to the app
  or to the browser.
- **Contents.** The document's table of contents, as a list an app can show beside the pages.
- **Annotations.** The highlights, notes, and other marks a document carries are drawn on
  their pages and listed with their page, kind, color, and text.
- **Passwords.** A protected document waits for its password and opens when the app gives it.
- **Input.** A mouse, a trackpad, a touch screen, and the keyboard, each the way a reader
  expects: see [Pointer, touch, and keys](#pointer-touch-and-keys).

The viewer reads documents and does not change them. It adds no annotations, fills in no forms,
and saves nothing.

## Use

Add the piece to your app's `[dependencies]` and build with the Day CLI:

```toml
day-piece-pdf = "0.*"
```

```rust
use day::prelude::*;
use day_piece_pdf::{
    pdf, PdfAnnotation, PdfController, PdfFind, PdfLayout, PdfMatches, PdfOutlineItem,
    PdfSource, PdfState,
};

fn reader(path: std::path::PathBuf) -> impl Piece {
    let page = Signal::new(0);
    let pages = Signal::new(0);
    let state = Signal::new(PdfState::Empty);
    let query = Signal::new(String::new());
    let found = Signal::new(PdfMatches::default());
    let marks: Signal<Vec<PdfAnnotation>> = Signal::new(Vec::new());
    let contents: Signal<Vec<PdfOutlineItem>> = Signal::new(Vec::new());
    let viewer = PdfController::new();

    column((
        row((
            button("Previous").action(move || viewer.previous_page()),
            label(move || format!("{} of {}", page.get() + 1, pages.get())),
            button("Next").action(move || viewer.next_page()),
            text_field(query),
            button("Find Next").action(move || viewer.find_next()),
        )),
        pdf(PdfSource::path(path))
            .page(page)                 // the page in view, from 0, both ways
            .page_count(pages)
            .state(state)               // Empty, Loading, Ready, Locked or Failed(why)
            .layout(PdfLayout::Continuous)
            .find(PdfFind::new(query).matches(found))
            .annotations(marks)         // the highlights and notes the document carries
            .outline(contents)          // its table of contents
            .controller(viewer),
    ))
}
```

The viewer fills the space its container gives it. Every input takes a constant, a `Signal`, or
a closure, and follows it afterwards.

- **Documents.** `PdfSource::path(..)` opens a file and `PdfSource::bytes(..)` a document held
  in memory, such as a bundled asset or a download. `PdfSource::None` shows nothing. Setting
  the source again replaces the document. A page in a browser has no file system, so on the
  web the one path that opens is a path Day's file picker returned, which names the picked
  file's bytes. Anything else reaches the viewer there as bytes.
- **State.** `.state(..)` reports `Empty`, `Loading`, `Ready`, `Locked`, or `Failed` with the
  reason, and `.page_count(..)` the number of pages. The count is 0 until a document is open,
  and a replaced document takes its outline, annotations, matches, and selection with it.
- **Passwords.** A protected document reports `PdfState::Locked`. Set `.password(..)` and the
  viewer tries again; a wrong password leaves the state at `Locked`.
- **Pages and zoom.** `.page(..)` and `.zoom(..)` are two-way bindings: the reader's scrolling
  and pinching write them, and the app's writes move the viewer. `PdfZoom` is `FitWidth`,
  `FitPage`, or `Scale(1.0)` for actual size. `PdfLayout` is `Continuous`, `SinglePage`,
  `TwoUp`, or `TwoUpContinuous`. The controller's `next_page()`, `previous_page()`,
  `go_to(page)`, `zoom_in()`, and `zoom_out()` are the commands a toolbar sends.
- **Search.** `.find(PdfFind::new(query).matches(found))` marks every match, scrolls to the
  first one at or after the page in view, and reports how many there are and which is shown.
  `find_next()` and `find_previous()` step through the matches, and `select_match()` turns the
  match shown into the selection. Search ignores case.
- **Selection.** `.selection(..)` reports the selected text. `copy()` puts it on the clipboard,
  `select_all()` selects the text of the page in view, and `clear_selection()` lets go of it.
- **Annotations.** `.annotations(..)` reports every annotation in the document as a
  `PdfAnnotation`: its page, kind, color, bounds in points from the page's top-left corner, and
  text. For a highlight with no comment the text is the text it covers. `reveal(id)` scrolls
  to one.
- **Contents.** `.outline(..)` reports the table of contents as `PdfOutlineItem`s with a title,
  a page, and a depth.
- **Links.** A link to a page moves the viewer. A link to an address goes to `.on_link(..)`
  when the app sets it, and to the platform's browser otherwise.

### Copy and Select All

A button or a menu item of the app's own copies with `viewer.copy()`. The standard
**Edit ▸ Copy** and **Select All**, with their keys, reach the viewer through
[Day's edit commands](https://daybrite.dev/docs/reference/menus/), which leave a focused text
field its own behavior and hand everything else to the app:

```rust
let selection = Signal::new(String::new());
let viewer = PdfController::new();

day::install_edit_commands(
    // Whether Copy is enabled.
    move || !selection.get().is_empty(),
    // What Copy copies. Day puts it on the clipboard.
    move || Some(selection.get_untracked()).filter(|text| !text.is_empty()),
    // The viewer reads documents, so it cuts and pastes nothing.
    || None,
    |_| {},
    move || viewer.select_all(),
);

pdf(source).selection(selection).controller(viewer)
```

## Pointer, touch, and keys

- **Mouse and trackpad.** A drag selects text, a double-click selects a word, and a click
  follows a link. The wheel or two fingers scroll, and a pinch zooms about the place it is
  made. The pointer becomes a text cursor over text and a hand over a link. A scroll thumb at
  the right edge shows the place in the document and can be dragged.
- **Touch.** One finger moves the pages, which glide on when it lifts. Two fingers pinch, a tap
  follows a link, and a double tap selects a word. In a paged layout a push past the edge of
  the page turns it.
- **Keyboard.** The up and down arrows scroll, Page Up and Page Down move most of a view at a
  time, the left and right arrows turn pages, and Home and End reach the ends of the document.

## Rendering

Hayro parses a document and rasterizes its pages on the CPU.

- **Sharpness.** A page is drawn whole at the screen's pixel density, up to 2,200 pixels on its
  long side. When the zoom asks for more, the part in view is drawn again at full scale, up to
  4,096 pixels, so the images a viewer holds grow with its window and not with the zoom.
- **Threads.** Pages are drawn on the viewer's worker thread, so scrolling stays smooth while a
  page arrives. The web has one thread, and there the viewer draws a page between two turns of
  the event loop.
- **Speed.** An unoptimized build takes about fifty times as long to draw a page as an
  optimized one. Optimize dependencies in your app's debug builds:

  ```toml
  [profile.dev.package."*"]
  opt-level = 2
  ```

- **Fonts.** A document usually embeds its fonts. For one it names without embedding, Hayro
  carries stand-ins for the fourteen standard fonts. For a Chinese, Japanese, or Korean font
  the piece reads a system font: Hiragino Sans, Heiti, and Apple SD Gothic Neo on Apple
  platforms, MS Gothic, Microsoft YaHei, Microsoft JhengHei, and Malgun Gothic on Windows, and
  Noto Sans CJK on Android, HarmonyOS, and Linux (`fonts-noto-cjk` on Debian and Ubuntu). A
  browser gives a page no font files, so on the web that text is left out.
- **Size.** Hayro adds about 11 MB to a stripped release executable for arm64 macOS, 6 MB of
  it code.
- **License.** This crate is MPL-2.0. Hayro is licensed under Apache-2.0 or MIT, at your
  choice.

## Limits

- The viewer adds, changes, and removes no annotations, and does not save, print, or fill in
  forms.
- An annotation is drawn when the document gives it an appearance, which the apps that write
  annotations usually do. One without an appearance is listed and not drawn.
- `select_all()` selects one page, the one in view.
- Hayro 0.10 never finishes drawing two files of its own test collection; both are corrected
  in its repository and wait for a release. Such a document leaves the viewer blank and its
  thread busy until the app quits, and on the web the page stops responding.
- A document protected by an encryption scheme Hayro does not read fails to open, and
  `PdfState::Failed` says so.

## Demo

`demo/` is PDF Demo, a reader for any PDF document: it opens files, scrolls or pages through
them, zooms, finds text, copies a selection, and lists the contents and the annotations in a
side panel. It opens on a six-page guide written by a script in the repository. See
[demo/README.md](demo/README.md).

## Tests

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```

The tests open the demo's two documents. `src/document.rs` covers what is read from them: page
sizes, a drawn page, text with its spaces and line breaks, links, the table of contents,
annotations, and the password. `src/viewer.rs` covers layout, text ranges, and search, and
drives a viewer of a known size with presses, drags, pinches, and keys. `src/lib.rs` runs the
piece on Day's mock toolkit from an app's bindings to the document and back. The demo's
walkthrough (`demo/dayscript/demo.yaml`) runs the app on each platform.
[docs/pdf.md](docs/pdf.md) describes how the piece is built.

[Source](https://github.com/daybrite/day-piece-pdf) · [MPL-2.0 license](https://github.com/daybrite/day-piece-pdf/blob/main/LICENSE)
