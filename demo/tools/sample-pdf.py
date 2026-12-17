#!/usr/bin/env python3
# Copyright © The Daybrite Project
# SPDX-License-Identifier: MPL-2.0
"""Write the documents the demo app and the tests open.

    python3 demo/tools/sample-pdf.py

writes, from the repository root:

    demo/resource/assets/sample.pdf   six pages with an outline, links, a highlight and a note
    demo/resource/assets/locked.pdf   the same pages, encrypted; the password is "day"

Both are built from the text in this file with the Python standard library, so the output is the
same on every machine and carries no third-party content. The fonts are three of the standard
fourteen, which every PDF renderer supplies itself.
"""

import hashlib
import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parents[2]

# Helvetica's advance widths for the printable ASCII range, in thousandths of the font size.
HELVETICA = [
    278, 278, 355, 556, 556, 889, 667, 191, 333, 333, 389, 584, 278, 333, 278, 278,  # space to /
    556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 278, 278, 584, 584, 584, 556,  # 0 to ?
    1015, 667, 667, 722, 722, 667, 611, 778, 722, 278, 500, 667, 556, 833, 722, 778,  # @ to O
    667, 778, 722, 667, 611, 722, 667, 944, 667, 667, 611, 278, 278, 278, 469, 556,  # P to _
    333, 556, 556, 500, 556, 556, 278, 556, 556, 222, 222, 500, 222, 833, 556, 556,  # ` to o
    556, 556, 333, 500, 278, 556, 500, 722, 500, 500, 500, 334, 260, 334, 584,  # p to ~
]


def width(text, size):
    """The width of `text` set in Helvetica at `size` points."""
    return sum(HELVETICA[ord(c) - 32] for c in text) * size / 1000.0


class Name(str):
    """A PDF name object."""


class Ref(int):
    """A reference to the object with this number."""


class Stream:
    def __init__(self, data, extra=None):
        self.data = data
        self.extra = extra or {}


def rc4(key, data):
    s = list(range(256))
    j = 0
    for i in range(256):
        j = (j + s[i] + key[i % len(key)]) & 255
        s[i], s[j] = s[j], s[i]
    out = bytearray()
    i = j = 0
    for byte in data:
        i = (i + 1) & 255
        j = (j + s[i]) & 255
        s[i], s[j] = s[j], s[i]
        out.append(byte ^ s[(s[i] + s[j]) & 255])
    return bytes(out)


def serialize(value, crypt):
    """One object's value as PDF syntax. `crypt` encrypts the strings, or is None."""
    if isinstance(value, Stream):
        data = crypt(value.data) if crypt else value.data
        head = dict(value.extra)
        head["Length"] = len(data)
        return serialize(head, crypt) + b"\nstream\n" + data + b"\nendstream"
    if isinstance(value, Name):
        return b"/" + value.encode("ascii")
    if isinstance(value, Ref):
        return b"%d 0 R" % int(value)
    if isinstance(value, bool):
        return b"true" if value else b"false"
    if isinstance(value, int):
        return b"%d" % value
    if isinstance(value, float):
        return ("%.2f" % value).rstrip("0").rstrip(".").encode("ascii")
    if isinstance(value, str):
        raw = value.encode("latin-1")
        if crypt:
            return b"<" + crypt(raw).hex().encode("ascii") + b">"
        raw = raw.replace(b"\\", b"\\\\").replace(b"(", b"\\(").replace(b")", b"\\)")
        return b"(" + raw + b")"
    if isinstance(value, bytes):
        return b"<" + value.hex().encode("ascii") + b">"
    if isinstance(value, (list, tuple)):
        return b"[" + b" ".join(serialize(v, crypt) for v in value) + b"]"
    if isinstance(value, dict):
        parts = [b"/" + k.encode("ascii") + b" " + serialize(v, crypt) for k, v in value.items()]
        return b"<< " + b" ".join(parts) + b" >>"
    raise TypeError(type(value))


