#!/usr/bin/env python3
"""Offline conversion of a mixed folder of documents into plain text files for distill.py.

    normalize_sources.py CORPUS --out DIR            # convert CORPUS into the new directory DIR
    normalize_sources.py CORPUS --out DIR --verify   # recompute DIR from CORPUS and compare; writes nothing

Python 3.9+ standard library only, plus `pdftotext` for PDF when it is installed. No network. It
opens only the files of CORPUS whose names it can convert: a hidden name, an unsupported type and
a file over the size limit are recorded by name and size and never opened. It writes only the new
directory DIR, which may lie in no Vault and no Git worktree, and treats every input as untrusted:
each Office file, mail and PDF is parsed in a child process of its own under hard limits. Formats,
manifest and limits: docs/source-formats.md.
"""

import argparse
import codecs
import datetime
import email
import email.message
import email.policy
import hashlib
import io
import itertools
import json
import os
from pathlib import Path
import posixpath
import re
import shutil
import stat
import subprocess
import sys
import threading
import unicodedata
import xml.etree.ElementTree as ET
import zipfile

try:
    import resource
except ImportError:  # no process limits on this system
    resource = None

MANIFEST = "normalization.json"
MAX_ENTRIES = 5_000  # files and folders in the corpus, and in DIR on verification
MAX_FILE_BYTES = 32_000_000  # one source file; a larger one is left out unread
MAX_INPUT_BYTES = 256_000_000  # all source bytes read in one run; a file left out unread counts nothing
MAX_ZIP_MEMBERS = 5_000  # entries of one DOCX, XLSX or PPTX, counted before the archive is opened
MAX_PART_BYTES = 32_000_000  # one decompressed archive member
MAX_UNPACKED_BYTES = 256_000_000  # all decompressed bytes in one run
MAX_XML_ELEMENTS = 1_000_000  # elements of one XML part
MAX_XML_DEPTH = 100
MAX_MAIL_PARTS = 1_000  # parts of one mail, the mail itself and nested ones included
MAX_MAIL_HEADER_BYTES = 256_000  # all header lines of one mail and its parts
MAX_OUTPUT_BYTES = 2_000_000  # one normalized file: the default --max-file-bytes of distill.py
MAX_TOTAL_OUTPUT_BYTES = 64_000_000
MAX_PATH = 296  # characters of a source path, so that the output path stays within distill.py's 300
MAX_MANIFEST_BYTES = 8_000_000
MAX_UNITS = 5_000  # page, slide, sheet or part boundaries in a single file
MAX_HEADER_BYTES = 196_608  # child response metadata, including its unit offsets
CHILD_SECONDS = 60  # wall clock of one child process, and its CPU time where the system can limit it
PARSER_MEMORY = 1_000_000_000  # address space of the child that parses one Office file or mail, likewise
PDF_MEMORY = 2_000_000_000  # address space of one pdftotext run, likewise
PARSE = "--parse-one"  # first argument of the child that parses one Office file or mail

OFFICE = {".docx": "docx", ".docm": "docx", ".xlsx": "xlsx", ".xlsm": "xlsx", ".pptx": "pptx", ".pptm": "pptx"}
FORMATS = {".md": "text", ".txt": "text", ".eml": "eml", ".pdf": "pdf", **OFFICE}
ROOTS = {"docx": "document", "xlsx": "workbook", "pptx": "presentation"}
EXTRAS = (  # parts of an Office file that are present and not read
    (re.compile(r"vbaProject"), "macros present, never read or run"),
    (re.compile(r"/(comments|footnotes|endnotes|header|footer)\d*\.xml$"), "comments, notes, headers and footers left out"),
    (re.compile(r"/notesSlides/"), "speaker notes left out"),
    (re.compile(r"/(media|embeddings)/"), "images and embedded files not read"),
)
CONTROL = re.compile(r"[\x00-\x08\x0b-\x1f\x7f-\x9f\ud800-\udfff]")
BIDI = {chr(c) for c in (*range(0x202A, 0x202F), *range(0x2066, 0x206A))}
CELL = re.compile(r"([A-Z]{1,3})[0-9]{1,7}")
NUMBER = re.compile(r"-?[0-9]+(?:\.[0-9]+)?(?:[eE][-+]?[0-9]+)?")
DATE_FORMATS = {*range(14, 23), *range(27, 37), *range(45, 48), *range(50, 59)}  # built-in date and time formats
SKIPPED_TAGS = {"Fallback", "del", "moveFrom", "pPr", "rPr"}  # duplicates, removed text and properties
PROTECTED = (("PRINCIPAL.md", "a Vault"), (".git", "a Git worktree"))  # what marks a tree no output may enter


class Refused(ValueError):
    """The corpus, the output directory or a whole-run limit stops the run. Nothing is written."""


