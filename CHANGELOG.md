<!--
Copyright © The Daybrite Project
SPDX-License-Identifier: CC-BY-SA-4.0
-->

# Changelog

## 0.1.0

New:

- `pdf()`: a PDF viewer drawn on a Day canvas over [Hayro](https://github.com/LaurenzV/hayro),
  a PDF renderer written in Rust. It runs on every platform Day has, the web included, and a
  document looks the same on each.
- The viewer's bindings: `.page`, `.page_count`, `.layout`, `.zoom`, `.state`, `.password`,
  `.selection`, `.find`, `.annotations`, `.outline`, `.controller`, and `.on_link`.
- Four layouts: a scrolling column, one page at a time, two facing pages, and facing pages in a
  scrolling column.
- `PdfController`: page turns, zoom steps, search steps, `reveal`, `select_all`,
  `select_match`, `clear_selection`, and `copy`.
- Text selection with a mouse or a double press, search with every match marked, links, the
  table of contents, and a list of the annotations a document carries.
- On a touch screen one finger moves the pages, which glide on when it lifts.
- The demo app, a PDF reader, and its walkthrough.
