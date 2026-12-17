---
title: "PDF"
description: "How the PDF viewer piece is built: a document read and drawn by Hayro, and a viewer drawn on a Day canvas, the same on every platform."
---

<!--
Copyright © The Daybrite Project
SPDX-License-Identifier: CC-BY-SA-4.0
-->

> **Status: shipped.** The demo's walkthrough passes on macos-appkit, ios-uikit,
> android-material, windows-winui, linux-gtk, linux-qt, macos-gtk, macos-qt, and web-dom.
> On harmony-arkui it has run on the emulator in the project's CI, and has yet to run on a
> device.

`pdf()` is a Day piece with no native half. [Hayro](https://github.com/LaurenzV/hayro), a PDF
renderer written in Rust, reads a document and rasterizes its pages, and the piece draws the
viewer around them on a Day `canvas`. The [README](../README.md) covers the API. This page
covers how the three source files are built and how they are tested.

| File | What it holds |
|---|---|
| `src/lib.rs` | The public vocabulary, `PdfController`, and the `Pdf` piece, which carries a viewer's reports to the app's bindings and the app's changes to the viewer |
| `src/viewer.rs` | The viewer: page layout, scrolling and zoom, selection, search, links, input, drawing, and the worker a document lives on |
| `src/document.rs` | The document: what the viewer asks of Hayro |

## The piece and its viewer

The piece owns the app's bindings and knows nothing else about the viewer. It hands the viewer
`Command`s and takes its `Report`s, two enums private to the crate:

- A command is `Open`, `Password`, `GoTo`, `Step`, `Layout`, `Zoom`, `ZoomBy`, `Find`,
  `FindStep`, `Reveal`, `SelectAll`, `SelectMatch`, `ClearSelection`, or `Copy`. A reactive
  input of the piece sends one when its value changes, and a `PdfController` sends one for each
  of its methods.
- A report is `Empty`, `Loading`, `Ready` (with the page count), `Locked`, `Failed` (with the
  reason), `Page`, `Zoom`, `Selection`, `Matches`, `Annotations`, `Outline`, or `Link`. The
  piece writes each to the binding the app gave for it, and only when the value differs, so a
  report that repeats the current state wakes nothing. A viewer that lets go of a document
  reports an empty outline, no annotations, no matches, and no selection before it opens the
  next one, and the piece holds the page count at 0 until that one is `Ready`, so an app never
  shows one document's numbers beside another's password prompt.

The page and the zoom are two-way. The piece remembers the value the viewer last reported, so
the write that carries a report into the app's binding is not sent back as a command.

A viewer starts from the values its inputs hold when it is built (`Start`): the layout and the
zoom first, then the password and the source, then the page and the search, so a document
opens into its settings.

## The document

`src/document.rs` is a `Document` over Hayro's `Pdf`. It is created, used, and dropped on the
viewer's worker.

- **Opening.** `Pdf::new_with_password` reports a protected document, which becomes
  `PdfState::Locked`. A file that is not a PDF document and an encryption scheme Hayro does not
  read become `PdfState::Failed` with the reason.
- **Pages.** A page, or the part of one in view, is rasterized with `hayro::render_into` under
  a transform that scales it and moves the part wanted to the origin. Hayro's canvas counts
  pixels in 16 bits, which caps a side at 16,384. The pixels leave as a 32-bit BMP, which every
  toolkit's image decoder reads and which costs one pass and no compression to write.
- **Text.** Text comes from interpreting the page into a `Device` that keeps glyph runs and
  drops the drawing. Each glyph gives its Unicode text and a box from its advance and the font
  size. `assemble` adds the spaces and line breaks a PDF does not store, from the gaps between
  boxes.
- **Links, contents, and annotations.** These are read from the document's dictionaries with
  Hayro's parser: destinations by page object, by name through the name tree, and through
  `GoTo` actions, with a depth limit against documents that go in circles. Hayro draws an
  annotation's appearance stream with its page.
- **Coordinates.** A PDF measures from the bottom-left corner of a box that need not start at
  zero and may be rotated. Everything leaves this file in points from the page's top-left
  corner, y down, which is how the viewer lays pages out.
- **Files.** A `PdfSource::Path` is read on the worker with `std::fs`. A browser has no file
  system. There Day's file picker keeps the picked file's bytes and returns a path under
  `/day-web/` that names them, and the piece reads that path with `FileUrl::read`, so an app
  passes a picker's path to the viewer the same way on every target.
- **Untrusted input.** Each call into Hayro runs under `catch_unwind`: a panic fails that one
  page and the worker goes on. A call that does not return stops the document's worker, and on
  the web the page. Hayro 0.10.0 does this on two files of its own test suite; both return at
  once on its main branch.
- **Fonts.** Fonts a document names without embedding come from Hayro's stand-ins for the
  standard fourteen. For the four CJK character collections `settings` reads one system font
  per collection (`cjk_fonts`, `font_dirs`), once per document, and Hayro maps the document's
  character codes to it through the collection.

## The viewer

`src/viewer.rs` is a Day `canvas` and the state behind it.

- **The worker.** A document lives on a worker thread, because drawing a page takes long enough
  to stall scrolling. The UI thread keeps page sizes, page images, and the text and links of
  the pages in view, and asks the worker for the rest through a job queue. The worker answers
  through `day_reactive::on_main`. The UI thread drops the jobs a newer state made pointless,
  such as a page that scrolled out of view or a search that was replaced. Select All can
  arrive before the text of its page does, right after a page turn. The viewer keeps the
  command and makes the selection when the text arrives, unless the reader has turned the page
  or selected something else by then.
- **One thread on the web.** There the viewer keeps the worker's state itself, and `pump`
  carries out one job each time the event loop comes around, so the page takes input between
  two page images. `day_core::frame::now_secs()` is the clock on every target, since the web
  has no `Instant`. The crate's tests run the worker the same way, which keeps a test on one
  thread.
- **Page images.** A page is drawn twice: whole, at up to 2,200 pixels on its long side, and
  then the part in view at the zoom's full scale, up to 4,096 pixels. The second image is what
  keeps a magnified page sharp.
- **Geometry.** Geometry is separate from state. `lay_out` places pages for a layout and a
  scale, and a `Position` names a place in the document that survives a change of scale or
  layout. Fitting the width fits the widest row of pages, and a narrower page is centered.
- **The page in view.** In a scrolling layout the page reported is the first with half of
  itself in view. A page magnified until no page has half of itself in view is reported while
  it is across the middle of the view. At the end of the document the last row of pages is
  reported, so scrolling can always reach the last page number. A jump (`go_to`, a page turn,
  `reveal`, a search step) names its page until the reader scrolls. That matters on a phone,
  where two short pages fit at the end of a document and a jump to the first of them cannot
  bring it to the top of the view.
- **Two pages.** In a two-page layout the facing pages meet at the middle of the view, and a
  last page with no partner keeps its side.
- **Drags.** A drag follows `day::primary_pointer()`. A mouse or a pencil drags out a
  selection. A finger moves the pages, and when it lifts they glide on at its speed, paced by
  the window's frame clock and slowing by a constant share each second.
- **Drawing.** The canvas clips its drawing to its bounds, since not every toolkit's canvas
  does. A view too short to hold a scroll thumb draws none.

## Testing

`cargo test` runs everything, on any host, with no toolkit:

- `src/document.rs` opens the demo's two documents and checks page sizes, a drawn page's size,
  text with its spaces and line breaks, the table of contents, links, annotations, the
  password, and a document held in memory.
- `src/viewer.rs` checks layout, positions, text ranges, and search on values, then opens the
  guide in a viewer 800 points wide and 600 tall and drives it: a double press on a word, a
  mouse drag across a phrase, a finger moving the pages, a press on each kind of link, the
  keys, a two-finger pan, and a pinch.
- `src/lib.rs` runs the piece on Day's mock toolkit: a document opens into the app's bindings,
  the page and the zoom go both ways, a search reports and steps through its matches, a
  protected document waits for its password, and a new source replaces the document.
- `demo/dayscript/demo.yaml` is the walkthrough for every target. It names no place on a page,
  so it holds at any window size and on a phone.

Dayscript gestures are injected into Day, so they show what the viewer does with a tap, a drag,
or a pinch. The toolkit's gesture recognizers are exercised by a real pointer.

The walkthrough opens a file through the picker on the desktop targets only. A scripted picker
answers with a path on the machine that runs the script, which a phone and a browser tab cannot
read. On the web a picked file is checked in a browser, with its own file picker.

The sample documents are written by `demo/tools/sample-pdf.py`, which has no dependencies. Run
it again after changing it, and update the tests and the walkthrough that count its pages,
matches, and annotations.