class Mismatch(Refused):
    """Verification found DIR and CORPUS disagreeing; `problems` lists every difference."""

    def __init__(self, problems):
        super().__init__("; ".join(problems[:5]) + (f"; and {len(problems) - 5} more" if len(problems) > 5 else ""))
        self.problems = problems


class Skip(Exception):
    """One source file that is left out, with the reason recorded in the manifest."""


class Run:
    """The byte budgets of one run and the pdftotext it found."""

    def __init__(self):
        self.read = self.unpacked = self.written = 0
        self.tool = self.version = None


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def dump(manifest):
    return (json.dumps(manifest, ensure_ascii=False, indent=2) + "\n").encode()


def check_output_path(path):
    """Refuses a place to write that is, or lies inside, a Vault or a Git worktree.

    `path` is a pathlib.Path of a directory, a file or a directory that does not exist yet. Its
    symlinks are resolved first. Then the target and each of its ancestors is checked for
    `PRINCIPAL.md` (a Vault) and for `.git`, as a directory or as the file of a linked worktree or
    a submodule. Raises Refused (a ValueError) and otherwise returns nothing. A folder that cannot
    be checked is refused as well. Only names are looked at: nothing is opened, created or changed.
    It says nothing about where a corpus may be read from.
    """
    try:
        target = Path(path).resolve()
    except (OSError, RuntimeError, ValueError) as err:  # a symlink loop or a name the system rejects
        raise Refused(f"{path}: cannot be resolved: {err}") from err
    for folder in (target, *target.parents):
        for marker, kind in PROTECTED:
            try:
                os.lstat(folder / marker)
            except (FileNotFoundError, NotADirectoryError):
                continue
            except OSError as err:
                raise Refused(f"{folder}: cannot be checked for {marker}: {err.strerror or err}") from err
            raise Refused(f"{path}: inside {kind} ({folder} holds {marker}); choose a path outside it")


def read_file(path, limit):
    """Up to `limit` + 1 bytes of a regular file, never through a symlink."""
    fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | getattr(os, "O_NOFOLLOW", 0))
    with os.fdopen(fd, "rb") as file:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            raise Refused(f"{path.name!a}: not a regular file")
        return file.read(limit + 1)


def split(text):
    """The non-empty lines of an extracted text, with control characters replaced by spaces."""
    lines = (CONTROL.sub(" ", line).strip() for line in text.replace("\r\n", "\n").replace("\r", "\n").split("\n"))
    return [line for line in lines if line]


class Text:
    """The lines of one normalized file. Every source line stays a line of its own."""

    def __init__(self):
        self.lines, self.size = [], 0
        self.units = []

    def add(self, lines):
        for line in lines:
            self.size += len(line.encode()) + 1
            if self.size > MAX_OUTPUT_BYTES:
                raise Skip(f"normalized text larger than {MAX_OUTPUT_BYTES} bytes")
            self.lines.append(line)

    def unit(self, name, detail=""):
        """Record the boundary here, never by recognizing a label in the extracted text."""
        if len(self.units) >= MAX_UNITS:
            raise Skip(f"more than {MAX_UNITS} units")
        self.units.append([len(self.lines) + 1, name])
        self.add([f"[{' '.join(CONTROL.sub(' ', name + detail).split())}]"])

    def row(self, cells):
        """One table row from the (column, lines) of its cells, in column order from column 1.

        Single-line cells give one line with ` | ` for each column up to the last filled one. When
        a cell holds several lines, every line of the row keeps a line of its own. Empty cells are
        never stored, so a row costs what it holds and what it writes, however far apart its cells are.
        """
        cells = [(column, lines) for column, lines in cells if lines]
        if any(len(lines) > 1 for _, lines in cells):
            for _, lines in cells:
                self.add(lines)
        elif cells:
            parts, last = [], 1
            for column, lines in cells:
                parts.append(" | " * (column - last) + lines[0])
                last = column
            self.add(["".join(parts).lstrip()])

    def data(self):
        return "".join(line + "\n" for line in self.lines).encode()


# --- XML and Office archives -------------------------------------------------------------------


class Tree(ET.TreeBuilder):
    """Builds elements under their local names and refuses a DOCTYPE, and with it every entity."""

    def __init__(self):
        super().__init__()
        self.count = self.depth = 0

    def doctype(self, *_):
        raise Skip("unsafe XML: a DOCTYPE declaration")

    def start(self, tag, attrs):
        self.count, self.depth = self.count + 1, self.depth + 1
        if self.count > MAX_XML_ELEMENTS or self.depth > MAX_XML_DEPTH:
            raise Skip(f"XML with more than {MAX_XML_ELEMENTS} elements or {MAX_XML_DEPTH} levels")
        return super().start(tag.rpartition("}")[2], attrs)

    def end(self, tag):
        self.depth -= 1
        return super().end(tag.rpartition("}")[2])


