# Filesystem Support for Atomic Publication

Core never overwrites a Vault file in place. It stages the new bytes in a sibling temporary file
(`.sb-turn-*`), swaps it with the target in one atomic step, then compares the displaced bytes with
the bytes it expected. A mismatch means a person saved the file in the meantime (for example from
an editor such as Obsidian); Core swaps the person's bytes back and keeps its own bytes as a held
save instead of losing either.

The primitives live in `crates/sb-core/src/fs_exchange.rs` and what a write does with them in
`crates/sb-core/src/turn/publish.rs`; the tests in
`crates/sb-core/tests/fs_exchange_roots.rs` run that publication against every local filesystem
root the test process can reach (the Cargo target directory, the system temp directory and
`/dev/shm`).

## Primitives

| Operation | Linux | macOS | Other |
|---|---|---|---|
| Replace | `renameat2(RENAME_EXCHANGE)` | `renamex_np(RENAME_SWAP)` | unsupported |
| Create | `renameat2(RENAME_NOREPLACE)` | `renamex_np(RENAME_EXCL)` | unsupported |
| Delete | no-replace move-aside, compare, unlink | same | unsupported |
| Move | create at the new path, then delete at the old one | same | unsupported |
| Durability | `fsync` of the temp file, then of the parent directory | same | n/a |

Linux calls go through the raw `renameat2` syscall, so they do not depend on the glibc wrapper.

## Verified Behavior

Verified on Linux 7.0 (x86_64) on ext4 and tmpfs:

| Check | ext4 | tmpfs |
|---|---|---|
| Probe: exchange swaps contents, no-replace refuses an existing target | pass | pass |
| Create with no-replace; a file that is there already, or appears meanwhile, stays and Core's bytes are held | pass | pass |
| Replace: displaced bytes equal the expected bytes, displaced file removed, no temp left | pass | pass |
| Concurrent in-place save (truncate and write on the same inode) before the exchange: detected, person's bytes restored, Core bytes held | pass | pass |
| Editor holding an open descriptor: still reads the displaced inode; late writes never reach the published file | pass | pass |
| Delete: move-aside and unlink; a concurrent save is restored to the path | pass | pass |
| A replaced or moved file keeps its permission bits (a private note stays private) | pass | pass |
| Parent directory `fsync` | pass | pass |
| Exchange with a missing entry fails `NotFound` without side effects | pass | pass |
| Rename across mounts (ext4 to tmpfs) fails `EXDEV` for both exchange and no-replace, nothing moves | pass | pass |

The same tests pass on macOS 27.2 (Apple silicon) on APFS, through `renamex_np`.

## Paths That Cannot Be Published

A write is refused before its commit when a path cannot stand where it is named: under a file, over
a folder, with a name of more bytes than the file system holds, or in a folder Core may not change.
When a path stops being publishable only after the commit, Core holds its bytes, publishes the rest
and goes on; `second-brain recover` puts the file in place once the cause is gone. The same holds
for a temporary file that a crash left in such a folder: `recover` names it in `waiting`, `health`
reports it, and no other write waits for it.

## Names That Differ Only by Case

APFS as macOS formats it by default, and the file systems of Windows, take `Topic.md` and
`topic.md` for one name, while Git and Core tell them apart. Core therefore keeps every Vault to
names that are the same on both kinds of file system:

- A Vault holds no two names, files or folders, that differ only by case (or only by Unicode
  form). A write or a move onto such a name is refused (`path_case_collision`) on every platform,
  Linux included, so a Vault never becomes one that another machine cannot hold.
- A rename that changes only the case of a name is refused the same way: where case is ignored the
  old and the new name are one directory entry. Rename through another name, in two writes.
- A read finds a document only under its exact spelling. Where a lookup of `TOPIC.md` would find
  `Topic.md`, Core compares the name with the directory's own listing and answers
  `source_not_found`.
- A collision a person committed on a file system that allows it is reported by `health` for each
  name the work tree lists, and blocks no other write. Where such a Vault is checked out on a file
  system that ignores case, only one of the two files is there; `health` reports the collision on
  it and says that Git holds both names.
- A person who renames only the case of a name outside Core, in a file manager or an editor: where
  the file system ignores case, Git does not see the rename and `git status` prints nothing. Core
  compares names exactly, so `health` reports the old spelling as deleted, the new one as not
  committed and the two as one name, `doctor` warns, and Core refuses a write to either spelling
  (`manual_edit`) and a new name under a renamed folder (`path_case_collision`) until Git and the
  work tree agree again.

What heals such a Vault depends on where the two spellings are; `health` gives the matching step
with each finding. These were run on macOS on a case-insensitive APFS volume:

| What happened | What heals it |
|---|---|
| A note was renamed by case outside Core | Rename it back, or record the rename: `git mv Notes/topic.md Notes/Topic.md`, then commit. `git add -A` does not see the rename |
| A folder of notes was renamed by case | Rename it back, or record the rename through another name: `git mv Notes/research Notes/research-renamed`, `git mv Notes/research-renamed Notes/Research`, then commit. A direct `git mv` of the folder fails |
| A project folder was renamed by case | Rename it back. A project's folder is its lower-case slug |
| A name was changed only in its Unicode form | Rename it back |
| Git holds two notes, or two folders, whose names differ only by case | Give the one that is on disk another name in Git and check both out. With `Notes/topic.md` on disk and `Notes/Topic.md` in Git alone: `git mv Notes/topic.md Notes/topic-2.md`, `git checkout -- Notes/Topic.md Notes/topic-2.md`, then commit. Never `git mv` one onto the other: where case is ignored Git keeps one text and drops the other from the tree |

## Tiers

- **Tier 1, Linux local filesystems with `RENAME_EXCHANGE`:** verified on ext4 and tmpfs.
  btrfs, xfs and f2fs implement the flag in the kernel but are not yet verified by this suite.
- **Tier 2, macOS APFS with `renamex_np(RENAME_SWAP)`:** verified on a case-insensitive APFS
  volume, the default.
- **Tier 3, unsupported:** any filesystem whose probe fails (the rename returns `EINVAL`,
  `ENOSYS` or `ENOTSUP`, or the swap does not take effect). Core fails closed with
  `unsupported_filesystem` unless the owner explicitly opts into a non-atomic fallback.
- **Not yet verified:** overlayfs (container layers), Linux bind mounts, network filesystems
  (NFS, SMB) and Docker Desktop host mounts. Core probes the Vault directory at runtime and
  treats any failure as Tier 3.

## Cross-Mount Rule

The staging temp file is always created in the target's own directory, so publication never
crosses a mount. A Vault that spans mounts is refused by the walk rules; if a rename still
reports `EXDEV`, Core treats it as a hard failure, never as a copy-and-delete.
