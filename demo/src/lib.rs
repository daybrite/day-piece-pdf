// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

//! PDF Demo, the demo and on-device test app for `day-piece-pdf`.
//!
//! A reader for any PDF document: open a file, scroll or page through it, zoom, search its
//! text, select and copy, and move around by its table of contents and by the highlights and
//! notes it carries. It opens on a bundled guide, so the walkthrough needs no file of its own.
//!
//! `PDF_DEMO_FILE` in the environment names a document to open in place of the guide.

use std::ops::RangeInclusive;

use day::prelude::*;
use day_piece_pdf::{
    PdfAnnotation, PdfAnnotationKind, PdfController, PdfFind, PdfLayout, PdfMatches,
    PdfOutlineItem, PdfSource, PdfState, PdfZoom, pdf,
};

// Typed constants for everything under resource/: https://daybrite.dev/docs/how-to/resources
day::resources!();
// The mobile and web entry point; desktop enters through src/main.rs.
day::day_start!(options: res::window_options(), root);

/// The layouts, in the order of the toolbar's segments.
const LAYOUTS: [PdfLayout; 3] = [
    PdfLayout::Continuous,
    PdfLayout::SinglePage,
    PdfLayout::TwoUp,
];

/// The two lists the side panel shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Contents,
    Notes,
}

/// Everything one window knows about the document it shows.
#[derive(Clone, Copy)]
struct Reader {
    source: Signal<PdfSource>,
    /// The document's name, for the status row.
    name: Signal<String>,
    password: Signal<String>,
    /// What the user has typed into the password field so far.
    typed_password: Signal<String>,
    state: Signal<PdfState>,
    page: Signal<usize>,
    pages: Signal<usize>,
    /// An index into [`LAYOUTS`].
    layout: Signal<usize>,
    zoom: Signal<PdfZoom>,
    selection: Signal<String>,
    finding: Signal<bool>,
    query: Signal<String>,
    matches: Signal<PdfMatches>,
    annotations: Signal<Vec<PdfAnnotation>>,
    outline: Signal<Vec<PdfOutlineItem>>,
    panel: Signal<bool>,
    tab: Signal<Tab>,
    /// The row of the table of contents the reader picked, kept while its page is shown.
    picked: Signal<Option<usize>>,
    /// A row of the table of contents to bring into view. The list takes it and clears it.
    reveal: Signal<Option<usize>>,
    /// The row of the notes list the reader picked last.
    noted: Signal<Option<usize>>,
    /// What the last command did, for the status row.
    status: Signal<String>,
    viewer: PdfController,
}

impl Reader {
    fn new() -> Self {
        Reader {
            source: Signal::new(PdfSource::None),
            name: Signal::new(String::new()),
            password: Signal::new(String::new()),
            typed_password: Signal::new(String::new()),
            state: Signal::new(PdfState::Empty),
            page: Signal::new(0),
            pages: Signal::new(0),
            layout: Signal::new(0),
            zoom: Signal::new(PdfZoom::FitWidth),
            selection: Signal::new(String::new()),
            finding: Signal::new(false),
            query: Signal::new(String::new()),
            matches: Signal::new(PdfMatches::default()),
            annotations: Signal::new(Vec::new()),
            outline: Signal::new(Vec::new()),
            panel: Signal::new(false),
            tab: Signal::new(Tab::Contents),
            picked: Signal::new(None),
            reveal: Signal::new(None),
            noted: Signal::new(None),
            status: Signal::new(String::new()),
            viewer: PdfController::new(),
        }
    }

    /// The document a launch opens: the file `PDF_DEMO_FILE` names, else the bundled guide.
    fn open_first(self) {
        match day::env("PDF_DEMO_FILE").filter(|path| !path.is_empty()) {
            Some(path) => {
                let name = std::path::Path::new(&path)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.show(PdfSource::path(path), name);
            }
            None => self.open_sample(),
        }
    }