def parse_xml(data):
    parser = ET.XMLParser(target=Tree())
    for start in range(0, len(data), 65536):  # in pieces, so that a DOCTYPE stops the parse early
        parser.feed(data[start:start + 65536])
    return parser.close()


class Archive:
    """An Office file read in memory: bounded members, never a path on disk, never a linked resource."""

    def __init__(self, data, run):
        if data.count(b"PK\x01\x02") > MAX_ZIP_MEMBERS:  # each entry of the directory starts with these bytes
            raise Skip(f"archive with more than {MAX_ZIP_MEMBERS} entries")
        self.zip, self.run = zipfile.ZipFile(io.BytesIO(data)), run
        self.names = self.zip.namelist()
        if len(set(self.names)) != len(self.names):
            raise Skip("archive with two entries of one name")

    def xml(self, name):
        if name not in self.names:
            raise Skip("a part of the document is missing")
        info = self.zip.getinfo(name)
        if info.compress_type not in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED):
            raise Skip("archive with an unusual compression method")
        with self.zip.open(info) as member:
            data = member.read(MAX_PART_BYTES + 1)
        self.run.unpacked += len(data)
        if self.run.unpacked > MAX_UNPACKED_BYTES:
            raise Refused(f"the corpus unpacks to more than {MAX_UNPACKED_BYTES} bytes; narrow it")
        if len(data) > MAX_PART_BYTES:
            raise Skip(f"archive member larger than {MAX_PART_BYTES} bytes")
        return parse_xml(data)

    def links(self, part):
        """The (id, kind, member name) of each internal relationship of `part`. External targets are dropped."""
        folder, name = posixpath.split(part)
        found = []
        for link in self.xml(posixpath.join(folder, "_rels", name + ".rels")).iter("Relationship"):
            target = link.get("Target", "")
            if link.get("TargetMode") != "External":
                member = target[1:] if target.startswith("/") else posixpath.join(folder, target)
                found.append((link.get("Id"), link.get("Type", "").rsplit("/", 1)[-1], posixpath.normpath(member)))
        return found


def link_id(element):
    return next((value for key, value in element.attrib.items() if key.endswith("}id")), None)


def paragraph(element):
    """The lines of one paragraph: runs joined, a line break or a nested paragraph starting a new line."""
    parts = []

    def walk(parent):
        for child in parent:
            if child.tag == "t":
                parts.append(child.text or "")
            elif child.tag == "tab":
                parts.append("\t")
            elif child.tag == "noBreakHyphen":
                parts.append("-")
            elif child.tag in ("br", "cr", "p"):
                parts.append("\n")
                walk(child)
                parts.append("\n")
            elif child.tag not in SKIPPED_TAGS:
                walk(child)

    walk(element)
    return split("".join(parts))


def row_cells(row):
    """The cells of a table row, also those wrapped in a content control."""
    for child in row:
        if child.tag == "tc":
            yield child
        elif child.tag not in SKIPPED_TAGS:
            yield from row_cells(child)


def blocks(element, text):
    """The paragraphs and table rows below `element`, in document order (WordprocessingML and DrawingML)."""
    for child in element:
        if child.tag == "p":
            text.add(paragraph(child))
        elif child.tag == "tr":
            cells = []
            for cell in row_cells(child):
                inner = Text()
                blocks(cell, inner)
                cells.append((len(cells) + 1, inner.lines))
            text.row(cells)
        elif child.tag not in SKIPPED_TAGS:
            blocks(child, text)


def docx(archive, part, root, text, notes):
    text.unit("body")
    blocks(root, text)


def pptx(archive, part, root, text, notes):
    targets = {key: name for key, _, name in archive.links(part)}
    for number, entry in enumerate(root.iter("sldId"), 1):
        slide = archive.xml(targets.get(link_id(entry), ""))
        text.unit(f"slide {number}", " (hidden)" if slide.get("show") in ("0", "false") else "")
        blocks(slide, text)


def rich(element):
    """The text of a shared or inline string: its own runs, without phonetic guides."""
    runs = [element, *(child for child in element if child.tag == "r")]
    return "".join(child.text or "" for run in runs for child in run if child.tag == "t")


def index(raw, size):
    """`raw` as an index below `size`, or -1. Only a short run of ASCII digits is ever converted."""
    return int(raw) if len(raw) <= 9 and raw.isascii() and raw.isdigit() and int(raw) < size else -1


