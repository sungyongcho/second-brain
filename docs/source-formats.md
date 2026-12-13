# Source formats

[`scripts/distill.py`](../scripts/distill.py) reads `.txt` and `.md` files only
([Distillation](distillation.md)). [`scripts/normalize_sources.py`](../scripts/normalize_sources.py)
turns a mixed folder of documents into such text files first, and records for each of them which
original bytes it came from.

The script is one Python file for CPython 3.9 or newer on Linux or macOS. It uses the standard
library, plus `pdftotext` (poppler) for PDF when that is installed. It opens no network
connection, calls no model, reads only the folder you name and writes only the new directory you
name. In that folder it opens only the files it can convert: a file of another type and a hidden
file are listed by name and size and never opened. It treats every file as untrusted.

## Run it

```sh
python3 scripts/normalize_sources.py RAW --out NORMALIZED            # convert
python3 scripts/normalize_sources.py RAW --out NORMALIZED --verify   # recompute and compare
python3 scripts/distill.py plan NORMALIZED --originals RAW --work WORK
```

`NORMALIZED` must not exist yet. It must lie outside `RAW` and must not contain it. It must also
lie outside every Vault and every Git worktree: the run is refused when the directory, after its
symlinks are resolved, or any folder above it holds `PRINCIPAL.md` or `.git`. `.git` counts as a
directory and as a file, which is what a linked worktree and a submodule have. A home directory
that is itself a Git repository therefore rules out every place below it; use a directory
elsewhere, such as one under `/tmp`. `RAW` is only read and may lie anywhere, also in a repository.

The first command prints how many files it normalized, every file it left out with the reason,
and every note on a file it read only in part.

| Exit code | Meaning |
|---|---|
| 0 | Converted, or verified. |
| 1 | `--verify` found a difference; each one is printed as `mismatch: ...`. |
| 2 | Refused: a bad place for the output, a symlink or unsafe name in the corpus, or a whole-run limit. Nothing was written. |

## What is read

The file name extension decides, without regard to case, and it decides before the file is
opened. Four kinds of file are left out from their name and size alone, and are never opened:

| Reason in the manifest | File |
|---|---|
| `hidden name, not read` | A file or folder whose name starts with a dot. Nothing below such a folder is listed. |
| `unsupported file type, not read` | Any extension that is not in the table below, or none. |
| `path with irregular spaces or longer than 296 characters, not read` | A supported file under such a path. |
| `larger than 32000000 bytes, not read` | A supported file over the size limit. |

Every other file is opened and read in full:

| Extension | Text taken | Unit lines | Left out |
|---|---|---|---|
| `.txt`, `.md` | The file itself. It must be UTF-8. A byte order mark is dropped, `CRLF` becomes `LF` and a missing final newline is added. Nothing else changes: empty lines stay. | none | |
| `.docx`, `.docm` | Paragraphs and table rows of the main document, in document order, with the text of text boxes. Tracked insertions are kept. | `[body]` | Tracked deletions, comments, footnotes, endnotes, headers, footers, automatic list and heading numbers, field codes, link targets, images, embedded files, macros. |
| `.xlsx`, `.xlsm` | Every sheet in workbook order, hidden ones too, row by row. | `[sheet N: name]`, with ` (hidden)` | Comments, charts, defined names, pivot data, images, macros. |
| `.pptx`, `.pptm` | Every slide in presentation order, hidden ones too: the text of its shapes and tables. | `[slide N]`, with ` (hidden)` | Speaker notes, comments, masters and layouts, charts and diagrams, images, macros. |
| `.eml` | The `Date`, `From`, `To`, `Cc` and `Subject` headers, decoded and unfolded, then every `text/plain` part that is not an attachment. | `[headers]`, `[part N: text/plain]` | Every other header, HTML parts, attachments, attached messages, text parts in a character set Python does not know. |
| `.pdf` | What `pdftotext -q -enc UTF-8 -eol unix` extracts, page by page. | `[page N]` | Pages without a text layer (no OCR), images, forms, attachments. |

A unit line names the page, sheet, slide or part that the lines after it come from. In all
formats except `.txt` and `.md`, each source line is trimmed, a control character becomes a
space and empty lines are dropped, so a line number of the normalized file always points at one
line of extracted text.