    /// Show a document, forgetting what belonged to the one before it.
    fn show(self, source: PdfSource, name: String) {
        self.password.set(String::new());
        self.typed_password.set(String::new());
        self.query.set(String::new());
        self.status.set(String::new());
        self.picked.set(None);
        self.noted.set(None);
        self.name.set(name);
        self.source.set(source);
    }

    fn open_sample(self) {
        self.open_asset(res::assets::sample_pdf, res::str::sample_name().format());
    }

    fn open_locked_sample(self) {
        self.open_asset(res::assets::locked_pdf, res::str::locked_name().format());
    }

    fn open_asset(self, asset: AssetName, name: String) {
        match resource(asset) {
            Some(bytes) => self.show(PdfSource::bytes(bytes.to_vec()), name),
            None => self.status.set(res::str::state_failed().format()),
        }
    }

    /// File ▸ Open…: the platform's picker, limited to PDF documents.
    fn open_dialog(self) {
        day::task(async move {
            let Some(file) = open_file()
                .title(res::str::open())
                .filter(res::str::pdf_documents().format(), &["pdf"])
                .await
            else {
                return;
            };
            let name = file.file_name().unwrap_or_default();
            match file.local_path() {
                Some(path) => self.show(PdfSource::path(path), name),
                None => match file.read() {
                    Ok(bytes) => self.show(PdfSource::bytes(bytes), name),
                    Err(_) => self.status.set(res::str::state_failed().format()),
                },
            }
        });
    }

    /// The status row's Copy button: the viewer puts the selected text on the clipboard.
    fn copy(self) {
        if self.selected().is_some() {
            self.viewer.copy();
        }
    }

    /// The selected text, if there is any, with a line in the status row saying how much of
    /// it is being copied. Edit ▸ Copy takes its text from here, and Day puts it on the
    /// clipboard.
    fn selected(self) -> Option<String> {
        let text = self.selection.get_untracked();
        if text.is_empty() {
            return None;
        }
        let count = i64::try_from(text.chars().count()).unwrap_or(i64::MAX);
        self.status.set(res::str::copied(count).format());
        Some(text)
    }

    /// The layout the toolbar's control names.
    fn layout(self) -> PdfLayout {
        LAYOUTS[self.layout.get().min(LAYOUTS.len() - 1)]
    }

    /// The pages shown with the page in view: that page, and with facing pages the one beside
    /// it.
    fn shown(self) -> RangeInclusive<usize> {
        let (page, columns) = (self.page.get(), self.layout().columns());
        let first = page - page % columns;
        first..=first + columns - 1
    }

    /// A row of the table of contents was picked: go to its page. The row keeps the selection
    /// while that page is shown, whichever other entries start on it.
    fn pick(self, row: usize) {
        let page = self
            .outline
            .with_untracked(|outline| outline.get(row).map(|item| item.page));
        if let Some(page) = page {
            self.picked.set(Some(row));
            self.viewer.go_to(page);
        }
    }

    /// The row of the table of contents to select: the one the reader picked, and otherwise
    /// the entry the pages shown belong to.
    fn contents_row(self) -> Option<usize> {
        // All three are read before any of them decides, as in `page_label`.
        let (picked, shown) = (self.picked.get(), self.shown());
        self.outline.with(|outline| {
            picked
                .filter(|row| *row < outline.len())
                .or_else(|| entry_for(outline, shown))
        })
    }

    /// The pages shown changed, or the table of contents did, or the panel was shown. A pick
    /// that belonged to another page is let go, and the list brings the row for the pages
    /// shown into view.
    fn follow_page(self) {
        let shown = self.shown();
        self.panel.track();
        let kept = self.outline.with(|outline| {
            self.picked.get_untracked().filter(|row| {
                outline
                    .get(*row)
                    .is_some_and(|item| shown.contains(&item.page))
            })
        });
        self.picked.set_if_changed(kept);
        self.reveal_contents_row();
    }