def date_styles(styles):
    """For each cell style, whether its number format shows a date or a time."""
    custom = {}
    for entry in styles.iter("numFmt"):
        code = re.sub(r'"[^"]*"|\[[^\]]*\]|\\.|_.|\*.', "", entry.get("formatCode", ""))
        custom[entry.get("numFmtId")] = bool(re.search("[ymdhs]", code.lower()))
    cell_styles = styles.find("cellXfs")
    ids = [style.get("numFmtId", "0") for style in (cell_styles if cell_styles is not None else ())]
    return [custom.get(key, index(key, 59) in DATE_FORMATS) for key in ids]


def serial_date(raw, base):
    """A date serial number as an ISO day, day and time, or time of day; anything else unchanged."""
    serial = float(raw) if NUMBER.fullmatch(raw) else -1
    if not 0 <= serial < 2_958_466:  # through 9999-12-31
        return raw
    days, rest = divmod(round(serial * 86400), 86400)
    clock = f"{rest // 3600:02d}:{rest % 3600 // 60:02d}:{rest % 60:02d}"
    day = (base + datetime.timedelta(days=days)).isoformat()
    return clock if not days else f"{day}T{clock}" if rest else day


def xlsx(archive, part, book, text, notes):
    links = archive.links(part)
    kinds = {kind: name for _, kind, name in links}
    targets = {key: name for key, _, name in links}
    # Each shared string is cut into lines once, here: a cell that names it costs no more than it writes.
    shared = archive.xml(kinds["sharedStrings"]) if "sharedStrings" in kinds else ()
    strings = [split(rich(item)) for item in shared if item.tag == "si"]
    del shared
    dates = date_styles(archive.xml(kinds["styles"])) if "styles" in kinds else []
    later = any(entry.get("date1904") in ("1", "true") for entry in book.iter("workbookPr"))
    base = datetime.date(1904, 1, 1) if later else datetime.date(1899, 12, 30)
    seen = set()

    def lines(cell):
        kind = cell.get("t", "n")
        if kind == "inlineStr":
            return split("".join(rich(item) for item in cell if item.tag == "is"))
        raw = "".join(item.text or "" for item in cell if item.tag == "v")
        if any(item.tag == "f" for item in cell):
            seen.add("formulas never evaluated: the values stored with them are shown")
        if kind == "s":
            if index(raw, len(strings)) < 0:
                raise Skip("a cell names a shared string that does not exist")
            return strings[int(raw)]
        if kind == "b":
            return ["TRUE" if raw == "1" else "FALSE"]
        style = index(cell.get("s", ""), len(dates))
        if kind == "n" and style >= 0 and dates[style]:
            seen.add("date and time cells written in ISO form")
            return split(serial_date(raw, base))
        return split(raw)

    for number, sheet in enumerate(book.iter("sheet"), 1):
        hidden = " (hidden)" if sheet.get("state", "visible") != "visible" else ""
        text.unit(f"sheet {number}", f": {sheet.get('name', '')}{hidden}")
        for row in archive.xml(targets.get(link_id(sheet), "")).iter("row"):
            cells, last = [], 0
            for cell in row:
                if cell.tag != "c":
                    continue
                ref, column = CELL.fullmatch(cell.get("r", "")), last + 1
                if ref:
                    column = 0
                    for letter in ref.group(1):
                        column = column * 26 + ord(letter) - 64
                if not last < column <= 16_384:
                    raise Skip("cell references out of order")
                last = column
                cells.append((column, lines(cell)))
            text.row(cells)
    notes.extend(sorted(seen))


def office(data, kind, text, notes, run):
    archive = Archive(data, run)
    part = next((name for _, link, name in archive.links("") if link == "officeDocument"), None)
    root = archive.xml(part) if part is not None else None
    if root is None or root.tag != ROOTS[kind]:
        raise Skip(f"not a {kind} document")
    {"docx": docx, "xlsx": xlsx, "pptx": pptx}[kind](archive, part, root, text, notes)
    notes.extend(note for pattern, note in EXTRAS if any(pattern.search("/" + name) for name in archive.names))


# --- mail and PDF ---------------------------------------------------------------------------------


class Mail(email.policy.EmailPolicy):
    """The default mail policy, with each part and header charged to a limit before the parser keeps it."""

    used = None  # [parts, header characters] of the one mail parsed under this policy

    def message_factory(self, policy):
        self.used[0] += 1
        if self.used[0] > MAX_MAIL_PARTS:
            raise Skip(f"mail with more than {MAX_MAIL_PARTS} parts")
        return email.message.EmailMessage(policy=policy)

    def header_source_parse(self, sourcelines):
        self.used[1] += sum(map(len, sourcelines))
        if self.used[1] > MAX_MAIL_HEADER_BYTES:
            raise Skip(f"mail with more than {MAX_MAIL_HEADER_BYTES} bytes of headers")
        return super().header_source_parse(sourcelines)