Tables in Word and PowerPoint, and rows of a sheet, become one line per row: `Day | Price`. An
empty column before a filled one keeps its separator (`Day |  | Price`), and nothing is written
after the last filled cell. When a cell holds several lines, every line of that row keeps a line
of its own instead, so that no source line is merged with another.

Spreadsheet cells show the stored value. A formula is never evaluated: the value saved with it
is shown. A cell whose style is a date or time format is written in ISO form
(`2026-01-05`, `2026-01-05T12:00:00`, `12:00:00`) in the workbook's 1900 or 1904 date system. No
other number format is applied: a cell shown as `25%` in Excel reads `0.25`.

Macros are never read or run. A relationship that points outside the archive is never followed,
and an XML part with a `DOCTYPE` declaration is refused, so no entity is expanded or fetched.

When a file is read only in part, its manifest entry says so in `notes`, for example
`speaker notes left out`, `formulas never evaluated: the values stored with them are shown`,
`2 attachments and parts that are not plain text left out` or
`no text found: scanned pages are not read`.

## The output directory

Each source `RAW/sub/terms.docx` becomes `NORMALIZED/sub/terms.docx.txt`: the relative path with
`.txt` added, so two sources never share an output. `NORMALIZED/normalization.json` is the
manifest. The directory holds nothing else.

```json
{
  "version": 1,
  "pdftotext": "24.02.0",
  "outputs": [
    {"path": "sub/terms.docx.txt", "sha256": "...", "source": "sub/terms.docx",
     "source_sha256": "...", "format": "docx", "units": [[1, "body"]],
     "notes": ["macros present, never read or run"]}
  ],
  "skipped": [
    {"source": "broken.docx", "sha256": "...", "reason": "could not be read as docx"},
    {"source": "image.png", "bytes": 51200, "reason": "unsupported file type, not read"},
    {"source": "huge.pdf", "bytes": 48000000, "reason": "larger than 32000000 bytes, not read"},
    {"source": ".DS_Store", "bytes": 6148, "reason": "hidden name, not read"},
    {"source": ".cache", "reason": "hidden name, not read"}
  ]
}
```

`sha256` of an output is the hash of the normalized file, and `source_sha256` the hash of the
original bytes. A skipped entry shows how much of the file the script saw:

| Entry has | The file was | Its reason |
|---|---|---|
| `sha256` | Opened and read in full; the hash covers all its bytes. Its conversion failed. | The failure, such as `could not be read as docx`. |
| `bytes`, no `sha256` | Never opened. The size comes from the directory entry. | Ends with `not read`. |
| neither | Never opened, and not a regular file: a hidden folder, or a hidden pipe or socket. | `hidden name, not read` |

No entry carries a hash of bytes that were not read. `pdftotext` is the version that ran, `null`
when a PDF was met and the tool is not installed, and absent when the corpus holds no PDF.

Two runs over the same corpus with the same script, Python and `pdftotext` write the same bytes.
The manifest holds no time, no absolute path and no user name.

## Provenance

Distillation cites a statement as `path:lines (page 3) sha256:... original-sha256:...` for
a PDF. The first hash covers the entire normalized file, the second the entire original.
The manifest ties the files together, and verification checks that the tie still holds:

```sh
python3 scripts/normalize_sources.py RAW --out NORMALIZED --verify
```

Verification converts `RAW` again in memory and compares the result with `NORMALIZED`. It writes
nothing, and in `RAW` it opens the same files as the conversion and no others. It fails when a
normalized file or the manifest was modified, removed or replaced by a symlink, and when
`NORMALIZED` holds any extra file or folder. A manifest that was edited to match edited text
fails as well, because the manifest is recomputed and not trusted.

What it can tell about a source depends on whether the script read it:

| Source | Compared by | A change it sees | A change it cannot see |
|---|---|---|---|
| Normalized, or opened and left out because its conversion failed | SHA-256 of all its bytes | Any change of a byte; the file removed or renamed | None |
| Left out unread: unsupported type, hidden file, irregular path, over the size limit | Name and size | The file removed, renamed or of another size | New content of the same size |
| Hidden folder, or a hidden pipe or socket | Name | It was removed or renamed | Anything below or in it |

A file or folder added to `RAW` fails verification whatever its name, unless it lies below a
hidden folder. Every hash that a citation carries belongs to the first row, so the limits of the
other two rows never touch a cited statement: they bound only what verification says about files
that gave no text. The command says so when it passes:

```text
verified: 6 normalized files match their sources
not verified: the content of 2 sources left out unread; their names and sizes match
```

