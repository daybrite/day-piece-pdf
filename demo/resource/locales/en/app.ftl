# PDF Demo UI strings (https://daybrite.dev/docs/how-to/localization).

app_title = PDF Demo

## Documents
open = Open…
open_sample = Open the Guide
open_locked = Open the Locked Guide
pdf_documents = PDF documents
sample_name = A Short Guide.pdf
locked_name = A Short Guide (locked).pdf

## Menus
menu_file = File
menu_edit = Edit
menu_view = View

## Pages and zoom
layout_scroll = Scroll
layout_page = Page
layout_two = Two Pages
previous_page = Previous Page
next_page = Next Page
page_of = { $page } of { $count }
zoom_in = Zoom In
zoom_out = Zoom Out
zoom_fit = Fit Width
zoom_fit_page = Fit Page

## The selection
copy = Copy
copied = { $count ->
    [one] Copied { $count } character
   *[other] Copied { $count } characters
}

## Find
find = Find
find_prompt = Find in the document
find_previous = Previous Match
find_next = Next Match
matches_of = { $current } of { $count }
matches_none = Not found
select_match = Select
done = Done

## The side panel
panel = Contents and Notes
tab_contents = Contents
tab_notes = Notes
no_contents = This document has no table of contents.
no_notes = This document has no highlights or notes.
kind_highlight = Highlight
kind_underline = Underline
kind_strikethrough = Strikethrough
kind_note = Note
kind_ink = Drawing
kind_text = Text
kind_other = Annotation
mark_on_page = { $kind }, page { $page }
marks_count = { $count ->
    [one] { $count } mark
   *[other] { $count } marks
}

## The viewer's states
state_empty = Open a PDF document to read it here.
state_loading = Opening…
state_locked = This document needs a password.
state_failed = This document could not be opened.
password = Password
unlock = Unlock