def eml(data, text, notes):
    message = email.message_from_bytes(data, policy=Mail(used=[0, 0]))
    text.unit("headers")
    for name in ("Date", "From", "To", "Cc", "Subject"):
        for header in message.get_all(name, []):
            text.add(split(f"{name}: {' '.join(str(header).split())}"))
    number = others = unknown = 0
    parts = [message]
    while parts:
        part = parts.pop()
        if part.get_content_maintype() == "multipart" and part.is_multipart():
            parts.extend(reversed(part.get_payload()))
            continue
        number += 1
        if part.get_content_type() == "text/plain" and part.get_content_disposition() != "attachment":
            try:
                lines = split(part.get_content())
            except LookupError:  # a character set Python does not know
                unknown += 1
                continue
            text.unit(f"part {number}", ": text/plain")
            text.add(lines)
        else:
            others += 1
    if others:
        notes.append(f"{others} attachments and parts that are not plain text left out")
    if unknown:
        notes.append(f"{unknown} text parts in an unknown character set left out")


def extract(kind, data, run):
    """The normalized bytes of one Office file or mail and the notes on what was left out of it, or Skip."""
    text, notes = Text(), []
    try:
        if kind == "eml":
            eml(data, text, notes)
        else:
            office(data, kind, text, notes, run)
    except (Skip, Refused, MemoryError):  # out of memory ends the child: its parent reports the limit
        raise
    except Exception:  # whatever a parser makes of hostile input: the file is left out, the run goes on
        raise Skip(f"could not be read as {kind}") from None
    return text.data(), notes, text.units


def parser(kind, state):
    """The child side of parse(): one source on standard input, a JSON line and then the text on standard output."""
    state = json.loads(state)
    globals().update(state["limits"])
    run, said, text = Run(), {}, b""
    run.unpacked = state["unpacked"]
    try:
        text, said["notes"], said["units"] = extract(kind, sys.stdin.buffer.read(), run)
    except Refused as err:
        said["refused"] = str(err)
    except Skip as err:
        said["skip"] = str(err)
    said["unpacked"] = run.unpacked
    sys.stdout.buffer.write(json.dumps(said).encode() + b"\n" + text)
    return 0


def restrict(memory):
    """Lowers the CPU time, address space and core size of this process to the child's limits.

    A limit is only ever lowered. Where the caller already runs under a lower soft or hard limit,
    for example `ulimit -v` or a job's CPU quota, that one stays as it is.
    """
    for name, value in (("RLIMIT_CPU", int(CHILD_SECONDS) + 1), ("RLIMIT_AS", memory), ("RLIMIT_CORE", 0)):
        try:
            which = getattr(resource, name)
            # No limit is RLIM_INFINITY, which is -1 on some systems and the largest number on others.
            current, unlimited = resource.getrlimit(which), resource.RLIM_INFINITY
            resource.setrlimit(which, tuple(value if now == unlimited or now > value else now for now in current))
        except (AttributeError, OSError, ValueError):
            pass  # a limit this system does not have or does not allow


def contained(argv, data, memory, limit):
    """Runs `argv` with `data` on its standard input and returns (its output, its exit code).

    The child gets CHILD_SECONDS of wall clock, and where the system can limit them at most `memory`
    bytes of address space and as much CPU time: restrict(). It is stopped once it wrote more than
    `limit` bytes, of which `limit` + 1 are returned. The exit code is None when the clock stopped it.
    """
    process = subprocess.Popen(
        argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        env={"PATH": os.defpath, "LC_ALL": "C"}, preexec_fn=(lambda: restrict(memory)) if resource else None,
    )
    late = threading.Event()

    def feed():
        try:
            process.stdin.write(data)
            process.stdin.close()
        except OSError:
            pass  # the reader stopped early

    def stop():
        late.set()
        process.kill()

    timer, feeder = threading.Timer(CHILD_SECONDS, stop), threading.Thread(target=feed, daemon=True)
    timer.start()
    feeder.start()
    try:
        raw = process.stdout.read(limit + 1)
        if len(raw) <= limit:
            process.wait()  # the timer ends a run that hangs here
    finally:
        process.kill()
        timer.cancel()
        code = process.wait()
        feeder.join()
        timer.join()
        process.stdout.close()
    return raw, None if late.is_set() else code