A size that differs is reported as
`'image.png': the source has changed size (it is left out unread, so only its size is compared)`.

`distill.py plan`, `extract`, `resolve`, `check` and `request` run the same verification when
they are given the originals, and stop when it fails:

```sh
python3 scripts/distill.py check NORMALIZED --originals RAW --work WORK
```

From Python, `normalize_sources.verify(corpus, out)` returns a dict that maps the path of each
normalized file, relative to `out`, to the SHA-256 of its original bytes. It raises `Mismatch`
with the list of differences in `problems`, or `Refused` when the corpus or the output cannot be
read. Both are `ValueError`. `normalize_sources.MANIFEST` is the manifest's file name. The dict
holds the normalized files only, never a file that was left out.

`normalize_sources.check_output_path(path)` is the check that `normalize()` applies to its
destination, for any other code that writes beside it. It takes a `pathlib.Path` of a directory,
a file or a directory that does not exist yet, and raises `Refused` when the path, after its
symlinks are resolved, or any folder above it holds `PRINCIPAL.md` or `.git`. Otherwise it
returns nothing. A path that cannot be resolved or a folder that cannot be examined is refused
too. It looks at names only and creates nothing. It does not check that a path is new, apart
from the corpus or free of symlinks, and it says nothing about where a corpus may be read from.

`units` lists `[line, label]` pairs recorded by the converter when it writes a heading,
not guessed from the text. For example, `[[1, "page 1"], [9, "page 2"]]` puts lines 2 to 8
on page 1. A source line that itself reads `[page 3]` cannot start another page. Each
citation must be inside one unit; the generated headings themselves are not evidence.
Plain text has no generated headings and an empty `units` list.

## Privacy

- Everything runs on this machine. The script has no network code, follows no external link of
  a document and resolves no XML entity. `pdftotext` receives the PDF on its standard input, with
  an environment of `PATH` and `LC_ALL` only.
- The corpus is opened read-only and never changed. No temporary file is written: a source
  reaches its parser through a pipe.
- `NORMALIZED` is created with mode `0700` and its files with `0600`. When a run fails, the
  directory it created is removed.
- The normalized files are a full copy of the text of your documents, and the manifest lists
  the relative name of every file in the corpus, also of those left out and of hidden ones.
  Keep the directory as private as the originals and delete it when the distillation is done.
  The script refuses to create it inside a Git worktree or a Vault, so it cannot be committed
  with either by accident. What an agent sees later is this text.
- A mail's `From`, `To` and `Cc` addresses are copied; `Bcc`, `Received` and all other headers
  are not.
- A symlink anywhere in the corpus stops the run, so the script never reads a file outside the
  folder you named. A file or folder whose name starts with a dot and a file of an unsupported
  type are never opened: the script takes the name and the size from the directory listing.

## Limits

Every limit is a constant at the top of the script. A file that exceeds a file limit is left
out and recorded in `skipped`, and the run goes on. A whole-run limit stops the run before
anything is written.

| Limit | Value | When exceeded |
|---|---|---|
| Files and folders in the corpus | 5,000 | run stops |
| One source file | 32,000,000 bytes | left out unread, recorded by size |
| All source bytes read; a file left out unread counts nothing | 256,000,000 | run stops |
| Source path | 296 characters, single spaces only | left out unread, recorded by size |
| Entries of one Office archive | 5,000 | left out |
| One decompressed archive part | 32,000,000 bytes | left out |
| All decompressed bytes of a run | 256,000,000 | run stops |
| Elements and nesting of one XML part | 1,000,000 and 100 levels | left out |
| Sheet columns | 16,384, in ascending order within a row | left out |
| Parts of one mail, containers included | 1,000 | left out |
| Header lines of one mail and its parts | 256,000 bytes | left out |
| One normalized file | 2,000,000 bytes, the default `--max-file-bytes` of `distill.py` | left out |
| All normalized text | 64,000,000 bytes | run stops |
| Generated unit headings of one file | 5,000 | left out |
| Manifest | 8,000,000 bytes | run stops; mismatch on a larger saved copy |
| Files and folders in `NORMALIZED` on verification | 10,000 | mismatch |

These limits are counted before the work they bound is done, so the cost of a file follows from
the bytes it holds and the bytes it writes:

- An archive's entries are counted from the raw bytes before `zipfile` opens it. A part is
  decompressed only up to its limit, and only the parts the document names are decompressed.
