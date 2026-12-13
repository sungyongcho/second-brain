"""Checks of scripts/normalize_sources.py against documents built here, in memory.

Every input is synthetic and small: the Office files are zip archives written by this module, the
mail is a literal, and PDF goes through a stand-in `pdftotext` script, so no document, network or
installed tool is needed. A limit is checked by lowering it for the test, never by a large input.
One extra check runs the real pdftotext when it is installed.
Run from the repository root:

    python3 -B -m unittest discover -s tests/answers -p test_normalize_sources.py

The temporary directory must lie outside every Vault and Git worktree, as any output must: set
TMPDIR when the default one does not.
"""

import contextlib
import datetime
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
import types
import unittest
from unittest import mock
import zipfile

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))

import normalize_sources as ns  # noqa: E402

REAL_PDFTOTEXT = shutil.which("pdftotext")
PACKAGE = "http://schemas.openxmlformats.org/package/2006/relationships"
DOCUMENT = "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
WORD = "http://schemas.openxmlformats.org/wordprocessingml/2006/main"
SHEET = "http://schemas.openxmlformats.org/spreadsheetml/2006/main"
SLIDE = "http://schemas.openxmlformats.org/presentationml/2006/main"
DRAWING = "http://schemas.openxmlformats.org/drawingml/2006/main"
COMPAT = "http://schemas.openxmlformats.org/markup-compatibility/2006"
SERIAL = (datetime.date(2026, 1, 5) - datetime.date(1899, 12, 30)).days

FAKE_PDFTOTEXT = '''#!{python}
import sys, time
if sys.argv[1:] == ["-v"]:
    sys.stderr.write("pdftotext version 0.0-test\\n")
    sys.exit(0)
if sys.argv[-2:] != ["-", "-"]:
    sys.exit(9)  # the tool must be given the document on stdin, never a path
data = sys.stdin.buffer.read()
if b"HANG" in data:
    time.sleep(60)
if b"FAIL" in data:
    sys.exit(1)
if b"LOUD" in data:
    sys.stdout.buffer.write(b"x\\n" * 4000000)
elif b"SCAN" in data:
    sys.stdout.buffer.write(b"\\f\\f")
else:
    sys.stdout.buffer.write(b"2026-01-05 rent = 900\\n2026-02-01 rent = 950\\n\\n\\fsecond\\x07page\\n\\f")
'''
LIMITS = "import resource as r; print(*(n for name in ('AS', 'CPU', 'CORE') for n in r.getrlimit(getattr(r, 'RLIMIT_' + name))))"
CALLER = '''
import resource, sys
sys.path.insert(0, sys.argv[1])
import normalize_sources as ns
for name, low in (("RLIMIT_AS", int(sys.argv[2])), ("RLIMIT_CPU", int(sys.argv[3]))):
    soft, hard = resource.getrlimit(getattr(resource, name))
    resource.setrlimit(getattr(resource, name), (low if soft == resource.RLIM_INFINITY or soft > low else soft, hard))
    print(*resource.getrlimit(getattr(resource, name)))
raw, code = ns.contained([sys.executable, "-I", "-S", "-c", sys.argv[4]], b"", ns.PARSER_MEMORY, 1000)
sys.stdout.write(raw.decode())
sys.exit(code)
'''


def archive(parts, method=zipfile.ZIP_DEFLATED):
    data = io.BytesIO()
    with zipfile.ZipFile(data, "w", method) as file:
        for name, content in parts.items():
            file.writestr(zipfile.ZipInfo(name), content, method)
    return data.getvalue()


def rels(*links):
    rows = "".join(
        f'<Relationship Id="{key}" Type="{DOCUMENT}/{kind}" Target="{target}"{" TargetMode=" + chr(34) + mode[0] + chr(34) if mode else ""}/>'
        for key, kind, target, *mode in links
    )
    return f'<?xml version="1.0"?><Relationships xmlns="{PACKAGE}">{rows}</Relationships>'


def para(*runs):
    return "<w:p>" + "".join(f'<w:r><w:t xml:space="preserve">{run}</w:t></w:r>' for run in runs) + "</w:p>"


def docx(body, extra=None, head=""):
    document = f'<?xml version="1.0"?>{head}<w:document xmlns:w="{WORD}" xmlns:mc="{COMPAT}"><w:body>{body}</w:body></w:document>'
    return archive({"_rels/.rels": rels(("rId1", "officeDocument", "word/document.xml")), "word/document.xml": document,
                    **(extra or {})})


def xlsx(sheets, strings=(), names=None):
    """A workbook of sheets given as the XML of their rows; the second sheet is hidden."""
    names = names or [f"Sheet {n}" for n in range(1, len(sheets) + 1)]
    listed = "".join(
        f'<sheet name="{name}" sheetId="{n}" r:id="rId{n}"{" state=" + chr(34) + "hidden" + chr(34) if n == 2 else ""}/>'
        for n, name in enumerate(names, 1)
    )
    parts = {
        "_rels/.rels": rels(("rId1", "officeDocument", "/xl/workbook.xml")),
        "xl/workbook.xml": f'<workbook xmlns="{SHEET}" xmlns:r="{DOCUMENT}"><sheets>{listed}</sheets></workbook>',
        "xl/_rels/workbook.xml.rels": rels(
            *((f"rId{n}", "worksheet", f"worksheets/sheet{n}.xml") for n in range(1, len(sheets) + 1)),
            ("rId8", "sharedStrings", "sharedStrings.xml"), ("rId9", "styles", "styles.xml"),
            ("rId10", "externalLink", "https://example.invalid/book.xlsx", "External")),
        "xl/sharedStrings.xml": f'<sst xmlns="{SHEET}">' + "".join(f"<si><t>{s}</t></si>" for s in strings) + "</sst>",
        "xl/styles.xml": f'<styleSheet xmlns="{SHEET}"><numFmts><numFmt numFmtId="164" formatCode="yyyy\\-mm\\-dd\\ hh:mm"/>'
                         '<numFmt numFmtId="165" formatCode="0.00&quot; days&quot;"/></numFmts><cellXfs><xf numFmtId="0"/>'
                         '<xf numFmtId="14"/><xf numFmtId="164"/><xf numFmtId="165"/></cellXfs></styleSheet>',
    }
    for n, rows in enumerate(sheets, 1):
        parts[f"xl/worksheets/sheet{n}.xml"] = f'<worksheet xmlns="{SHEET}"><sheetData>{rows}</sheetData></worksheet>'
    return archive(parts)


def slide(body, attrs=""):
    return f'<p:sld xmlns:p="{SLIDE}" xmlns:a="{DRAWING}"{attrs}><p:cSld><p:spTree>{body}</p:spTree></p:cSld></p:sld>'