def parse(kind, data, run):
    """extract() in a child process of its own, so that no Office file or mail costs more than the child may use.

    zipfile, the XML parser and the mail parser are not ours to bound, so they never run in this process.
    """
    limits = {name: value for name, value in globals().items() if name.startswith("MAX_")}
    state = json.dumps({"unpacked": run.unpacked, "limits": limits})
    argv = [sys.executable, "-I", "-S", "-B", os.path.abspath(__file__), PARSE, kind, state]
    raw, code = contained(argv, data, PARSER_MEMORY, MAX_OUTPUT_BYTES + MAX_HEADER_BYTES)
    head, _, text = raw.partition(b"\n")
    if code != 0 or len(head) >= MAX_HEADER_BYTES or len(text) > MAX_OUTPUT_BYTES:
        raise Skip(f"its parser did not finish within {CHILD_SECONDS} seconds and {PARSER_MEMORY} bytes of memory")
    said = json.loads(head)
    run.unpacked = said["unpacked"]
    if "refused" in said:
        raise Refused(said["refused"])
    if "skip" in said:
        raise Skip(said["skip"])
    return text, said["notes"], said["units"]


def pdf(data, text, notes, run):
    if run.tool is None:
        run.tool = shutil.which("pdftotext") or ""
        if run.tool:
            try:
                said = subprocess.run([run.tool, "-v"], capture_output=True, timeout=10, stdin=subprocess.DEVNULL)
                found = re.search(rb"version ([0-9A-Za-z._-]{1,40})", said.stderr + said.stdout)
            except (OSError, subprocess.SubprocessError):
                found = None
            run.version = found.group(1).decode() if found else "unknown"
    if not run.tool:
        raise Skip("pdftotext is not installed")
    argv = [run.tool, "-q", "-enc", "UTF-8", "-eol", "unix", "-", "-"]
    raw, code = contained(argv, data, PDF_MEMORY, MAX_OUTPUT_BYTES)
    if code is None:
        raise Skip(f"pdftotext gave no result within {CHILD_SECONDS} seconds")
    if len(raw) > MAX_OUTPUT_BYTES:
        raise Skip(f"normalized text larger than {MAX_OUTPUT_BYTES} bytes")
    if code:
        raise Skip("pdftotext could not read it")
    pages, empty = raw.decode("utf-8", "replace").split("\f"), True
    for number, page in enumerate(pages[:-1] if len(pages) > 1 and not pages[-1].strip() else pages, 1):
        text.unit(f"page {number}")
        lines = split(page)
        text.add(lines)
        empty = empty and not lines
    if empty:
        notes.append("no text found: scanned pages are not read")


# --- the corpus -----------------------------------------------------------------------------------


def convert(kind, data, run):
    """The normalized bytes of one source and the notes on what was left out of it, or Skip."""
    if kind == "text":  # on the bytes: nothing here grows beyond the size of the file
        text = (data[len(codecs.BOM_UTF8):] if data.startswith(codecs.BOM_UTF8) else data).replace(b"\r\n", b"\n")
        out = text + b"\n" if text and not text.endswith(b"\n") else text
        if len(out) > MAX_OUTPUT_BYTES:
            raise Skip(f"normalized text larger than {MAX_OUTPUT_BYTES} bytes")
        try:
            out.decode("utf-8")
        except UnicodeDecodeError:
            raise Skip("not UTF-8 text") from None
        return out, [], []
    try:
        if kind != "pdf":
            return parse(kind, data, run)
        text, notes = Text(), []
        pdf(data, text, notes, run)
        return text.data(), notes, text.units
    except (Skip, Refused):
        raise
    except Exception:  # a child that could not be started or answered with nonsense
        raise Skip(f"could not be read as {kind}") from None


def walk(root):
    """Every file below `root` as (relative path, path, entry) in path order. A symlink stops the run."""
    if root.is_symlink() or not root.is_dir():
        raise Refused(f"{root}: must be a directory, not a symlink")
    found, folders, count = [], [root], 0
    while folders:
        folder = folders.pop()
        with os.scandir(folder) as entries:  # never more of a folder than the run may still hold
            for entry in sorted(itertools.islice(entries, MAX_ENTRIES + 1 - count), key=lambda e: e.name):
                rel, count = (Path(entry.path).relative_to(root).as_posix(), count + 1)
                if count > MAX_ENTRIES:
                    raise Refused(f"{root}: more than {MAX_ENTRIES} files and folders; narrow it")
                if any(unicodedata.category(c) in ("Cc", "Cs") or c in BIDI for c in rel):
                    raise Refused(f"{rel!a}: a name with a control character or outside UTF-8")
                if entry.is_symlink():
                    raise Refused(f"{rel}: a symlink")
                if entry.is_dir(follow_symlinks=False) and not entry.name.startswith("."):
                    folders.append(Path(entry.path))
                elif entry.is_file(follow_symlinks=False) or entry.name.startswith("."):
                    found.append((rel, Path(entry.path), entry))
                else:
                    raise Refused(f"{rel}: not a regular file")
    return sorted(found)