- A sheet row stores only the cells it holds. A cell in column `XFD` costs one cell, and the
  separators of the line it writes count toward the size of the normalized file.
- A shared string is cut into lines once. A cell that names it costs only what it writes.
- A mail's parts and header lines are counted while the parser reads them, before it keeps them.
- Text files are handled as bytes and checked for size before they are decoded.

The standard library's archive, XML and mail parsers, and `pdftotext`, do work that these counts
cannot see. They therefore never run in the main process. Each Office file, mail and PDF is
parsed by a child process of its own, which gets the file on its standard input and nothing else:

| Limit of one child | Value |
|---|---|
| Wall clock | 60 seconds |
| CPU time | 61 seconds |
| Address space, parser of an Office file or mail | 1,000,000,000 bytes |
| Address space, `pdftotext` | 2,000,000,000 bytes |
| Output | one normalized file of 2,000,000 bytes, plus at most 196,608 bytes of parser metadata |
| Core dump | none |

A child that hits one of these is stopped, and its file is left out with the reason
`its parser did not finish within 60 seconds and 1000000000 bytes of memory`, or
`pdftotext gave no result within 60 seconds`. With a full corpus of 5,000 files the worst case
is therefore 5,000 children one after another, never two at once.

The CPU time, address space and core size are upper bounds, and the script only ever lowers a
limit. When it is started under a lower one, for example `ulimit -v`, `ulimit -t` or the quota
of a job, the child keeps that lower soft or hard limit. The reason in the manifest names the
script's own values in that case too.

## Gaps

- No OCR. A scanned PDF gives its unit lines and the note `no text found`.
- Not read at all: legacy `.doc`, `.xls` and `.ppt`, OpenDocument, RTF, HTML, `.msg`, mbox,
  images, and text files in an encoding other than UTF-8. Encrypted Office files and PDFs are
  left out as unreadable.
- A mail whose only body is HTML gives its headers alone. Attachments are counted, not opened,
  and so are forwarded messages attached as `message/rfc822`.
- Word: automatic numbers of lists and headings are not in the text, and neither are comments,
  footnotes, headers or footers. Excel: hidden rows and columns are read without a mark, a merged
  cell shows its value once, and numbers are not formatted. PowerPoint: text inside charts and
  diagrams is not read.
- PDF text is in the order `pdftotext` gives it. Columns and tables can come out interleaved.
- Verification compares bytes, so it needs the same script, the same limits and the same
  `pdftotext` version as the run that wrote the directory, and it can also differ between Python
  versions in how a mail header is decoded. After such a change, normalize again into a new
  directory.
- The time and memory limits of a child depend on the machine. A file close to one of them can
  be read on one run and left out on the next, which verification reports as a mismatch.
- The address-space and CPU limits rely on POSIX resource limits. Linux enforces both. A system
  that does not enforce an address-space limit is left with the counted limits and the wall
  clock. Windows is not supported.
- A file that is left out unread is recorded by size only, so verification notices that such a
  file changed only when its size did, and it sees nothing below a hidden folder
  ([Provenance](#provenance)). Such a file is never part of the output. A file that an
  application rewrites by itself, such as `.DS_Store`, fails verification when its size changes
  or when it first appears; remove it or normalize again.
- A file that grows past the size limit between the listing and the read is opened, dropped
  and recorded like any file over the limit.
- The check for a Vault or a Git worktree goes by `PRINCIPAL.md` and `.git` in the folders above
  the output directory. It does not ask Git, so it knows neither a bare repository nor a work
  tree set through `GIT_DIR` or `core.worktree`.
- A stored, uncompressed part that itself contains several thousand zip directory signatures,
  such as a large embedded archive, makes the file count as having too many entries.

## Maintain it

The tests build every document in memory and need no installed tool. A limit is tested by
lowering it, never by a large input. Run them from the repository root, under a memory limit of
their own:

```sh
(ulimit -v 3000000; python3 -B -m unittest discover -s tests/answers -p test_normalize_sources.py)
```

The tests write to the temporary directory, which must lie outside every Vault and Git worktree
like any other output. When the default one does not, every test fails with a message that says
so; point `TMPDIR` at a directory that does:

```sh
(ulimit -v 3000000; TMPDIR=/tmp python3 -B -m unittest discover -s tests/answers -p test_normalize_sources.py)
```