def shape(*paragraphs):
    return "<p:sp><p:txBody>" + "".join(f"<a:p>{p}</a:p>" for p in paragraphs) + "</p:txBody></p:sp>"


def pptx(first, second):
    """A deck that shows ppt/slides/slide2.xml first: the order of the presentation decides, not the file names."""
    return archive({
        "_rels/.rels": rels(("rId1", "officeDocument", "ppt/presentation.xml")),
        "ppt/presentation.xml": f'<p:presentation xmlns:p="{SLIDE}" xmlns:r="{DOCUMENT}"><p:sldIdLst>'
                                '<p:sldId id="256" r:id="rId2"/><p:sldId id="257" r:id="rId1"/></p:sldIdLst></p:presentation>',
        "ppt/_rels/presentation.xml.rels": rels(("rId1", "slide", "slides/slide1.xml"), ("rId2", "slide", "slides/slide2.xml")),
        "ppt/slides/slide1.xml": second, "ppt/slides/slide2.xml": first,
        "ppt/notesSlides/notesSlide1.xml": slide(shape("<a:r><a:t>unseen text</a:t></a:r>")),
    })


DOCX = docx(
    '<w:p><w:pPr><w:tabs><w:tab w:val="left"/></w:tabs></w:pPr><w:r><w:t>2026-01-05 rent</w:t></w:r>'
    '<w:r><w:t xml:space="preserve"> = 900</w:t></w:r></w:p>'
    "<w:p><w:r><w:t>2026-02-01 rent = 950</w:t><w:br/><w:t>2026-03-01 rent = 990</w:t></w:r></w:p>"
    "<w:p><w:del><w:r><w:delText>removed</w:delText></w:r></w:del><w:ins><w:r><w:t>kept</w:t></w:r></w:ins></w:p><w:p/>"
    f"<w:tbl><w:tr><w:tc>{para('Day')}</w:tc><w:tc>{para('Price')}</w:tc></w:tr>"
    f"<w:tr><w:tc>{para('2026-04-01 a')}{para('2026-04-02 b')}</w:tc><w:tc>{para('12')}</w:tc></w:tr></w:tbl>"
    "<w:p><w:r><mc:AlternateContent><mc:Choice><w:txbxContent>" + para("in a box") + "</w:txbxContent></mc:Choice>"
    "<mc:Fallback><w:txbxContent>" + para("in a box") + "</w:txbxContent></mc:Fallback></mc:AlternateContent></w:r></w:p>",
    {"word/footnotes.xml": f'<w:footnotes xmlns:w="{WORD}">{para("a footnote")}</w:footnotes>', "word/vbaProject.bin": b"\x00payload"},
)
DOCX_TEXT = ("[body]\n2026-01-05 rent = 900\n2026-02-01 rent = 950\n2026-03-01 rent = 990\nkept\nDay | Price\n"
             "2026-04-01 a\n2026-04-02 b\n12\nin a box\n")
XLSX = xlsx(
    ['<row r="1"><c r="A1" t="s"><v>0</v></c><c r="C1" t="inlineStr"><is><t>Price</t></is></c></row>'
     f'<row r="2"><c r="A2" s="1"><v>{SERIAL}</v></c><c r="B2"><f>SUM(40,2)</f><v>42</v></c><c r="C2" t="b"><v>1</v></c></row>'
     f'<row r="3"><c r="A3" s="2"><v>{SERIAL}.5</v></c><c r="B3" s="3"><v>3</v></c>'
     '<c r="C3" t="inlineStr"><is><r><t>2026-02-01 a&#10;</t></r><r><t>2026-02-02 b</t></r></is></c></row><row r="4"/>',
     '<row><c><v>1200</v></c><c t="s"><v>1</v></c></row>'],
    strings=("Day", "kept"), names=["Rent", "Old"],
)
XLSX_TEXT = ("[sheet 1: Rent]\nDay |  | Price\n2026-01-05 | 42 | TRUE\n2026-01-05T12:00:00\n3\n2026-02-01 a\n2026-02-02 b\n"
             "[sheet 2: Old (hidden)]\n1200 | kept\n")
PPTX = pptx(
    slide(shape("<a:r><a:t>2026-01-05 </a:t></a:r><a:r><a:t>launch</a:t></a:r>", "<a:r><a:t>one</a:t></a:r><a:br/><a:r><a:t>two</a:t></a:r>")
          + "<a:tbl><a:tr><a:tc><a:txBody><a:p><a:r><a:t>Day</a:t></a:r></a:p></a:txBody></a:tc>"
            "<a:tc><a:txBody><a:p><a:r><a:t>Price</a:t></a:r></a:p></a:txBody></a:tc></a:tr></a:tbl>"),
    slide(shape("<a:r><a:t>last</a:t></a:r>"), ' show="0"'),
)
PPTX_TEXT = "[slide 1]\n2026-01-05 launch\none\ntwo\nDay | Price\n[slide 2 (hidden)]\nlast\n"
EML = (
    b"Date: Mon, 05 Jan 2026 10:00:00 +0000\r\nFrom: Ada <ada@example.com>\r\nTo: bob@example.com\r\n"
    b"Subject: Rent\r\n review\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=outer\r\n\r\n"
    b"--outer\r\nContent-Type: multipart/alternative; boundary=inner\r\n\r\n"
    b"--inner\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n"
    b"MjAyNi0wMS0wNSByZW50ID0gOTAwCnNlY29uZCBsaW5lCg==\r\n"
    b"--inner\r\nContent-Type: text/html\r\n\r\n<p>unseen text</p>\r\n--inner--\r\n"
    b"--outer\r\nContent-Type: text/plain\r\nContent-Disposition: attachment; filename=secret.txt\r\n\r\n"
    b"attached, unseen text\r\n--outer--\r\n"
)
EML_TEXT = ("[headers]\nDate: Mon, 05 Jan 2026 10:00:00 +0000\nFrom: Ada <ada@example.com>\nTo: bob@example.com\n"
            "Subject: Rent review\n[part 1: text/plain]\n2026-01-05 rent = 900\nsecond line\n")