def unread(rel, name, kind, size):
    """Why a source is left out without being opened, or None. Decided from its name and its size alone."""
    if name.startswith("."):
        return "hidden name, not read"
    if kind is None:
        return "unsupported file type, not read"
    if rel != " ".join(rel.split()) or len(rel) > MAX_PATH:
        return f"path with irregular spaces or longer than {MAX_PATH} characters, not read"
    if size > MAX_FILE_BYTES:
        return f"larger than {MAX_FILE_BYTES} bytes, not read"
    return None


def build(corpus):
    """The manifest and the bytes of every normalized file, computed from the corpus alone.

    A source is opened only after unread() let it pass. One that is left out unread is recorded with
    its size and no hash, and a hidden folder with its name alone: nothing below it is listed.
    """
    run, outputs, entries, skipped = Run(), {}, [], []
    unit_bytes = 0
    for rel, path, entry in walk(Path(corpus)):
        regular = entry.is_file(follow_symlinks=False)  # walk() lets a hidden name be anything but a symlink
        size = entry.stat(follow_symlinks=False).st_size if regular else None
        kind = FORMATS.get(path.suffix.lower())
        reason = unread(rel, entry.name, kind, size)
        if reason is None:
            data = read_file(path, MAX_FILE_BYTES)
            if len(data) > MAX_FILE_BYTES:  # it grew after it was listed: what was read is dropped unused
                size, reason = max(len(data), path.lstat().st_size), f"larger than {MAX_FILE_BYTES} bytes, not read"
        if reason is not None:
            skipped.append({"source": rel, **({"bytes": size} if regular else {}), "reason": reason})
            continue
        run.read += len(data)
        if run.read > MAX_INPUT_BYTES:
            raise Refused(f"the corpus holds more than {MAX_INPUT_BYTES} bytes; narrow it")
        digest = sha256(data)
        try:
            out, notes, units = convert(kind, data, run)
        except Skip as err:
            skipped.append({"source": rel, "sha256": digest, "reason": str(err)})
            continue
        run.written += len(out)
        if run.written > MAX_TOTAL_OUTPUT_BYTES:
            raise Refused(f"the normalized text exceeds {MAX_TOTAL_OUTPUT_BYTES} bytes; narrow the corpus")
        unit_bytes += len(dump(units))
        if unit_bytes > MAX_MANIFEST_BYTES:
            raise Refused("too many unit boundaries for one manifest; narrow the corpus")
        outputs[rel + ".txt"] = out
        entries.append({"path": rel + ".txt", "sha256": sha256(out), "source": rel, "source_sha256": digest,
                        "format": kind, "units": units, "notes": notes})
    manifest = {"version": 1}
    if run.tool is not None:
        manifest["pdftotext"] = run.version
    manifest.update(outputs=entries, skipped=skipped)
    if len(dump(manifest)) > MAX_MANIFEST_BYTES:
        raise Refused(f"the manifest exceeds {MAX_MANIFEST_BYTES} bytes; narrow the corpus")
    return manifest, outputs


def places(corpus, out):
    corpus, out = Path(corpus).resolve(), Path(out).resolve()
    if corpus == out or corpus in out.parents or out in corpus.parents:
        raise Refused("the output directory and the corpus must not contain each other")
    return out


def normalize(corpus, out):
    """Converts `corpus` into the new private directory `out` and returns the manifest written there."""
    try:
        target = places(corpus, out)
        check_output_path(Path(out))
        if os.path.lexists(out):
            raise Refused(f"{out}: already exists; choose a new directory")
        if not target.parent.is_dir():
            raise Refused(f"{target.parent}: not a directory")
        manifest, outputs = build(corpus)
        os.mkdir(target, 0o700)
        try:
            for rel, data in [*sorted(outputs.items()), (MANIFEST, dump(manifest))]:
                for parent in reversed((target / rel).relative_to(target).parents[:-1]):
                    if not (target / parent).is_dir():
                        os.mkdir(target / parent, 0o700)
                flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0)
                with os.fdopen(os.open(target / rel, flags, 0o600), "wb") as file:
                    file.write(data)
        except BaseException:
            shutil.rmtree(target, ignore_errors=True)  # only what this run created
            raise
    except OSError as err:
        raise Refused(f"{err.filename or out}: {err.strerror or err}") from err
    return manifest


def listing(root):
    """The files and folders of DIR by relative path, and a problem for each thing that is neither."""
    if root.is_symlink() or not root.is_dir():
        raise Mismatch([f"{root}: must be a directory, not a symlink"])
    files, found, problems, folders = set(), set(), [], [root]
    while folders:
        with os.scandir(folders.pop()) as entries:
            for entry in entries:
                rel = Path(entry.path).relative_to(root).as_posix()
                if len(files) + len(found) + len(problems) >= 2 * MAX_ENTRIES:
                    raise Mismatch([f"{root}: more than {2 * MAX_ENTRIES} files and folders"])
                if entry.is_symlink():
                    problems.append(f"{rel!a}: a symlink in the output")
                elif entry.is_dir(follow_symlinks=False):
                    found.add(rel)
                    folders.append(Path(entry.path))
                elif entry.is_file(follow_symlinks=False):
                    files.add(rel)
                else:
                    problems.append(f"{rel!a}: not a regular file in the output")
    return files, found, problems