    /// Ask the table of contents to bring its selected row into view.
    fn reveal_contents_row(self) {
        if let Some(row) = day::reactive::untrack(|| self.contents_row()) {
            self.reveal.set(Some(row));
        }
    }

    /// A row of the notes list was picked: bring its mark into view.
    fn pick_note(self, row: usize) {
        let mark = self
            .annotations
            .with_untracked(|marks| marks.get(row).map(|mark| mark.id));
        if let Some(mark) = mark {
            self.noted.set(Some(row));
            self.viewer.reveal(mark);
        }
    }

    fn unlock(self) {
        self.password.set(self.typed_password.get_untracked());
    }

    fn toggle_find(self) {
        self.finding.set(!self.finding.get_untracked());
    }
}

/// The page. Each piece has an id, so `dayscript/demo.yaml` can find it.
pub fn root() -> impl Piece {
    res::locales::install();
    let reader = Reader::new();
    reader.open_first();
    app_menu(move || menus(reader));
    // Edit ▸ Copy and Select All, with their usual keys, act on the document's text while no
    // text field has the focus. The viewer reads documents, so there is nothing to cut or
    // paste.
    day::install_edit_commands(
        move || !reader.selection.get().is_empty(),
        move || reader.selected(),
        || None,
        |_| {},
        move || reader.viewer.select_all(),
    );
    // The table of contents follows the page in view.
    Effect::new(move || reader.follow_page());
    // The reader is the one page of a navigation stack, which is what gives a phone its
    // navigation bar for the toolbar's items.
    let path = Signal::new(Vec::<String>::new());
    // The page is titled with the document's name, the way a window is titled with its file.
    let stack = nav_stack(path, page(reader)).title(move || reader.name.get());
    inspector(reader.panel, stack, move || panel(reader))
        .width(300.0)
        .sheet_done(res::str::done())
        // The panel's lists scroll their own rows.
        .not_scrollable()
}

/// The menu bar.
fn menus(r: Reader) -> Vec<MenuEntry> {
    vec![
        sub_menu(
            res::str::menu_file().format(),
            vec![
                menu_item(res::str::open())
                    .id(id!(menu_open))
                    .key("o")
                    .action(move || r.open_dialog()),
                menu_item(res::str::open_sample())
                    .id(id!(menu_open_sample))
                    .action(move || r.open_sample()),
                menu_item(res::str::open_locked())
                    .id(id!(menu_open_locked))
                    .action(move || r.open_locked_sample()),
            ],
        ),
        sub_menu(
            res::str::menu_edit().format(),
            vec![menu_role(MenuRole::Copy), menu_role(MenuRole::SelectAll)],
        ),
        sub_menu(
            res::str::menu_view().format(),
            vec![
                menu_item(res::str::panel())
                    .id(id!(menu_panel))
                    .checked(move || r.panel.get())
                    .action(move || r.panel.set(!r.panel.get_untracked())),
                menu_item(res::str::find())
                    .id(id!(menu_find))
                    .key("f")
                    .action(move || r.toggle_find()),
                menu_separator(),
                menu_item(res::str::zoom_in())
                    .id(id!(menu_zoom_in))
                    .key("+")
                    .action(move || r.viewer.zoom_in()),
                menu_item(res::str::zoom_out())
                    .id(id!(menu_zoom_out))
                    .key("-")
                    .action(move || r.viewer.zoom_out()),
                menu_item(res::str::zoom_fit())
                    .id(id!(menu_zoom_fit))
                    .key("0")
                    .action(move || r.zoom.set(PdfZoom::FitWidth)),
                menu_item(res::str::zoom_fit_page())
                    .id(id!(menu_zoom_fit_page))
                    .action(move || r.zoom.set(PdfZoom::FitPage)),
                menu_separator(),
                menu_item(res::str::next_page())
                    .id(id!(menu_next_page))
                    .action(move || r.viewer.next_page()),
                menu_item(res::str::previous_page())
                    .id(id!(menu_previous_page))
                    .action(move || r.viewer.previous_page()),
            ],
        ),
    ]
}

