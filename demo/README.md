<!--
Copyright © The Daybrite Project
SPDX-License-Identifier: CC-BY-SA-4.0
-->

# PDF Demo

The demo and on-device test app for [`day-piece-pdf`](..): a reader for any PDF document. It
depends on the piece by path (`day-piece-pdf = { version = "0.*", path = ".." }`), so a change
to the piece and a change here land in one pull request and one CI run.

## Run it

```sh
day doctor
day launch -t macos-appkit
day launch -t macos-appkit --script dayscript/demo.yaml --themes light,dark
```

The same commands run the other targets in `Day.toml`: `ios-uikit`, `android-material`,
`macos-qt`, `macos-gtk`, `linux-qt`, `linux-gtk`, `windows-winui`, `harmony-arkui`, and
`web-dom`.

`PDF_DEMO_FILE` in the environment names a document to open in place of the guide:

```sh
day launch -t macos-appkit --env PDF_DEMO_FILE=/path/to/a.pdf
```

## What it does

The app opens on *A Short Guide*, a six-page document that describes the viewer and gives you
something to try on each page.

- **Open** shows the platform's file picker, limited to PDF documents. The File menu also opens
  the guide again, and a copy of it protected by the password `day`.
- The toolbar switches between scrolling, one page at a time, and two pages side by side, turns
  pages, shows the page number, and zooms.
- **Find** opens a search bar. It counts the matches, steps through them, and turns the one
  shown into the selection.
- Drag across text to select it, or double-click a word; on a touch screen, double-tap a word.
  The status row shows the selection beside a **Copy** button. **Edit ▸ Copy** and **Select
  All** act on the document too, with their usual keys.
- The side panel lists the document's table of contents and the highlights and notes it
  carries, each in the platform's own list. A row moves the viewer to its place. The table
  of contents follows the page in view: the entry that page belongs to is the selected row,
  and the list scrolls to keep it in sight. On iOS a list keeps no selected row, so the
  entry is not marked there.
- The status row shows the document's name, the page, the number of annotations, and the
  selected text.

## The walkthrough

`dayscript/demo.yaml` runs on every target. It turns pages in each layout and with the
keyboard, zooms, searches for a word that is on the third page five times, selects a match,
goes to a chapter from the table of contents and to a highlight from the list of annotations,
opens the guide from its file on the desktop targets, and unlocks the protected guide. It ends
by copying a page's text twice, with the status row's button and with **Edit ▸ Copy**.
Screenshots land under `build/day/screenshots/<target>/`.

## The sample documents

`tools/sample-pdf.py` writes `resource/assets/sample.pdf` and `resource/assets/locked.pdf`. It
uses Python's standard library only. Run it again after changing the guide's text:

```sh
python3 demo/tools/sample-pdf.py
```

The walkthrough and the piece's tests count the guide's pages, characters, matches, and
annotations, so update them with it.

## Debug builds

The viewer draws every pixel of a page in Rust, and an unoptimized build takes about fifty
times as long over a page as an optimized one. `Cargo.toml` optimizes the app's dependencies in
debug builds (`[profile.dev.package."*"] opt-level = 2`), so a page arrives in a debug build
about as soon as it does in a release build.

## Build against a local day

The demo commits no `Cargo.lock`: the first build resolves the newest Day release. To build
against a checkout of day instead:

```sh
day patch --local ../../day             # writes .cargo/config.toml, gitignored
day patch --check                       # every day crate now resolves from the checkout
```

Delete `.cargo/config.toml` to go back to the published crates.

## Generated native projects

Use a Day CLI with automatic native project generation; Apple builds require **Xcode 27
or newer**. Xcode project documents and Android Gradle files are created under `build/` by
`day prepare`, `day build`, and `day launch`. Open the selected project with
`day open -t <target>`; edits to generated files are disposable. Apple Swift sources, plists
and `.xcconfig` files, and any Android resource overlays, remain app-owned under `platform/`.
For additional native configuration, use
`day project add-target <target> --persist-native-project` to create a persistent override.