def pins(manifest):
    """What a manifest records about each source: its SHA-256 when it was read, else its size, else its name alone."""
    rows = [*manifest["outputs"], *manifest["skipped"]]
    return {row["source"]: (row.get("source_sha256", row.get("sha256")), row.get("bytes")) for row in rows}


def compare(corpus, out):
    """What verify() does, returning the manifest that the corpus gives now."""
    try:
        if Path(out).is_symlink():
            raise Mismatch([f"{out}: must be a directory, not a symlink"])
        target = places(corpus, out)
        files, folders, problems = listing(target)
        recorded = read_file(target / MANIFEST, MAX_MANIFEST_BYTES) if MANIFEST in files else None
        manifest, outputs = build(corpus)
        try:
            then, now = pins(json.loads(recorded)) if recorded is not None else {}, pins(manifest)
            for source in sorted({*then, *now} if recorded is not None else ()):
                if then.get(source) != now.get(source):
                    state = "is missing" if source not in now else "has changed" if source in then else "is not in the manifest"
                    if source in then and source in now and then[source][0] is None and now[source][0] is None:
                        state = "has changed size (it is left out unread, so only its size is compared)"
                    problems.append(f"{source!a}: the source {state}")
        except (AttributeError, KeyError, TypeError, ValueError, RecursionError):
            problems.append(f"{MANIFEST}: not a manifest of this tool")
        wanted = {MANIFEST: dump(manifest), **outputs}
        for rel in sorted(files | set(wanted)):
            if rel not in wanted:
                problems.append(f"{rel!a}: an extra file in the output")
            elif rel not in files:
                problems.append(f"{rel}: missing from the output")
            elif (recorded if rel == MANIFEST else read_file(target / rel, len(wanted[rel]))) != wanted[rel]:
                problems.append(f"{rel}: differs from what the corpus gives now")
        needed = {parent.as_posix() for rel in wanted for parent in Path(rel).parents}
        problems.extend(f"{rel!a}: an extra folder in the output" for rel in sorted(folders - needed))
    except OSError as err:
        raise Refused(f"{err.filename or out}: {err.strerror or err}") from err
    if problems:
        raise Mismatch(problems)
    return manifest


def verify(corpus, out):
    """Recomputes `out` from `corpus` and compares, writing nothing.

    Returns the SHA-256 of the original source bytes for each normalized file, keyed by its path
    relative to `out`. Raises Mismatch (a ValueError) when a source, an output or the manifest is
    modified, missing, extra or a symlink, and Refused (a ValueError) when the corpus cannot be read.

    What it verifies depends on what was read. Every source that was opened, also one whose
    conversion failed, is compared by the SHA-256 of all its bytes. A source left out unread (a
    hidden name, an unsupported type, an irregular path, a file over the size limit) is compared
    by name and size only, and a hidden folder by name only: a change that keeps the size, and any
    change below a hidden folder, goes unseen. No such file is part of the returned dict.
    """
    return {row["path"]: row["source_sha256"] for row in compare(corpus, out)["outputs"]}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("corpus", help="directory of documents, read only")
    parser.add_argument("--out", required=True,
                        help="new directory for the text files, outside the corpus, any Vault and any Git worktree")
    parser.add_argument("--verify", action="store_true", help="recompute --out from the corpus and compare; writes nothing")
    args = parser.parse_args(argv)
    try:
        if args.verify:
            manifest = compare(Path(args.corpus), Path(args.out))
            print(f"verified: {len(manifest['outputs'])} normalized files match their sources")
            unopened = sum("sha256" not in row for row in manifest["skipped"])
            if unopened:
                print(f"not verified: the content of {unopened} sources left out unread; their names and sizes match")
            return 0
        manifest = normalize(Path(args.corpus), Path(args.out))
    except Mismatch as err:
        for problem in err.problems:
            print(f"mismatch: {problem}", file=sys.stderr)
        return 1
    except Refused as err:
        print(f"error: {err}", file=sys.stderr)
        return 2
    print(f"{len(manifest['outputs'])} files normalized into {args.out}, {len(manifest['skipped'])} left out")
    for row in manifest["skipped"]:
        print(f"left out: {row['source']} ({row['reason']})")
    for row in manifest["outputs"]:
        for note in row["notes"]:
            print(f"note: {row['source']}: {note}")
    return 0


if __name__ == "__main__":
    sys.exit(parser(*sys.argv[2:]) if sys.argv[1:2] == [PARSE] else main())