/// The toolbar's items. The list is fixed, and each item follows its own signals.
fn toolbar(r: Reader) -> Vec<ToolbarEntry> {
    vec![
        toolbar_button(id!(tb_open), res::str::open())
            .icon(crate::res::vectors::open__folder.symbol())
            .tooltip(res::str::open())
            .action(move || r.open_dialog()),
        toolbar_segmented(
            id!(tb_layout),
            vec![
                segment(res::str::layout_scroll()),
                segment(res::str::layout_page()),
                segment(res::str::layout_two()),
            ],
            r.layout,
        ),
        toolbar_separator(id!(tb_sep_pages)),
        toolbar_button(id!(tb_previous), res::str::previous_page())
            .icon(crate::res::vectors::chevron_up.symbol())
            .tooltip(res::str::previous_page())
            .enabled(move || r.page.get() > 0)
            .action(move || r.viewer.previous_page()),
        toolbar_label(id!(tb_page), move || page_label(r)),
        toolbar_button(id!(tb_next), res::str::next_page())
            .icon(crate::res::vectors::chevron_down.symbol())
            .tooltip(res::str::next_page())
            .enabled(move || r.page.get() + 1 < r.pages.get())
            .action(move || r.viewer.next_page()),
        toolbar_separator(id!(tb_sep_zoom)),
        toolbar_button(id!(tb_zoom_out), res::str::zoom_out())
            .icon(crate::res::vectors::minus_magnifyingglass.symbol())
            .tooltip(res::str::zoom_out())
            .action(move || r.viewer.zoom_out()),
        toolbar_button(id!(tb_zoom_fit), res::str::zoom_fit())
            .icon(crate::res::vectors::zoom__1_magnifyingglass.symbol())
            .tooltip(res::str::zoom_fit())
            .action(move || r.zoom.set(PdfZoom::FitWidth)),
        toolbar_button(id!(tb_zoom_in), res::str::zoom_in())
            .icon(crate::res::vectors::plus_magnifyingglass.symbol())
            .tooltip(res::str::zoom_in())
            .action(move || r.viewer.zoom_in()),
        toolbar_toggle(id!(tb_find), res::str::find(), r.finding)
            .icon(crate::res::vectors::magnifyingglass.symbol())
            .placement(ToolbarPlacement::Primary)
            .tooltip(res::str::find()),
        toolbar_toggle(id!(tb_panel), res::str::panel(), r.panel)
            .icon(crate::res::vectors::sidebar_leading.symbol())
            .placement(ToolbarPlacement::Primary)
            .tooltip(res::str::panel()),
    ]
}

fn page_label(r: Reader) -> String {
    // Both are read before the early return, so a label drawn while no document was open
    // still follows the page once one is.
    let (page, count) = (r.page.get(), r.pages.get());
    if count == 0 {
        return String::new();
    }
    res::str::page_of(res::str::PageOf {
        page: (page + 1).to_string(),
        count: count.to_string(),
    })
    .format()
}

/// The document. Everything the reader knows about it is bound to a signal.
fn viewer(r: Reader) -> impl Piece {
    pdf(r.source)
        .password(r.password)
        .page(r.page)
        .page_count(r.pages)
        .layout(move || r.layout())
        .zoom(r.zoom)
        .state(r.state)
        .selection(r.selection)
        .find(
            PdfFind::new(move || {
                if r.finding.get() {
                    r.query.get()
                } else {
                    String::new()
                }
            })
            .matches(r.matches),
        )
        .annotations(r.annotations)
        .outline(r.outline)
        .controller(r.viewer)
        .id(id!(viewer))
}

/// The window's content: the find bar while it is open, the document, and a status row.
fn page(r: Reader) -> impl Piece {
    column((
        when(move || r.finding.get(), move || find_bar(r)),
        when(
            move || matches!(r.state.get(), PdfState::Locked),
            move || unlock_bar(r),
        ),
        viewer(r),
        status_row(r),
    ))
    .spacing(0.0)
    // A fixed list: the items never change, and each follows its own signals.
    .toolbar(toolbar(r))
}