SOURCES = {
    "notes.md": "﻿# Notes\r\n\r\n2026-01-05 rent = 900\r\nlast".encode(),
    "sub/terms.docx": DOCX, "sub/book.xlsx": XLSX, "deck.PPTX": PPTX, "mail.eml": EML, "scan.pdf": b"%PDF-1.4 stand-in",
    "image.png": b"\x89PNG", ".hidden.md": b"2026-01-05 unseen = text\n",
}
TEXTS = {
    "notes.md.txt": "# Notes\n\n2026-01-05 rent = 900\nlast\n", "sub/terms.docx.txt": DOCX_TEXT, "sub/book.xlsx.txt": XLSX_TEXT,
    "deck.PPTX.txt": PPTX_TEXT, "mail.eml.txt": EML_TEXT,
    "scan.pdf.txt": "[page 1]\n2026-01-05 rent = 900\n2026-02-01 rent = 950\n[page 2]\nsecond page\n",
}


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def tree(root):
    """Everything below `root`: the kind, mode and content of each entry, to show that nothing changed."""
    found = {}
    for folder, dirs, files in os.walk(root):
        for name in dirs + files:
            path = Path(folder) / name
            mode = path.lstat().st_mode
            content = os.readlink(path) if stat.S_ISLNK(mode) else path.read_bytes() if stat.S_ISREG(mode) else None
            found[path.relative_to(root).as_posix()] = (mode, content)
    return found


class Case(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.tmp = Path(folder.name).resolve()
        self.corpus, self.out, tools = self.tmp / "corpus", self.tmp / "out", self.tmp / "tools"
        try:
            ns.check_output_path(self.tmp)
        except ns.Refused as err:
            self.fail(f"set TMPDIR to a directory outside every Vault and Git worktree: {err}")
        tools.mkdir()
        (tools / "pdftotext").write_text(FAKE_PDFTOTEXT.format(python=sys.executable))
        (tools / "pdftotext").chmod(0o700)
        self.patch(mock.patch.dict(os.environ, {"PATH": str(tools)}))

    def patch(self, patcher):
        patcher.start()
        self.addCleanup(patcher.stop)

    def limit(self, **limits):
        for name, value in limits.items():
            self.patch(mock.patch.object(ns, name, value))

    def write(self, sources, root=None):
        for rel, data in sources.items():
            path = (root or self.corpus) / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)

    def manifest(self, sources):
        """Normalizes `sources` and returns the manifest, after checking that the corpus was left alone."""
        self.write(sources)
        before = tree(self.corpus)
        manifest = ns.normalize(self.corpus, self.out)
        self.assertEqual(tree(self.corpus), before)
        self.assertEqual(json.loads((self.out / ns.MANIFEST).read_text()), manifest)
        return manifest

    def reasons(self, sources):
        return {row["source"]: row["reason"] for row in self.manifest(sources)["skipped"]}

    def refused(self, sources=None, corpus=None, out=None):
        self.write(sources or {})
        before = tree(self.tmp)
        with self.assertRaises(ns.Refused) as caught:
            ns.normalize(corpus or self.corpus, out or self.out)
        self.assertEqual(tree(self.tmp), before)
        return str(caught.exception)


class Convert(Case):
    def test_every_format_becomes_text_that_names_its_units(self):
        manifest = self.manifest(SOURCES)
        for rel, text in TEXTS.items():
            self.assertEqual((self.out / rel).read_text(), text, rel)
        self.assertEqual(sorted(tree(self.out)), sorted([*TEXTS, "sub", ns.MANIFEST]))
        self.assertEqual(manifest["version"], 1)
        self.assertEqual(manifest["pdftotext"], "0.0-test")
        self.assertEqual([row["path"] for row in manifest["outputs"]], sorted(TEXTS))
        for row in manifest["outputs"]:
            self.assertEqual(row["path"], row["source"] + ".txt")
            self.assertEqual(row["sha256"], sha256(TEXTS[row["path"]].encode()))
            self.assertEqual(row["source_sha256"], sha256(SOURCES[row["source"]]))
        self.assertEqual(manifest["skipped"], [
            {"source": ".hidden.md", "bytes": len(SOURCES[".hidden.md"]), "reason": "hidden name, not read"},
            {"source": "image.png", "bytes": len(SOURCES["image.png"]), "reason": "unsupported file type, not read"},
        ])
        notes = {row["source"]: row["notes"] for row in manifest["outputs"]}
        units = {row["source"]: row["units"] for row in manifest["outputs"]}
        self.assertEqual(units["scan.pdf"], [[1, "page 1"], [4, "page 2"]])
        self.assertEqual(units["mail.eml"], [[1, "headers"], [6, "part 1"]])
        self.assertEqual(units["deck.PPTX"], [[1, "slide 1"], [6, "slide 2"]])
        self.assertEqual(units["sub/book.xlsx"][0], [1, "sheet 1"])
        self.assertEqual(units["sub/terms.docx"], [[1, "body"]])
        self.assertEqual(units["notes.md"], [])
        self.assertEqual(notes["notes.md"], [])
        self.assertEqual(notes["sub/terms.docx"], ["macros present, never read or run", "comments, notes, headers and footers left out"])
        self.assertEqual(notes["sub/book.xlsx"], ["date and time cells written in ISO form",
                                                  "formulas never evaluated: the values stored with them are shown"])
        self.assertEqual(notes["deck.PPTX"], ["speaker notes left out"])
        self.assertEqual(notes["mail.eml"], ["2 attachments and parts that are not plain text left out"])
        everything = "".join(TEXTS.values()) + (self.out / ns.MANIFEST).read_text()
        for absent in ("unseen", "SUM", "removed", "footnote", "payload", str(self.tmp), "example.invalid"):
            self.assertNotIn(absent, everything)

    def test_the_output_is_private_and_two_runs_give_the_same_bytes(self):
        self.manifest(SOURCES)
        for rel, (mode, _) in tree(self.out).items():
            self.assertEqual(stat.S_IMODE(mode) & 0o077, 0, rel)
        self.assertEqual(stat.S_IMODE(self.out.stat().st_mode) & 0o077, 0)
        again = self.tmp / "again"
        ns.normalize(self.corpus, again)
        self.assertEqual(tree(again), tree(self.out))

    def test_a_place_that_is_not_new_and_apart_is_refused_before_anything_is_written(self):
        self.write({"a.md": b"a\n", "vault/PRINCIPAL.md": b"# Vault\n", "repo/.git/HEAD": b"ref: refs/heads/main\n",
                    "tree/.git": b"gitdir: ../repo/.git/worktrees/tree\n"}, self.tmp)
        (self.tmp / "taken").mkdir()
        os.symlink(self.tmp / "nowhere", self.tmp / "dangling")
        os.symlink(self.corpus, self.tmp / "linked")
        self.write({"a.md": b"a\n"})
        for out, corpus, said in (
            (self.tmp / "taken", None, "already exists"), (self.tmp / "a.md", None, "already exists"),
            (self.tmp / "dangling", None, "already exists"), (self.corpus / "out", None, "contain each other"),
            (self.tmp / "new", self.tmp, "contain each other"),
            (self.tmp / "vault" / "out", None, "inside a Vault"), (self.tmp / "missing" / "out", None, "not a directory"),
            (self.tmp / "repo" / "out", None, "inside a Git worktree"), (self.tmp / "tree" / "out", None, "inside a Git worktree"),
            (self.tmp / "vault" / "PRINCIPAL.md", None, "inside a Vault"), (self.tmp / "repo" / "missing" / "out", None, "inside a Git"),
            (None, self.tmp / "linked", "not a symlink"), (None, self.tmp / "a.md", "must be a directory"),
        ):
            with self.subTest(out=out, corpus=corpus):
                self.assertIn(said, self.refused(corpus=corpus, out=out))

    def test_a_symlink_or_an_unsafe_name_in_the_corpus_stops_the_run(self):
        self.write({"a.md": b"a\n", "folder/b.md": b"b\n"})
        for name, target in (("link.md", self.corpus / "a.md"), ("linked", self.corpus / "folder"), (".hidden", self.tmp)):
            with self.subTest(name=name):
                os.symlink(target, self.corpus / name)
                self.assertIn("a symlink", self.refused())
                (self.corpus / name).unlink()
        (self.corpus / "bad\x1b[2Jname.md").write_bytes(b"x\n")
        self.assertNotIn("\x1b", self.refused())

    def test_the_command_reports_what_it_left_out(self):
        self.write(SOURCES)
        said = io.StringIO()
        with contextlib.redirect_stdout(said):
            self.assertEqual(ns.main([str(self.corpus), "--out", str(self.out)]), 0)
        self.assertIn("6 files normalized", said.getvalue())
        self.assertIn("left out: image.png (unsupported file type, not read)", said.getvalue())
        self.assertIn("note: deck.PPTX: speaker notes left out", said.getvalue())
        error = io.StringIO()
        with contextlib.redirect_stderr(error):
            self.assertEqual(ns.main([str(self.corpus), "--out", str(self.out)]), 2)
        self.assertIn("already exists", error.getvalue())