class Document:
    def __init__(self):
        self.objects = [None]  # object 0 is the head of the free list

    def reserve(self):
        self.objects.append(None)
        return Ref(len(self.objects) - 1)

    def add(self, value):
        ref = self.reserve()
        self.objects[ref] = value
        return ref

    def write(self, root, info, password=None):
        # The file identifier is a digest of the content, so the bytes never vary between runs.
        plain = b"".join(serialize(o, None) for o in self.objects[1:])
        ident = hashlib.md5(plain).digest()
        trailer = {"Size": len(self.objects), "Root": root, "Info": info, "ID": [ident, ident]}
        key = None
        encrypt = None
        if password is not None:
            # The standard security handler, revision 2: RC4 with a 40-bit key (PDF 1.4, 3.5.2).
            pad = bytes.fromhex(
                "28bf4e5e4e758a4164004e56fffa01082e2e00b6d0683e802f0ca9fe6453697a"
            )
            user = (password.encode("latin-1") + pad)[:32]
            permissions = -4
            owner_entry = rc4(hashlib.md5(user).digest()[:5], user)
            key = hashlib.md5(
                user + owner_entry + (permissions & 0xFFFFFFFF).to_bytes(4, "little") + ident
            ).digest()[:5]
            encrypt = self.add(
                {
                    "Filter": Name("Standard"),
                    "V": 1,
                    "R": 2,
                    "O": owner_entry,
                    "U": rc4(key, pad),
                    "P": permissions,
                }
            )
            trailer["Size"] = len(self.objects)
            trailer["Encrypt"] = encrypt

        out = bytearray(b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n")
        offsets = [0]
        for number, value in enumerate(self.objects[1:], start=1):
            crypt = None
            if key is not None and Ref(number) != encrypt:
                object_key = hashlib.md5(
                    key + number.to_bytes(3, "little") + (0).to_bytes(2, "little")
                ).digest()[:10]
                crypt = lambda data, k=object_key: rc4(k, data)
            offsets.append(len(out))
            out += b"%d 0 obj\n" % number + serialize(value, crypt) + b"\nendobj\n"
        xref = len(out)
        out += b"xref\n0 %d\n" % len(self.objects)
        out += b"0000000000 65535 f \n"
        for offset in offsets[1:]:
            out += b"%010d 00000 n \n" % offset
        out += b"trailer\n" + serialize(trailer, None) + b"\nstartxref\n%d\n%%%%EOF\n" % xref
        return bytes(out)


MARGIN = 72.0
BODY = 12.0
LEADING = 17.0


class Page:
    """One page being laid out: a cursor that moves down as text is added."""

    def __init__(self, width_pt=612.0, height_pt=792.0):
        self.width = width_pt
        self.height = height_pt
        self.y = height_pt - MARGIN
        self.ops = []
        self.lines = []  # (x, baseline, text, size) of every body line, for placing annotations
        self.annotations = []

    def text(self, x, y, font, size, text):
        escaped = text.replace("\\", "\\\\").replace("(", "\\(").replace(")", "\\)")
        self.ops.append("BT /%s %s Tf %.2f %.2f Td (%s) Tj ET" % (font, size, x, y, escaped))

    def title(self, text):
        self.y -= 34
        self.text(MARGIN, self.y, "F2", 30, text)
        self.y -= 14

    def heading(self, text):
        self.y -= 26
        self.text(MARGIN, self.y, "F2", 18, text)
        self.y -= 8
        return self.y + 26

    def subheading(self, text):
        self.y -= 22
        self.text(MARGIN, self.y, "F2", 13, text)
        self.y -= 4
        return self.y + 22

    def paragraph(self, text, indent=0.0, font="F1"):
        limit = self.width - 2 * MARGIN - indent
        line = ""
        for word in text.split():
            candidate = word if not line else line + " " + word
            if width(candidate, BODY) > limit and line:
                self.line(line, indent, font)
                line = word
            else:
                line = candidate
        if line:
            self.line(line, indent, font)
        self.y -= 8

    def line(self, text, indent=0.0, font="F1"):
        self.y -= LEADING
        x = MARGIN + indent
        self.text(x, self.y, font, BODY, text)
        self.lines.append((x, self.y, text, BODY))

    def bullet(self, text):
        self.text(MARGIN + 6, self.y - LEADING, "F1", BODY, "-")
        self.paragraph(text, indent=20.0)
        self.y += 4

    def footer(self, number, count):
        text = "Page %d of %d" % (number, count)
        self.text((self.width - width(text, 9)) / 2, 40, "F1", 9, text)

    def rule(self):
        self.y -= 6
        self.ops.append(
            "0.75 G 0.5 w %.2f %.2f m %.2f %.2f l S" % (MARGIN, self.y, self.width - MARGIN, self.y)
        )
        self.y -= 4

    def find(self, phrase):
        """The box of `phrase` where it sits on one line: (left, bottom, right, top)."""
        for x, baseline, text, size in self.lines:
            at = text.find(phrase)
            if at >= 0:
                left = x + width(text[:at], size)
                return (left, baseline - 3.0, left + width(phrase, size), baseline + size - 2.0)
        raise ValueError("no line holds %r" % phrase)


def build(password=None):
    doc = Document()
    fonts = {
        "F1": doc.add(font("Helvetica")),
        "F2": doc.add(font("Helvetica-Bold")),
        "F3": doc.add(font("Helvetica-Oblique")),
    }
    # The highlight's appearance multiplies with the page, so the text under it stays readable.
    multiply = doc.add({"Type": Name("ExtGState"), "BM": Name("Multiply")})
    pages_ref = doc.reserve()
    pages = []
    outline = []  # (depth, title, page index, top)

    # --- Page 1 -------------------------------------------------------------------------------
    page = Page()
    pages.append(page)
    page.title("A Short Guide")
    page.line("to the viewer you are reading this in", font="F3")
    page.y -= 10
    page.rule()
    page.paragraph(
        "This document is the sample that the PDF Demo app opens when it starts. It is six "
        "pages long, and each page says something about the viewer and gives you something to "
        "try. Nothing in it comes from anywhere else: a script in the repository writes it."
    )
    page.paragraph(
        "The viewer is a Day piece. Its pages are drawn by Hayro, a PDF renderer written in "
        "Rust, so a document looks the same on every platform Day runs on, and scrolling, "
        "zooming, selecting and searching work the same way on each of them."
    )
    contents_top = page.subheading("In this guide")
    contents = [
        ("Reading", 1),
        ("Finding text", 2),
        ("Highlights", 3),
        ("Notes", 4),
        ("A wider page", 5),
    ]
    for title, target in contents:
        page.line("%s, page %d" % (title, target + 1), indent=12.0)
    page.y -= 8
    page.paragraph(
        "Each line in that list is a link. Follow one and the viewer moves to its page. The "
        "same chapters appear in the table of contents, which an app can show beside the pages."
    )
    page.paragraph("More about Day is at daybrite.dev, and that address is a link as well.")
    outline.append((0, "A Short Guide", 0, 792.0))
    outline.append((1, "In this guide", 0, contents_top))

    # --- Page 2 -------------------------------------------------------------------------------
    page = Page()
    pages.append(page)
    top = page.heading("Reading")
    outline.append((0, "Reading", 1, top))
    page.paragraph(
        "A document can be read two ways. In a scrolling layout the pages form one long "
        "column, and you move through them the way you move through a web page. In a paged "
        "layout the viewer shows one page at a time, and moving on replaces it with the next."
    )
    top = page.subheading("Scrolling")
    outline.append((1, "Scrolling", 1, top))
    page.paragraph(
        "Scrolling suits text you read from start to finish. The page number in the toolbar "
        "follows along, and it counts a page as soon as most of the window shows it."
    )
    top = page.subheading("One page at a time")
    outline.append((1, "One page at a time", 1, top))
    page.paragraph(
        "A paged layout suits slides, forms and anything designed as a sheet of paper. Use the "
        "arrows in the toolbar, or swipe on a touch screen, to turn the page. A two-page layout "
        "puts facing pages side by side, the way a printed book lies open."
    )
    top = page.subheading("Zoom")
    outline.append((1, "Zoom", 1, top))
    page.paragraph(
        "The viewer starts by fitting the width of the page to the window. Zoom in for small "
        "print and out for an overview, or pinch on a trackpad or a touch screen. The pages "
        "are redrawn at each size, so a magnified page stays sharp."
    )

    # --- Page 3 -------------------------------------------------------------------------------
    page = Page()
    pages.append(page)
    top = page.heading("Finding text")
    outline.append((0, "Finding text", 2, top))
    page.paragraph(
        "Type a word into the search field and the viewer marks every place it appears, then "
        "moves to the first one at or after the page you are on. The arrows beside the field "
        "step from each match to the next, and the count tells you how many there are."
    )
    page.paragraph(
        "Search ignores the difference between capital and small letters. A search for "
        "lantern finds Lantern at the start of a sentence as well as lantern in the middle of "
        "one, and it would find LANTERN on a sign."
    )
    page.paragraph(
        "A few words to look for: the word lantern is on this page five times and on no "
        "other. The word page is on every page. The word zeppelin is nowhere at all, apart "
        "from this sentence, which makes it a good test of a search with one result."
    )
    top = page.subheading("Selecting")
    outline.append((1, "Selecting", 2, top))
    page.paragraph(
        "Drag across a line to select it, or double-click a word. The selected text can be "
        "copied, and an app can read it to look a word up or to quote a passage."
    )

    # --- Page 4 -------------------------------------------------------------------------------
    page = Page()
    pages.append(page)
    top = page.heading("Highlights")
    outline.append((0, "Highlights", 3, top))
    page.paragraph(
        "A highlight is what a felt marker does to paper. A document can carry the marks its "
        "readers made in the app they reviewed it in, and the viewer draws each one where its "
        "author put it."
    )
    page.bullet("A highlight lays a band of color over the text.")
    page.bullet("An underline draws a line beneath it.")
    page.bullet("A strikethrough draws a line through it, for words that should go.")
    page.y -= 6
    page.paragraph(
        "The viewer shows these marks and lists them, each with its page and the words it "
        "covers. It reads documents and does not change them, so it adds no marks of its own."
    )
    page.paragraph(
        "This sentence was highlighted when the document was written, so the list of "
        "highlights and notes has an entry for it."
    )
    page.paragraph(
        "Each mark has its own color. Yellow is the usual choice for a highlight, and a "
        "second color is useful for a second kind of remark."
    )
    top = page.subheading("Practice")
    outline.append((1, "Practice", 3, top))
    page.paragraph(
        "The quick brown fox jumps over the lazy dog. Pack my box with five dozen liquor jugs. "
        "How vexingly quick daft zebras jump. Sphinx of black quartz, judge my vow."
    )

    # --- Page 5 -------------------------------------------------------------------------------
    page = Page()
    pages.append(page)
    top = page.heading("Notes")
    outline.append((0, "Notes", 4, top))
    page.paragraph(
        "A note is a remark pinned to a place on the page. It shows as a small icon, and the "
        "text of the note is kept in the document with it. There is one beside this paragraph."
    )
    page.paragraph(
        "Notes and highlights are annotations: they sit on top of the page without changing "
        "it. An app can list them and move to any one of them, and the page underneath is "
        "the same as it was."
    )
    top = page.subheading("In the file")
    outline.append((1, "In the file", 4, top))
    page.paragraph(
        "Annotations are part of the PDF file format. The app that makes one writes it into "
        "the file, and any PDF reader shows it. That is how the highlight and the note in "
        "this guide reached the viewer."
    )
    page.paragraph(
        "A list of annotations is a quick way around a long document: a reviewer's remarks, "
        "one after another, each a tap away from the place it is about."
    )

    # --- Page 6: landscape, half the size ------------------------------------------------------
    page = Page(width_pt=792.0, height_pt=432.0)
    pages.append(page)
    top = page.heading("A wider page")
    outline.append((0, "A wider page", 5, top))
    page.paragraph(
        "Pages in one document need not be the same size. This one is wider than it is tall, "
        "the shape of a slide or a wide table. In a scrolling layout it sits in the column "
        "with the others, and in a paged layout it is fitted to the window like any other page."
    )
    page.paragraph(
        "That is the end of the guide. Open a document of your own with the Open button in "
        "the toolbar and read it the same way."
    )

    count = len(pages)
    page_refs = [doc.reserve() for _ in pages]

    def destination(index, top):
        return [page_refs[index], Name("XYZ"), 0, top, 0]

    # Links on the first page: its contents list, and the web address.
    first = pages[0]
    for title, target in contents:
        box = first.find("%s, page %d" % (title, target + 1))
        first.annotations.append(
            {
                "Type": Name("Annot"),
                "Subtype": Name("Link"),
                "Rect": list(box),
                "Border": [0, 0, 0],
                "Dest": destination(target, 792.0),
            }
        )
    first.annotations.append(
        {
            "Type": Name("Annot"),
            "Subtype": Name("Link"),
            "Rect": list(first.find("daybrite.dev")),
            "Border": [0, 0, 0],
            "A": {"Type": Name("Action"), "S": Name("URI"), "URI": "https://daybrite.dev"},
        }
    )

    # A highlight on the fourth page, with an appearance for renderers that draw none themselves.
    marked = pages[3]
    left, bottom, right, top = marked.find("This sentence was highlighted")
    appearance = doc.add(
        Stream(
            b"/Multiply gs 1 0.84 0 rg 0 0 %.2f %.2f re f" % (right - left, top - bottom),
            {
                "Type": Name("XObject"),
                "Subtype": Name("Form"),
                "BBox": [0, 0, right - left, top - bottom],
                "Resources": {"ExtGState": {"Multiply": multiply}},
            },
        )
    )
    marked.annotations.append(
        {
            "Type": Name("Annot"),
            "Subtype": Name("Highlight"),
            "Rect": [left, bottom, right, top],
            "QuadPoints": [left, top, right, top, left, bottom, right, bottom],
            "C": [1, 0.84, 0],
            "F": 4,
            "AP": {"N": appearance},
        }
    )

    # A note on the fifth page, in the left margin beside the first paragraph. Its icon is an
    # appearance of its own too: a sheet of yellow paper with three lines of writing.
    noted = pages[4]
    _, _, _, top = noted.find("A note is a remark")
    sheet = doc.add(
        Stream(
            b"1 0.84 0 rg 0.55 0.42 0 RG 1 w 0.5 0.5 19 19 re B "
            b"4 14.5 m 16 14.5 l 4 10 m 16 10 l 4 5.5 m 12 5.5 l S",
            {
                "Type": Name("XObject"),
                "Subtype": Name("Form"),
                "BBox": [0, 0, 20, 20],
                "Resources": {},
            },
        )
    )
    noted.annotations.append(
        {
            "Type": Name("Annot"),
            "Subtype": Name("Text"),
            "Rect": [44, top - 18, 64, top + 2],
            "C": [1, 0.84, 0],
            "F": 4,
            "Name": Name("Comment"),
            "T": "The Daybrite Project",
            "Contents": "A note looks like this. Its text is kept in the document.",
            "AP": {"N": sheet},
        }
    )

    for index, page in enumerate(pages):
        page.footer(index + 1, count)
        content = doc.add(Stream("\n".join(page.ops).encode("latin-1")))
        value = {
            "Type": Name("Page"),
            "Parent": pages_ref,
            "MediaBox": [0, 0, page.width, page.height],
            "Resources": {"Font": fonts},
            "Contents": content,
        }
        if page.annotations:
            value["Annots"] = [doc.add(a) for a in page.annotations]
        doc.objects[page_refs[index]] = value
    doc.objects[pages_ref] = {"Type": Name("Pages"), "Kids": page_refs, "Count": count}

    # The outline: chapters at the top level, their sections beneath them.
    root = doc.reserve()
    refs = [doc.reserve() for _ in outline]
    tops = [i for i, entry in enumerate(outline) if entry[0] == 0]
    for i, (depth, title, index, top) in enumerate(outline):
        value = {"Title": title, "Dest": destination(index, top)}
        if depth == 0:
            value["Parent"] = root
            at = tops.index(i)
            if at > 0:
                value["Prev"] = refs[tops[at - 1]]
            if at + 1 < len(tops):
                value["Next"] = refs[tops[at + 1]]
            end = tops[at + 1] if at + 1 < len(tops) else len(outline)
            if end > i + 1:
                value["First"] = refs[i + 1]
                value["Last"] = refs[end - 1]
                value["Count"] = end - i - 1
        else:
            parent = max(t for t in tops if t < i)
            value["Parent"] = refs[parent]
            if i - 1 > parent:
                value["Prev"] = refs[i - 1]
            if i + 1 < len(outline) and outline[i + 1][0] == 1:
                value["Next"] = refs[i + 1]
        doc.objects[refs[i]] = value
    doc.objects[root] = {
        "Type": Name("Outlines"),
        "First": refs[tops[0]],
        "Last": refs[tops[-1]],
        "Count": len(outline),
    }

    catalog = doc.add(
        {
            "Type": Name("Catalog"),
            "Pages": pages_ref,
            "Outlines": root,
            "PageMode": Name("UseOutlines"),
        }
    )
    info = doc.add(
        {
            "Title": "A Short Guide",
            "Author": "The Daybrite Project",
            "Creator": "day-piece-pdf demo/tools/sample-pdf.py",
            "CreationDate": "D:20261216000000Z",
        }
    )
    return doc.write(catalog, info, password)


def font(base):
    return {
        "Type": Name("Font"),
        "Subtype": Name("Type1"),
        "BaseFont": Name(base),
        "Encoding": Name("WinAnsiEncoding"),
    }


def main():
    assets = ROOT / "demo" / "resource" / "assets"
    assets.mkdir(parents=True, exist_ok=True)
    for name, password in (("sample.pdf", None), ("locked.pdf", "day")):
        data = build(password)
        (assets / name).write_bytes(data)
        print("%s: %d bytes" % (name, len(data)))


if __name__ == "__main__":
    sys.exit(main())