fn find_bar(r: Reader) -> impl Piece {
    row((
        search_field(r.query)
            .placeholder(res::str::find_prompt())
            .id(id!(find_field))
            .min_width(170.0)
            .grow(Dimension::Width),
        label(move || matches_label(r))
            .secondary()
            .id(id!(find_count)),
        button(res::str::find_previous())
            .icon(crate::res::vectors::chevron_backward.symbol())
            .icon_only()
            .enabled(move || r.matches.get().count > 0)
            .action(move || r.viewer.find_previous())
            .id(id!(find_previous)),
        button(res::str::find_next())
            .icon(crate::res::vectors::chevron_forward.symbol())
            .icon_only()
            .enabled(move || r.matches.get().count > 0)
            .action(move || r.viewer.find_next())
            .id(id!(find_next)),
        button(res::str::select_match())
            .enabled(move || r.matches.get().current.is_some())
            .action(move || r.viewer.select_match())
            .id(id!(find_select)),
        button(res::str::done())
            .action(move || r.finding.set(false))
            .id(id!(find_done)),
    ))
    .spacing(Space::S)
    // On a phone the buttons take a second line under the field.
    .fit(RowFit::Wrap { run_spacing: 8.0 })
    .padding(Space::S)
}

fn matches_label(r: Reader) -> String {
    let found = r.matches.get();
    if r.query.get().is_empty() {
        String::new()
    } else if found.count == 0 {
        res::str::matches_none().format()
    } else {
        res::str::matches_of(res::str::MatchesOf {
            current: found.current.map_or(0, |at| at + 1).to_string(),
            count: found.count.to_string(),
        })
        .format()
    }
}

/// Shown over a document that needs a password: the field, and the button that tries it.
fn unlock_bar(r: Reader) -> impl Piece {
    row((
        label(res::str::state_locked()).id(id!(locked_message)),
        secure_field(r.typed_password)
            .placeholder(res::str::password())
            .id(id!(password_field))
            .min_width(170.0)
            .grow(Dimension::Width),
        button(res::str::unlock())
            .prominent()
            .action(move || r.unlock())
            .id(id!(unlock)),
    ))
    .spacing(Space::S)
    // On a phone the field and its button take a second line under the message.
    .fit(RowFit::Wrap { run_spacing: 8.0 })
    .padding(Space::S)
}

/// How many annotations the document carries; nothing while no document is open.
fn marks_label(r: Reader) -> String {
    // Both are read before the early return, as in `page_label`.
    let (marks, pages) = (r.annotations.get().len(), r.pages.get());
    if pages == 0 {
        return String::new();
    }
    res::str::marks_count(i64::try_from(marks).unwrap_or(i64::MAX)).format()
}

/// One line under the document: what is open, what the viewer reports, and what the last
/// command did. The walkthrough reads the viewer's reports from here.
fn status_row(r: Reader) -> impl Piece {
    // The document's line and the selection's line share a row in a wide window, and take a
    // line each on a phone.
    adaptive((
        row((
            label(move || state_label(r)).id(id!(status_state)),
            label(move || page_label(r))
                .secondary()
                .id(id!(status_page)),
            label(move || marks_label(r))
                .secondary()
                .id(id!(status_marks)),
        ))
        .spacing(Space::M),
        row((
            // One line that takes the width the rest leaves, so a long selection is cut short
            // and the Copy button stays in the window.
            label(move || excerpt(&r.selection.get(), 60))
                .secondary()
                .max_lines(1)
                .align(TextAlign::Trailing)
                .id(id!(status_selection))
                .grow(Dimension::Width),
            when(
                move || !r.selection.get().is_empty(),
                move || {
                    button(res::str::copy())
                        .icon(crate::res::vectors::doc_on_doc.symbol())
                        .icon_only()
                        .plain()
                        .action(move || r.copy())
                        .id(id!(copy_selection))
                },
            ),
            label(move || r.status.get()).id(id!(status_message)),
        ))
        .spacing(Space::M)
        .grow(Dimension::Width),
    ))
    .spacing(Space::M)
    .padding(Insets::symmetric(12.0, 6.0))
}