class Untrusted(Case):
    def test_a_doctype_is_refused_and_no_entity_is_expanded_or_fetched(self):
        secret = self.tmp / "secret.txt"
        secret.write_text("outside the corpus")
        laughs = '<!DOCTYPE d [<!ENTITY a "ha">' + "".join(
            f'<!ENTITY {chr(98 + n)} "{("&" + chr(97 + n) + ";") * 10}">' for n in range(9)) + "]>"
        reasons = self.reasons({
            "laughs.docx": docx(para("&j;"), head=laughs),
            "fetch.docx": docx(para("&x;"), head=f'<!DOCTYPE d [<!ENTITY x SYSTEM "{secret.as_uri()}">]>'),
            "wide.docx": archive({"_rels/.rels": rels(("rId1", "officeDocument", "word/document.xml")), "word/document.xml": (
                '<?xml version="1.0" encoding="UTF-16"?><!DOCTYPE d [<!ENTITY x "y">]>'
                f'<w:document xmlns:w="{WORD}"><w:body>{para("&x;")}</w:body></w:document>').encode("utf-16")}),
            "plain.docx": docx(para("still read")),
        })
        self.assertEqual(reasons, dict.fromkeys(("fetch.docx", "laughs.docx", "wide.docx"), "unsafe XML: a DOCTYPE declaration"))
        self.assertEqual((self.out / "plain.docx.txt").read_text(), "[body]\nstill read\n")

    def test_an_archive_that_is_malformed_or_points_outside_itself_is_left_out(self):
        document = f'<w:document xmlns:w="{WORD}"><w:body>{para("x")}</w:body></w:document>'
        twice = io.BytesIO()
        with zipfile.ZipFile(twice, "w") as file, self.assertWarns(UserWarning):
            file.writestr("_rels/.rels", rels(("rId1", "officeDocument", "word/document.xml")))
            file.writestr("word/document.xml", document)
            file.writestr("word/document.xml", document.replace("x", "y"))
        sources = {
            "text.docx": b"not an archive", "cut.docx": DOCX[:len(DOCX) // 2], "twice.docx": twice.getvalue(),
            "outside.docx": archive({"_rels/.rels": rels(("rId1", "officeDocument", "../../../../etc/hostname"))}),
            "remote.docx": archive({"_rels/.rels": rels(("rId1", "officeDocument", "https://example.invalid/d.xml", "External"))}),
            "wrong.xlsx": DOCX, "norels.pptx": archive({"ppt/presentation.xml": "<presentation/>"}),
            "packed.docx": archive({"_rels/.rels": rels(("rId1", "officeDocument", "word/document.xml")),
                                    "word/document.xml": document}, zipfile.ZIP_BZIP2),
            "deep.docx": docx("<w:sdt>" * 120 + "</w:sdt>" * 120),
            "string.xlsx": xlsx(['<row><c t="s"><v>7</v></c></row>'], strings=("only",)),
            "order.xlsx": xlsx(['<row><c r="B1"><v>1</v></c><c r="A1"><v>2</v></c></row>']),
            "far.xlsx": xlsx(['<row><c r="XFE1"><v>1</v></c></row>']),
        }
        reasons = self.reasons(sources)
        self.assertEqual(sorted(reasons), sorted(sources))
        self.assertEqual(self.manifest_outputs(), [])
        for rel, said in (("text.docx", "could not be read as docx"), ("cut.docx", "could not be read as docx"),
                          ("twice.docx", "two entries of one name"), ("outside.docx", "a part of the document is missing"),
                          ("remote.docx", "not a docx document"), ("wrong.xlsx", "not a xlsx document"),
                          ("norels.pptx", "a part of the document is missing"), ("packed.docx", "unusual compression"),
                          ("deep.docx", "100 levels"), ("string.xlsx", "shared string that does not exist"),
                          ("order.xlsx", "out of order"), ("far.xlsx", "out of order")):
            self.assertIn(said, reasons[rel], rel)

    def manifest_outputs(self):
        return json.loads((self.out / ns.MANIFEST).read_text())["outputs"]

    def test_each_limit_leaves_one_file_out_or_stops_the_whole_run(self):
        big = docx(para("x" * 5000))
        for limits, sources, reason in (
            ({"MAX_PART_BYTES": 2000}, {"a.docx": big}, "archive member larger than 2000 bytes"),
            ({"MAX_ZIP_MEMBERS": 1}, {"a.docx": big}, "archive with more than 1 entries"),
            ({"MAX_XML_ELEMENTS": 4}, {"a.docx": big}, "XML with more than 4 elements"),
            ({"MAX_MAIL_PARTS": 3}, {"a.eml": EML}, "mail with more than 3 parts"),
            ({"MAX_MAIL_HEADER_BYTES": 100}, {"a.eml": EML}, "mail with more than 100 bytes of headers"),
            ({"MAX_OUTPUT_BYTES": 100}, {"a.docx": big}, "normalized text larger than 100 bytes"),
            ({"MAX_OUTPUT_BYTES": 100}, {"a.txt": b"x" * 101}, "normalized text larger than 100 bytes"),
            ({"MAX_OUTPUT_BYTES": 100}, {"a.pdf": b"LOUD"}, "normalized text larger than 100 bytes"),
            ({"MAX_FILE_BYTES": 10}, {"a.txt": b"x" * 11}, "larger than 10 bytes, not read"),
            ({"MAX_PATH": 5}, {"long.txt": b"x"}, "path with irregular spaces or longer than 5 characters"),
            ({}, {"two  spaces.txt": b"x"}, "path with irregular spaces or longer than 296 characters"),
            ({}, {"latin.txt": b"caf\xe9"}, "not UTF-8 text"),
        ):
            with self.subTest(reason=reason), mock.patch.multiple(ns, MANIFEST=ns.MANIFEST, **limits):
                (said,) = self.reasons(sources).values()
                self.assertIn(reason, said)
            shutil.rmtree(self.corpus)
            shutil.rmtree(self.out)
        for limits, sources, said in (
            ({"MAX_UNPACKED_BYTES": 6000}, {"a.docx": big, "b.docx": big}, "unpacks to more than 6000 bytes"),
            ({"MAX_INPUT_BYTES": 15}, {"a.txt": b"x" * 8, "b.md": b"x" * 8}, "holds more than 15 bytes"),
            ({"MAX_TOTAL_OUTPUT_BYTES": 15}, {"a.txt": b"x" * 8, "b.txt": b"x" * 8}, "exceeds 15 bytes"),
            ({"MAX_ENTRIES": 2}, {"a/b.txt": b"x", "c.txt": b"x"}, "more than 2 files and folders"),
        ):
            with self.subTest(said=said), mock.patch.multiple(ns, **limits):
                self.assertIn(said, self.refused(sources))
            shutil.rmtree(self.corpus)

    def test_a_large_file_is_recorded_by_its_size_and_never_read(self):
        self.limit(MAX_FILE_BYTES=10)
        manifest = self.manifest({"big.docx": b"x" * 11, "small.txt": b"ok\n"})
        self.assertEqual(manifest["skipped"], [{"source": "big.docx", "bytes": 11, "reason": "larger than 10 bytes, not read"}])
        self.assertEqual(ns.verify(self.corpus, self.out), {"small.txt.txt": sha256(b"ok\n")})

    def test_a_row_costs_what_it_holds_however_far_apart_its_cells_are(self):
        book = xlsx(['<row><c r="A1"><v>1</v></c><c r="D1"><v>4</v></c><c r="XFD1"/></row><row><c r="XFD2"/></row>'
                     '<row><c r="C3"><v>3</v></c></row>'])
        with mock.patch.object(ns.Text, "row", autospec=True, side_effect=ns.Text.row) as rows:
            text, _, _ = ns.extract("xlsx", book, ns.Run())
        self.assertEqual(text.decode(), "[sheet 1: Sheet 1]\n1 |  |  | 4\n|  | 3\n")
        self.assertEqual([len(call.args[1]) for call in rows.call_args_list], [3, 1, 1])  # no cell for an empty column
        self.limit(MAX_OUTPUT_BYTES=100)
        with self.assertRaisesRegex(ns.Skip, "normalized text larger than 100 bytes"):
            ns.extract("xlsx", xlsx(['<row><c r="XFD1"><v>1</v></c></row>']), ns.Run())

    def test_a_shared_string_is_cut_into_lines_once_however_often_cells_name_it(self):
        book = xlsx(['<row><c t="s"><v>0</v></c></row>' * 3 + '<row><c t="s"><v>1</v></c></row>'],
                    strings=("2026-01-05 a&#10;2026-01-06 b", " &#10; "))
        with mock.patch.object(ns, "split", side_effect=ns.split) as split:
            text, _, _ = ns.extract("xlsx", book, ns.Run())
        self.assertEqual(text.decode(), "[sheet 1: Sheet 1]\n" + "2026-01-05 a\n2026-01-06 b\n" * 3)
        self.assertEqual(split.call_count, 2)  # one for each shared string, none for the cells

    def test_an_archive_with_too_many_entries_is_left_out_before_it_is_opened(self):
        self.limit(MAX_ZIP_MEMBERS=1)
        with mock.patch.object(ns.zipfile, "ZipFile", side_effect=AssertionError), self.assertRaisesRegex(ns.Skip, "more than 1 entries"):
            ns.extract("docx", DOCX, ns.Run())

    def test_a_parser_that_runs_out_of_time_or_memory_leaves_only_that_file_out(self):
        limits = [{"CHILD_SECONDS": 0.001}] + ([{"PARSER_MEMORY": 1_000_000}] if sys.platform.startswith("linux") else [])
        for limit in limits:
            with self.subTest(**limit), mock.patch.multiple(ns, **limit):
                manifest = self.manifest({"a.docx": DOCX, "b.eml": EML, "c.txt": b"ok\n"})
                self.assertEqual([row["path"] for row in manifest["outputs"]], ["c.txt.txt"])
                self.assertEqual([row["source"] for row in manifest["skipped"]], ["a.docx", "b.eml"])
                for row in manifest["skipped"]:
                    self.assertIn("its parser did not finish within", row["reason"])
                self.assertEqual(ns.verify(self.corpus, self.out), {"c.txt.txt": sha256(b"ok\n")})
            shutil.rmtree(self.corpus)
            shutil.rmtree(self.out)
        with mock.patch.object(ns, "office", side_effect=MemoryError), self.assertRaises(MemoryError):
            ns.extract("docx", DOCX, ns.Run())  # this ends the child, and its parent reports the limit

    def test_a_text_part_in_an_unknown_character_set_is_left_out_with_a_note(self):
        mail = (b"Subject: x\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n"
                b"--b\r\nContent-Type: text/plain; charset=x-nothing\r\n\r\nunseen text\r\n"
                b"--b\r\nContent-Type: text/plain\r\n\r\n2026-01-05 rent = 900\r\n--b--\r\n")
        manifest = self.manifest({"odd.eml": mail})
        self.assertEqual((self.out / "odd.eml.txt").read_text(), "[headers]\nSubject: x\n[part 2: text/plain]\n2026-01-05 rent = 900\n")
        self.assertEqual(manifest["outputs"][0]["notes"], ["1 text parts in an unknown character set left out"])

    def test_mail_without_plain_text_gives_only_its_headers(self):
        mail = b"Subject: =?utf-8?b?UmVudA==?=\r\nContent-Type: text/html\r\n\r\n<p>2026-01-05 unseen text</p>\r\n"
        manifest = self.manifest({"page.eml": mail, "bare.eml": b"\r\n2026-01-05 rent = 900\r\n\x00odd\r\n"})
        self.assertEqual((self.out / "page.eml.txt").read_text(), "[headers]\nSubject: Rent\n")
        self.assertEqual((self.out / "bare.eml.txt").read_text(), "[headers]\n[part 1: text/plain]\n2026-01-05 rent = 900\nodd\n")
        self.assertEqual(manifest["outputs"][1]["notes"], ["1 attachments and parts that are not plain text left out"])

    def test_pdftotext_that_fails_hangs_or_is_absent_leaves_the_file_out(self):
        self.limit(CHILD_SECONDS=0.5)
        manifest = self.manifest({"bad.pdf": b"FAIL", "slow.pdf": b"HANG", "scan.pdf": b"SCAN", "ok.pdf": b"fine"})
        self.assertEqual({row["source"]: row["reason"] for row in manifest["skipped"]}, {
            "bad.pdf": "pdftotext could not read it", "slow.pdf": "pdftotext gave no result within 0.5 seconds"})
        self.assertEqual((self.out / "scan.pdf.txt").read_text(), "[page 1]\n[page 2]\n")
        self.assertEqual(manifest["outputs"][1]["notes"], ["no text found: scanned pages are not read"])
        self.assertEqual(ns.verify(self.corpus, self.out), {"ok.pdf.txt": sha256(b"fine"), "scan.pdf.txt": sha256(b"SCAN")})
        os.environ["PATH"] = str(self.corpus)  # no pdftotext there
        with self.assertRaises(ns.Mismatch):
            ns.verify(self.corpus, self.out)
        shutil.rmtree(self.out)
        manifest = ns.normalize(self.corpus, self.out)
        self.assertIsNone(manifest["pdftotext"])
        self.assertEqual({row["reason"] for row in manifest["skipped"]}, {"pdftotext is not installed"})
        shutil.rmtree(self.out)
        (self.corpus / "ok.pdf").rename(self.corpus / "ok.txt")
        for name in ("bad.pdf", "slow.pdf", "scan.pdf"):
            (self.corpus / name).unlink()
        self.assertNotIn("pdftotext", ns.normalize(self.corpus, self.out))

    @unittest.skipUnless(REAL_PDFTOTEXT, "pdftotext is not installed")
    def test_the_installed_pdftotext_reads_a_built_pdf_page_by_page(self):
        pages = [["2026-01-05 rent = 900", "2026-02-01 rent = 950"], ["second page"]]
        objects = [b"<< /Type /Catalog /Pages 2 0 R >>",
                   f"<< /Type /Pages /Kids [{' '.join(f'{3 + 2 * n} 0 R' for n in range(len(pages)))}] /Count {len(pages)} >>".encode()]
        for n, lines in enumerate(pages):
            stream = "BT /F1 12 Tf 72 720 Td 14 TL " + " ".join(f"({line}) Tj T*" for line in lines) + " ET"
            objects.append(f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents {4 + 2 * n} 0 R "
                           f"/Resources << /Font << /F1 {3 + 2 * len(pages)} 0 R >> >> >>".encode())
            objects.append(f"<< /Length {len(stream)} >>\nstream\n{stream}\nendstream".encode())
        objects.append(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>")
        data, offsets = b"%PDF-1.4\n", []
        for n, body in enumerate(objects, 1):
            offsets.append(len(data))
            data += b"%d 0 obj\n%s\nendobj\n" % (n, body)
        table = b"".join(b"%010d 00000 n \n" % offset for offset in offsets)
        data += b"xref\n0 %d\n0000000000 65535 f \n%strailer\n<< /Size %d /Root 1 0 R >>\nstartxref\n%d\n%%%%EOF\n" % (
            len(objects) + 1, table, len(objects) + 1, len(data))
        os.environ["PATH"] = str(Path(REAL_PDFTOTEXT).parent)
        manifest = self.manifest({"built.pdf": data, "broken.pdf": b"%PDF-1.4 nothing"})
        self.assertEqual((self.out / "built.pdf.txt").read_text(),
                         "[page 1]\n2026-01-05 rent = 900\n2026-02-01 rent = 950\n[page 2]\nsecond page\n")
        self.assertEqual(manifest["skipped"][0]["reason"], "pdftotext could not read it")
        self.assertEqual(ns.verify(self.corpus, self.out), {"built.pdf.txt": sha256(data)})


class Unread(Case):
    @contextlib.contextmanager
    def opened(self):
        """The files of the corpus that this process opens while the block runs, by any of its ways to open one."""
        seen, prefix = set(), str(self.corpus) + os.sep

        def spy(real):
            def call(path, *args, **kwargs):
                name = os.fsdecode(path) if isinstance(path, (str, bytes, os.PathLike)) else ""
                if name.startswith(prefix):
                    seen.add(name[len(prefix):])
                return real(path, *args, **kwargs)
            return call

        with mock.patch.object(os, "open", spy(os.open)), mock.patch.object(io, "open", spy(io.open)), \
                mock.patch("builtins.open", spy(open)):
            yield seen

    def test_a_hidden_unsupported_or_misnamed_source_is_recorded_by_size_and_never_opened(self):
        unread = {"image.png": b"\x89PNG", "legacy.doc": b"\xd0\xcf\x11\xe0 old", "noext": b"x" * 7, ".env": b"TOKEN=unseen\n",
                  "two  spaces.md": b"2026-01-05 a\n", "sub/.keep.docx": DOCX, ".cache/inner.md": b"2026-01-05 unseen\n"}
        read = {"notes.md": b"2026-01-05 rent = 900\n", "sub/terms.docx": DOCX, "broken.docx": b"not an archive"}
        self.write({**unread, **read})
        self.limit(MAX_INPUT_BYTES=sum(map(len, read.values())))  # what is not read counts nothing toward what was
        before = tree(self.corpus)
        with self.opened() as seen:
            manifest = ns.normalize(self.corpus, self.out)
        self.assertEqual(seen, set(read))
        self.assertEqual(tree(self.corpus), before)
        self.assertEqual([row["source"] for row in manifest["outputs"]], ["notes.md", "sub/terms.docx"])
        self.assertEqual(manifest["skipped"], [
            {"source": ".cache", "reason": "hidden name, not read"},  # a folder: no size, and nothing below it is listed
            {"source": ".env", "bytes": 13, "reason": "hidden name, not read"},
            {"source": "broken.docx", "sha256": sha256(read["broken.docx"]), "reason": "could not be read as docx"},
            {"source": "image.png", "bytes": 4, "reason": "unsupported file type, not read"},
            {"source": "legacy.doc", "bytes": 8, "reason": "unsupported file type, not read"},
            {"source": "noext", "bytes": 7, "reason": "unsupported file type, not read"},
            {"source": "sub/.keep.docx", "bytes": len(DOCX), "reason": "hidden name, not read"},
            {"source": "two  spaces.md", "bytes": 13,
             "reason": "path with irregular spaces or longer than 296 characters, not read"},
        ])
        with self.opened() as seen:
            self.assertEqual(sorted(ns.verify(self.corpus, self.out)), ["notes.md.txt", "sub/terms.docx.txt"])
        self.assertEqual(seen, set(read))

        # What verification cannot see: the bytes of an unread file of the same size, and anything below a hidden folder.
        self.write({"image.png": b"\x00GIF", ".env": b"TOKEN=other!\n", ".cache/inner.md": b"changed\n", ".cache/more.bin": b"new"})
        ns.verify(self.corpus, self.out)
        # What it can: another size of an unread file, and every byte of a file that was read, converted or not.
        for rel, data, said in (("image.png", b"\x89PNG\r\n", "'image.png': the source has changed size (it is left out unread"),
                                ("broken.docx", b"not an archivE", "'broken.docx': the source has changed")):
            with self.subTest(rel=rel):
                self.write({rel: data})
                with self.assertRaises(ns.Mismatch) as caught:
                    ns.verify(self.corpus, self.out)
                self.assertEqual(len(caught.exception.problems), 2, caught.exception.problems)  # the source and the manifest
                self.assertIn(said, caught.exception.problems[0])
                self.write({rel: {**unread, **read}[rel]})

    def test_a_hidden_entry_that_is_no_regular_file_is_listed_by_name_and_never_opened(self):
        self.write({"a.md": b"a\n"})
        os.mkfifo(self.corpus / ".pipe")  # opening it would block
        with self.opened() as seen:
            manifest = ns.normalize(self.corpus, self.out)
        self.assertEqual(seen, {"a.md"})
        self.assertEqual(manifest["skipped"], [{"source": ".pipe", "reason": "hidden name, not read"}])


class Places(Case):
    def test_an_output_path_in_a_vault_or_a_git_worktree_is_refused_and_any_other_is_let_through(self):
        self.write({"vault/PRINCIPAL.md": b"# Vault\n", "vault/Projects/a.md": b"a\n", "repo/.git/HEAD": b"ref: refs/heads/main\n",
                    "repo/src/a.py": b"", "linked/.git": b"gitdir: ../repo/.git/worktrees/linked\n", "linked/b.txt": b"",
                    "free/kept.txt": b"x\n", "free/gitfile": b"", "free/PRINCIPAL.txt": b""}, self.tmp)
        for name, target in (("door", "repo/src"), ("alias", "vault"), ("side", "free"), ("dangling", "free/absent"),
                             ("loop", "pool"), ("pool", "loop")):
            os.symlink(self.tmp / target, self.tmp / name)
        before = tree(self.tmp)
        for said, paths in (
            ("inside a Vault", ("vault", "vault/Projects", "vault/Projects/a.md", "vault/new/deeper/out", "alias", "alias/new",
                                "free/../vault/out")),
            ("inside a Git worktree", ("repo", "repo/src", "repo/src/a.py", "repo/new/deeper/out", "repo/.git/hooks/pre-push",
                                       "door", "door/out", "linked", "linked/b.txt", "linked/new/deeper/out")),
            ("cannot be", ("loop", "loop/out")),
        ):
            for rel in paths:
                with self.subTest(rel=rel):
                    with self.assertRaises(ns.Refused) as caught:
                        ns.check_output_path(self.tmp / rel)
                    self.assertIsInstance(caught.exception, ValueError)
                    self.assertIn(said, str(caught.exception))
        for rel in ("free", "free/kept.txt", "free/new/deeper/out", "side/out", "dangling", "repo/../free/out", "absent/out"):
            with self.subTest(rel=rel):
                self.assertIsNone(ns.check_output_path(self.tmp / rel))
        self.assertEqual(tree(self.tmp), before)

    def test_a_corpus_may_be_read_from_a_git_worktree_when_the_output_lies_outside_it(self):
        repo = self.tmp / "repo"
        self.write({".git/HEAD": b"ref: refs/heads/main\n", "tests/corpus/notes.md": b"2026-01-05 rent = 900\n"}, repo)
        manifest = ns.normalize(repo / "tests" / "corpus", self.out)
        self.assertEqual([row["path"] for row in manifest["outputs"]], ["notes.md.txt"])
        self.assertEqual(ns.verify(repo / "tests" / "corpus", self.out), {"notes.md.txt": sha256(b"2026-01-05 rent = 900\n")})
        self.assertIn("inside a Git worktree", self.refused(corpus=repo / "tests" / "corpus", out=repo / "out"))


class Limits(Case):
    def test_a_limit_of_the_child_is_lowered_and_never_raised(self):
        self.limit(CHILD_SECONDS=60)
        for unlimited in (-1, 2 ** 63 - 1):  # how one system or another writes "no limit"
            for name, was, now in (
                ("none", {"cpu": (unlimited, unlimited), "as": (unlimited, unlimited), "core": (unlimited, unlimited)},
                 {"cpu": (61, 61), "as": (9000, 9000), "core": (0, 0)}),
                ("higher", {"cpu": (600, unlimited), "as": (20_000, 30_000), "core": (5, 5)},
                 {"cpu": (61, 61), "as": (9000, 9000), "core": (0, 0)}),
                ("lower soft", {"cpu": (5, unlimited), "as": (1000, 20_000), "core": (0, unlimited)},
                 {"cpu": (5, 61), "as": (1000, 9000), "core": (0, 0)}),
                ("lower both", {"cpu": (5, 10), "as": (1000, 2000), "core": (0, 0)},
                 {"cpu": (5, 10), "as": (1000, 2000), "core": (0, 0)}),
            ):
                fake = types.SimpleNamespace(RLIM_INFINITY=unlimited, RLIMIT_CPU="cpu", RLIMIT_AS="as", RLIMIT_CORE="core",
                                             getrlimit=was.get, setrlimit=was.__setitem__)
                with self.subTest(name=name, unlimited=unlimited), mock.patch.object(ns, "resource", fake):
                    ns.restrict(9000)
                    self.assertEqual(was, now)

    @unittest.skipUnless(sys.platform.startswith("linux"), "needs the resource limits of Linux")
    def test_a_child_keeps_the_lower_limits_of_the_process_that_calls_this_script(self):
        import resource

        def capped(now, value):
            return value if now == resource.RLIM_INFINITY or now > value else now

        low_memory, low_seconds = 700_000_000, 20  # both below what the script would set by itself
        self.assertLess(low_memory, ns.PARSER_MEMORY)
        self.assertLess(low_seconds, ns.CHILD_SECONDS)
        said = subprocess.run([sys.executable, "-B", "-c", CALLER, str(ROOT / "scripts"), str(low_memory), str(low_seconds), LIMITS],
                              capture_output=True, text=True, timeout=60)
        self.assertEqual(said.returncode, 0, said.stderr)
        memory, seconds, child = ([int(n) for n in line.split()] for line in said.stdout.splitlines())
        self.assertLessEqual(memory[0], low_memory)
        self.assertLessEqual(seconds[0], low_seconds)
        self.assertEqual(child, [memory[0], capped(memory[1], ns.PARSER_MEMORY), seconds[0], capped(seconds[1], ns.CHILD_SECONDS + 1),
                                 0, 0])


class Verify(Case):
    def setUp(self):
        super().setUp()
        self.write(SOURCES)
        ns.normalize(self.corpus, self.out)

    def rejected(self, kind=ns.Mismatch, corpus=None, out=None):
        before = tree(self.tmp)
        with self.assertRaises(kind) as caught:
            ns.verify(corpus or self.corpus, out or self.out)
        self.assertIsInstance(caught.exception, ValueError)
        self.assertEqual(tree(self.tmp), before)
        return str(caught.exception)

    def test_it_returns_the_source_hash_of_each_normalized_file_and_writes_nothing(self):
        before = tree(self.tmp)
        pins = ns.verify(self.corpus, self.out)
        self.assertEqual(pins, {rel: sha256(SOURCES[rel[:-4]]) for rel in TEXTS})
        self.assertEqual(tree(self.tmp), before)
        said = io.StringIO()
        with contextlib.redirect_stdout(said):
            self.assertEqual(ns.main([str(self.corpus), "--out", str(self.out), "--verify"]), 0)
        self.assertEqual(said.getvalue(), "verified: 6 normalized files match their sources\n"
                         "not verified: the content of 2 sources left out unread; their names and sizes match\n")
        self.assertEqual(tree(self.tmp), before)

    def test_a_modified_missing_extra_or_symlinked_source_is_rejected(self):
        for name, change, said in (
            ("modified", lambda: (self.corpus / "notes.md").write_bytes(b"2026-01-05 rent = 901\n"), "'notes.md': the source has changed"),
            ("resized unread", lambda: (self.corpus / "image.png").write_bytes(b"other"), "'image.png': the source has changed size"),
            ("resized hidden", lambda: (self.corpus / ".hidden.md").write_bytes(b"x\n"), "'.hidden.md': the source has changed size"),
            ("now supported", lambda: (self.corpus / "image.png").rename(self.corpus / "image.md"), "'image.md': the source is not in"),
            ("missing", lambda: (self.corpus / "sub/terms.docx").unlink(), "'sub/terms.docx': the source is missing"),
            ("extra", lambda: (self.corpus / "new.txt").write_bytes(b"x\n"), "'new.txt': the source is not in the manifest"),
            ("extra unread", lambda: (self.corpus / ".cache").mkdir(), "'.cache': the source is not in the manifest"),
            ("renamed", lambda: (self.corpus / "mail.eml").rename(self.corpus / "post.eml"), "'mail.eml': the source is missing"),
        ):
            with self.subTest(name=name):
                change()
                self.assertIn(said, self.rejected())
            shutil.rmtree(self.corpus)
            self.write(SOURCES)
            ns.verify(self.corpus, self.out)
        (self.corpus / "notes.md").unlink()
        os.symlink(self.tmp / "tools" / "pdftotext", self.corpus / "notes.md")
        self.assertIn("notes.md: a symlink", self.rejected(ns.Refused))

    def test_a_modified_missing_extra_or_symlinked_output_or_manifest_is_rejected(self):
        manifest, copy = self.out / ns.MANIFEST, self.tmp / "copy"
        shutil.copytree(self.out, copy)

        def link(rel):
            (self.out / rel).unlink()
            os.symlink(copy / rel, self.out / rel)

        def forge():
            pinned = json.loads(manifest.read_text())
            pinned["outputs"][0]["source_sha256"] = "0" * 64
            manifest.write_bytes(ns.dump(pinned))

        for name, change, said in (
            ("modified", lambda: (self.out / "notes.md.txt").write_text("# Notes\n\n2026-01-05 rent = 901\nlast\n"), "notes.md.txt: differs"),
            ("longer", lambda: (self.out / "mail.eml.txt").write_text(EML_TEXT + "2026-01-06 rent = 1\n"), "mail.eml.txt: differs"),
            ("missing", lambda: (self.out / "sub/book.xlsx.txt").unlink(), "sub/book.xlsx.txt: missing from the output"),
            ("extra", lambda: (self.out / "sub/added.txt").write_text("2026-01-05 rent = 1\n"), "'sub/added.txt': an extra file"),
            ("extra folder", lambda: (self.out / "empty").mkdir(), "'empty': an extra folder"),
            ("symlink", lambda: link("notes.md.txt"), "'notes.md.txt': a symlink in the output"),
            ("manifest modified", lambda: manifest.write_text(manifest.read_text() + "\n"), "normalization.json: differs"),
            ("manifest forged", forge, "the source has changed"),
            ("manifest replaced", lambda: manifest.write_text('{"outputs": 1}'), "not a manifest of this tool"),
            ("manifest unreadable", lambda: manifest.write_bytes(b"[" * 100_000), "not a manifest of this tool"),
            ("manifest missing", manifest.unlink, "normalization.json: missing from the output"),
            ("manifest symlink", lambda: link(ns.MANIFEST), "'normalization.json': a symlink in the output"),
        ):
            with self.subTest(name=name):
                change()
                self.assertIn(said, self.rejected())
            shutil.rmtree(self.out)
            shutil.copytree(copy, self.out, symlinks=True)
            ns.verify(self.corpus, self.out)
        os.symlink(self.out, self.tmp / "linked")
        self.assertIn("not a symlink", self.rejected(out=self.tmp / "linked"))
        self.assertIn("must be a directory", self.rejected(out=self.tmp / "absent"))
        self.assertIn("contain each other", self.rejected(ns.Refused, corpus=self.tmp))

    def test_the_command_exits_1_on_a_mismatch_and_lists_every_difference(self):
        (self.corpus / "notes.md").write_bytes(b"changed\n")
        (self.out / "stray.txt").write_text("x\n")
        before, error = tree(self.tmp), io.StringIO()
        with contextlib.redirect_stderr(error):
            self.assertEqual(ns.main([str(self.corpus), "--out", str(self.out), "--verify"]), 1)
        self.assertEqual(error.getvalue().splitlines(), [
            "mismatch: 'notes.md': the source has changed", "mismatch: normalization.json: differs from what the corpus gives now",
            "mismatch: notes.md.txt: differs from what the corpus gives now", "mismatch: 'stray.txt': an extra file in the output"])
        self.assertEqual(tree(self.tmp), before)


if __name__ == "__main__":
    unittest.main()
