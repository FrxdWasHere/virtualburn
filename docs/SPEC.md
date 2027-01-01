# VirtualBurn — Specification

Condensed spec from Fred's brief (23 Dec 2026). Licence: **CC0 1.0
Universal** (SPDX `CC0-1.0`), public repo
<https://github.com/FrxdWasHere/virtualburn>. Driver-signing route:
unruled (see `docs/driver-architecture.md`).

## 1. Product summary

VirtualBurn is a Windows 10/11 desktop application (Tauri 2 + React +
TypeScript front end, Rust-first core) that emulates a **writable CD/DVD
optical drive**. The end goal: Windows Explorer, ImgBurn, Nero, and other
burning software see a virtual recorder with blank virtual media
(CD-R/RW, DVD±R/RW) inserted, "burn" to it exactly as they would to real
hardware, and VirtualBurn saves the result as a disc image (ISO first,
MDF/MDS later).

It is built in phases. **Phase 1 (current) is only the disc-image
engine**: ISO 9660 + Joliet writer, a sector-level virtual-disc backend,
a CLI, and a desktop shell that creates ISOs directly. No virtual drive
or driver exists in Phase 1, and the app must not pretend one does.

## 2. Workflow (end state)

1. User creates a virtual disc definition: media type (e.g. CD-R 700 MB,
   DVD+R), output image path/format.
2. User inserts the blank virtual media into the virtual drive
   (Phases 4+; in Phase 1 this step is replaced by adding files directly
   in the app/CLI).
3. User burns from Explorer / ImgBurn / Nero as usual, or (Phase 1)
   adds files/folders in VirtualBurn and generates the image.
4. VirtualBurn writes sectors to the image file with real progress,
   finalises on close-session/eject, and leaves a valid, mountable image.

Phase 1 workflow is steps 1 → 3 (in-app file adding) → 4.

## 3. Media and capacities

Sector size is **2,048 bytes** (Mode 1 / DVD user data) throughout
Phase 1. Capacities are usable data sectors for single-session,
single-track data discs:

| Media | Capacity (sectors) | Capacity (bytes) | Notes |
|---|---:|---:|---|
| CD-R/RW 650 MB (74 min) | 333,000 | 681,984,000 | |
| CD-R/RW 700 MB (80 min) | 360,000 | 737,280,000 | Default CD size |
| DVD-R SL | 2,298,496 | 4,707,319,808 | |
| DVD+R SL | 2,295,104 | 4,700,372,992 | Slightly smaller than DVD-R |

Media types in scope overall: CD-R, CD-RW, DVD-R, DVD-RW, DVD+R, DVD+RW
(single-layer). Dual-layer, Blu-ray, and DVD-RAM are out of scope
(§9). The Phase 1 sector backend already models rewritable erase
semantics (erase only for CD-RW/DVD-RW/DVD+RW); full drive-level
format/rewrite behaviour through burning apps is Phase 6.

Capacity is enforced against the *image* size including filesystem
overhead (volume descriptors, path tables, directory records), not just
the sum of file sizes: an image that would exceed the media capacity is
rejected before writing, with a clear error naming the overage.

## 4. Filesystems

- **Phase 1: ISO 9660 + Joliet.** ISO 9660 Level 2 names (or the closest
  strict subset the writer implements — document the exact level in code)
  with Joliet supplementary volume descriptor for long/Unicode names.
  Files larger than 4 GiB − 1 cannot be represented in plain ISO 9660;
  the writer must reject them with a clear error rather than truncate.
- **Later: UDF** (needed for DVD-Video-style structures, >4 GiB files,
  and packet-writing/live-filesystem behaviour). UDF placement is on the
  roadmap (Phase 6 window, or earlier if Fred rules); it is explicitly
  not Phase 1. Explorer's "live file system" burning mode writes UDF,
  so full Explorer compatibility eventually depends on it — the
  "mastered" burn mode (ISO 9660/Joliet/UDF image mastered then written)
  works without our UDF writer because the client generates the image.

## 5. Output formats

- **Phase 1: ISO** (`.iso`) — raw 2,048-byte sector image, single data
  track. Universally mountable (Windows built-in mounting, etc.).
- **Later: MDF/MDS** (Alcohol format pair) — needed to represent what
  ISO cannot: multiple tracks/sessions, audio tracks, subchannel data,
  sector sizes other than 2,048, mixed-mode discs. ISO's limitations
  here are fundamental, not a writer bug: an audio CD or mixed-mode
  disc burned to the virtual drive cannot be faithfully saved as `.iso`,
  which is why MDF/MDS exists on the roadmap before audio support.
- No copy-protection emulation, ever (§9): formats store user data and
  disc structure, not protection schemes.

## 6. Architecture components

Modular Cargo workspace; each component independently testable:

| Component | Responsibility | Phase |
|---|---|---|
| `iso-engine` crate | Build ISO 9660 + Joliet images from a file tree; capacity accounting; atomic output | 1 |
| `virtualburn-core` crate | Media types, capacity presets, disc state machine, shared errors | 1 |
| `virtual-drive` crate | Sector-level disc backend: LBA read/write within capacity, finalize/erase semantics, metadata sidecar | 1–2 |
| CLI | List presets, estimate, and generate images from the terminal; scriptable, used by tests | 1 |
| Desktop shell (Tauri 2 + React/TS) | Disc definition UI, file adding, capacity meter, generation with real progress | 1 |
| `scsi-emulator` + `mmc-emulator` crates | SCSI/MMC command surface (see `docs/mmc-emulator.md`) over the backend; test-harness driven | 3 (PR, unmerged) |
| Emulator service | User-mode process owning the virtual drive state; talks to driver (IOCTL) and app (local pipe) | 4 |
| Kernel shim driver | Thin StorPort virtual miniport forwarding CDBs to the service; C, minimal | 4 |
| MDF/MDS + UDF modules | Additional image format and filesystem | 6 |

The emulator core must not depend on Windows APIs, so Phase 3 tests run
anywhere; Windows-specific code is confined to the service and driver.

## 7. Engineering principles

- **Rust-first.** Core, CLI, service, and app backend in Rust. The only
  planned non-Rust component is the kernel shim (C), for the reasons in
  `driver-architecture.md` §6.
- **Real progress only.** Progress bars reflect sectors/bytes actually
  handed to the output file (buffered; flushed and synced before the
  atomic rename, and the final report is exact), never timers or
  estimates presented as fact.
  If a stage's size is unknown, show it as indeterminate, honestly.
- **Atomic output.** Images are written to a temporary file and renamed
  into place on success; a failed/cancelled generation never leaves a
  partial file at the target path, and never overwrites an existing
  image without explicit confirmation.
- **No fake drive.** Until a real driver presents the virtual recorder
  to Windows (Phase 4), the UI must not show a drive letter, claim
  Explorer integration, or imply burning-app compatibility. Phase 1 is
  an ISO creator and says so.
- **Validate independently.** Generated images are checked with an
  independent reader (not our own parser alone). Phase 1 did this
  manually with pycdlib (both trees listed, files extracted
  byte-for-byte); wiring an independent reader into automated tests is
  still to do.
- **Deterministic output where feasible.** Same input tree + same
  settings → same image bytes (timestamps normalised or taken from
  source files consistently; document the choice).
- **CC0 hygiene.** No GPL/LGPL code copied in (WinCDEmu, WinSpd, Dokan
  are architecture references only — see `driver-architecture.md` §5).
  Dependencies must be CC0-compatible (permissive licences with notices
  retained are fine).

## 8. Phase 1 acceptance criteria

Phase 1 is done when all of the following hold:

- [x] User can create a disc definition (media type from §3, volume
      label, output path) in both the desktop app and the CLI.
- [x] User can add files and folders (file/folder dialogs in app;
      paths in CLI; drag-and-drop not yet); the tree shown matches
      what will be written.
- [x] Capacity meter/accounting includes filesystem overhead; adding
      content beyond media capacity is flagged before generation, and
      generation refuses over-capacity images with a clear error.
- [x] Generating produces a valid ISO 9660 + Joliet image at the chosen
      path, atomically (temp file + rename; failure leaves no partial
      output; CLI refuses to overwrite without `--force`, desktop uses
      the save dialog's confirmation).
- [x] Progress during generation reflects real bytes/sectors written.
- [ ] The ISO mounts in Windows (built-in mounting) and files read back
      byte-identical, including long/Unicode names via Joliet and
      nested directories.
- [ ] Independent-reader validation in automated tests. (Manual
      pycdlib validation passed for nested tree + Unicode names +
      empty file/dir with byte-for-byte extraction; over-capacity
      rejection is covered by unit tests. Automating the independent
      reader and a near-capacity case remain.)
- [x] Edge cases handled with clear errors, not panics or corrupt
      output: missing/unreadable source file, duplicate names after
      ISO 9660 name mangling, >4 GiB file, unwritable output path.
- [x] The app presents itself honestly as an ISO creator; no virtual
      drive is claimed or simulated in the UI.

## 9. Explicit non-goals (Phase 1, and where noted overall)

- **Virtual drive / kernel driver** — Phase 4. Not in Phase 1 in any
  form, including UI mock-ups presented as working.
- **UDF** — later phase (see §4).
- **Audio CD / mixed-mode** — Phase 6, and only with MDF/MDS (ISO
  cannot represent them, §5).
- **Multisession** — Phase 6. Phase 1 images are single-session,
  finalised.
- **Drive-level rewritable format/rewrite semantics** — Phase 6
  (the Phase 1 sector backend models erase; no burning app can reach
  it yet).
- **Blu-ray (BD-R/RE), dual-layer, DVD-RAM** — out of scope overall
  unless Fred rules otherwise.
- **Copy protection** — out of scope overall: no emulation of
  protection schemes, no ripping/decryption features. VirtualBurn
  records what a burning app writes to blank media; it is not a
  disc-copying tool.
- **Burning to real hardware** — out of scope; IMAPI/ImgBurn already
  do that. VirtualBurn is the target, not the burner.