fn state_label(r: Reader) -> String {
    match r.state.get() {
        PdfState::Empty => res::str::state_empty().format(),
        PdfState::Loading => res::str::state_loading().format(),
        PdfState::Ready => r.name.get(),
        PdfState::Locked => res::str::state_locked().format(),
        PdfState::Failed(_) => res::str::state_failed().format(),
    }
}

/// The entry of a table of contents the pages shown belong to: the first entry that starts on
/// one of them, or, when none does, the last entry that starts before them.
fn entry_for(outline: &[PdfOutlineItem], shown: RangeInclusive<usize>) -> Option<usize> {
    outline
        .iter()
        .position(|item| shown.contains(&item.page))
        .or_else(|| {
            outline
                .iter()
                .enumerate()
                .filter(|(_, item)| item.page < *shown.start())
                .max_by_key(|(row, item)| (item.page, *row))
                .map(|(row, _)| row)
        })
}

/// The first `limit` characters of `text` on one line, with an ellipsis when it was cut.
fn excerpt(text: &str, limit: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= limit {
        line
    } else {
        let cut: String = line.chars().take(limit).collect();
        format!("{}…", cut.trim_end())
    }
}

/// The side panel: the table of contents, or the highlights and notes the document carries.
/// Each is the platform's list.
fn panel(r: Reader) -> impl Piece {
    column((
        picker(
            r.tab,
            [
                (Tab::Contents, res::str::tab_contents()),
                (Tab::Notes, res::str::tab_notes()),
            ],
        )
        .segmented()
        .id(id!(panel_tabs))
        .padding(Space::M),
        when(move || r.tab.get() == Tab::Contents, move || contents(r)).otherwise(move || notes(r)),
    ))
    .spacing(0.0)
    .grow(Dimension::Both)
}

/// The table of contents, with the entry for the page in view selected. Picking a row goes to
/// its page, and turning the page moves the selection.
fn contents(r: Reader) -> impl Piece {
    let rows = list(
        // A row's key is its place in the table of contents.
        items(
            move || r.outline.get().into_iter().enumerate().collect::<Vec<_>>(),
            |(row, _)| *row,
        ),
        move |entry: ItemSlot<(usize, PdfOutlineItem), usize>| {
            row((
                label(move || entry.field(|(_, item)| item.title.clone()))
                    .padding(move || {
                        Insets::leading(entry.field(|(_, item)| item.depth as f64 * 14.0))
                    })
                    .grow(Dimension::Width),
                label(move || entry.field(|(_, item)| (item.page + 1).to_string())).secondary(),
            ))
            .id_of(move || id!(outline_row, entry.key()))
        },
    )
    .on_select(move |row| r.pick(row))
    .selected_rows(move || r.contents_row().into_iter().collect())
    .scroll_to_row(r.reveal)
    .empty(|| {
        label(res::str::no_contents())
            .secondary()
            .id(id!(no_contents))
    })
    .id(id!(contents))
    .grow(Dimension::Both);
    // A list opens on the entry for the page in view. It takes a row to show once it is built,
    // so the request follows the build, and a row asked for while no list was there to take it
    // is dropped first.
    piece_fn(move |cx| {
        r.reveal.set(None);
        let node = rows.build(cx);
        r.reveal_contents_row();
        node
    })
}

/// The highlights and notes. Picking a row brings its mark into view.
fn notes(r: Reader) -> impl Piece {
    list(
        // A row's key is its place in the list.
        items(
            move || {
                r.annotations
                    .get()
                    .into_iter()
                    .enumerate()
                    .collect::<Vec<_>>()
            },
            |(row, _)| *row,
        ),
        note_row,
    )
    .on_select(move |row| r.pick_note(row))
    .selected_rows(move || r.noted.get().into_iter().collect())
    .empty(|| label(res::str::no_notes()).secondary().id(id!(no_notes)))
    .id(id!(notes))
    .grow(Dimension::Both)
}

/// One annotation: its color, its kind and page, and its words.
fn note_row(entry: ItemSlot<(usize, PdfAnnotation), usize>) -> impl Piece {
    row((
        rounded_rectangle(3.0)
            .fill(move || Paint::from(entry.field(|(_, mark)| mark.color)))
            .frame(6.0, 34.0),
        column((
            label(move || entry.field(|(_, mark)| mark_heading(mark)))
                .secondary()
                .font(Font::Caption),
            label(move || entry.field(|(_, mark)| excerpt(&mark.text, 140))),
        ))
        .align(HAlign::Leading)
        .spacing(2.0)
        .grow(Dimension::Width),
    ))
    .spacing(Space::S)
    .id_of(move || id!(note_row, entry.key()))
}

fn mark_heading(mark: &PdfAnnotation) -> String {
    let kind = match mark.kind {
        PdfAnnotationKind::Highlight => res::str::kind_highlight().format(),
        PdfAnnotationKind::Underline => res::str::kind_underline().format(),
        PdfAnnotationKind::Strikethrough => res::str::kind_strikethrough().format(),
        PdfAnnotationKind::Note => res::str::kind_note().format(),
        PdfAnnotationKind::Ink => res::str::kind_ink().format(),
        PdfAnnotationKind::FreeText => res::str::kind_text().format(),
        PdfAnnotationKind::Other => res::str::kind_other().format(),
    };
    res::str::mark_on_page(res::str::MarkOnPage {
        kind,
        page: (mark.page + 1).to_string(),
    })
    .format()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(page: usize, depth: usize) -> PdfOutlineItem {
        PdfOutlineItem {
            title: String::new(),
            page,
            depth,
        }
    }

    #[test]
    fn a_page_belongs_to_the_first_entry_that_starts_on_it() {
        let outline = [
            entry(0, 0),
            entry(1, 0),
            entry(1, 1),
            entry(1, 1),
            entry(4, 0),
        ];
        assert_eq!(entry_for(&outline, 0..=0), Some(0));
        assert_eq!(entry_for(&outline, 1..=1), Some(1));
        assert_eq!(entry_for(&outline, 4..=4), Some(4));
    }

    #[test]
    fn a_page_no_entry_starts_on_belongs_to_the_last_entry_before_it() {
        let outline = [entry(1, 0), entry(1, 1), entry(1, 1), entry(4, 0)];
        assert_eq!(entry_for(&outline, 2..=2), Some(2));
        assert_eq!(entry_for(&outline, 3..=3), Some(2));
        assert_eq!(entry_for(&outline, 9..=9), Some(3));
        // Nothing starts on or before the first page.
        assert_eq!(entry_for(&outline, 0..=0), None);
        assert_eq!(entry_for(&[], 0..=0), None);
    }

    #[test]
    fn facing_pages_belong_to_the_first_entry_that_starts_on_either() {
        let outline = [entry(0, 0), entry(3, 0), entry(3, 1), entry(5, 0)];
        // Nothing starts on the left page: the entry on the right one is in view.
        assert_eq!(entry_for(&outline, 2..=3), Some(1));
        assert_eq!(entry_for(&outline, 4..=5), Some(3));
        // Nothing starts on either: the last entry before them.
        assert_eq!(entry_for(&outline, 6..=7), Some(3));
        assert_eq!(entry_for(&outline, 0..=1), Some(0));
    }

    #[test]
    fn excerpt_keeps_short_text_and_cuts_long_text_on_one_line() {
        assert_eq!(excerpt("two\nlines  here", 40), "two lines here");
        assert_eq!(excerpt("abcdefghij", 4), "abcd…");
    }
}
