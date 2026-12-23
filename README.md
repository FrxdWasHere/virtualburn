# VirtualBurn

**Your virtual optical drive. No physical disc required.**

VirtualBurn is a Rust-first Windows desktop application that will emulate a
writable CD/DVD optical drive, so familiar tools — Windows Explorer, ImgBurn,
Nero — can "burn" to virtual blank media and save the result as a disc image
instead of a physical disc.

> **Phase 1 status:** the disc-image engine works today; the virtual drive
> does not exist yet. This build creates ISO images directly from files you
> add. The virtual optical drive and Windows driver arrive in Phase 4.
> Nothing in this release pretends to be a drive.

## What works today (Phase 1)

- **ISO 9660 + Joliet image writer** (`crates/iso-engine`): nested
  directories, empty files/directories, long and Unicode filenames (Joliet
  UCS-2BE; ISO 8.3 mangling with collision handling), both-endian fields,
  LE+BE path tables for both trees, sector-aligned (2048-byte) layout,
  streaming file data (whole files are never loaded into RAM), real progress
  reporting, and atomic output (temp file in the destination directory,
  renamed on success, cleaned up on failure).
- **Media model** (`crates/virtualburn-core`): CD-R, CD-RW, DVD-R, DVD+R,
  DVD-RW, DVD+RW with exact capacity presets (CD 650 = 333,000 sectors,
  CD 700 = 360,000, DVD-R SL = 2,298,496, DVD+R SL = 2,295,104), write-once
  vs rewritable distinction, capacity enforcement, and a disc state machine
  (no media / blank / writing / finalized / ejected; erase only for
  rewritable media).
- **Sector-level virtual disc backend** (`crates/virtual-drive`):
  capacity-sized backing file (sparse where the filesystem creates holes
  automatically; NTFS sparse attribute not set yet), LBA sector
  read/write within capacity, sync, finalized =
  write-protected, blank/erase semantics per media type, persisted metadata
  sidecar. This is the seam the future SCSI/MMC emulator will sit on.
- **CLI** (`apps/cli`): create or estimate an ISO from a folder without the
  GUI, with progress on stderr.
- **Desktop shell** (`apps/desktop`): Tauri 2 + React + TypeScript +
  Tailwind + shadcn-style components. Media picker with real capacities,
  file/folder adding, live capacity meter from the real backend estimate,
  output picker, and Create ISO with real progress events from Rust.

Generated images are covered by structural unit/integration tests, and a
sample image was validated manually against an independent reader
(pycdlib) listing both the ISO 9660 and Joliet trees and extracting files
byte-for-byte. Automating that independent check is still to do.

## What does not exist yet

- No virtual optical drive, no Windows driver, no Explorer/ImgBurn/Nero
  integration (Phases 3–5).
- No UDF filesystem (deferred; ISO 9660 + Joliet only).
- No MDF/MDS output, multisession, audio CD, or mixed-mode support
  (Phase 6). Note ISO cannot represent audio/mixed-mode/raw layouts.
- Files larger than 4 GiB − 1 are rejected (multi-extent support is later).
- More than 65,535 directories are rejected (16-bit path-table parent
  index); very deep trees / very long Joliet paths may exceed what some
  Windows mounters accept — no depth limit is enforced yet.

See [docs/SPEC.md](docs/SPEC.md) for the condensed spec and Phase 1
acceptance criteria, [docs/roadmap.md](docs/roadmap.md) for phases 2–6, and
[docs/driver-architecture.md](docs/driver-architecture.md) for the researched
Windows driver plan (StorPort virtual miniport, signing reality, risks).

## Build and run

Prerequisites: Rust (stable), Node 20+ for the desktop shell.

### Core crates + CLI (Windows, Linux, macOS)

```sh
cargo test --workspace
cargo run -p virtualburn-cli -- presets
cargo run -p virtualburn-cli -- create --input ./some-folder --output disc.iso --media cd-r --preset cd-700 --label "My Disc"
cargo run -p virtualburn-cli -- estimate --input ./some-folder --media dvd+r
```

### Desktop shell

```sh
cd apps/desktop
npm install
npm run build        # typecheck + frontend build
npm run tauri dev    # run the desktop app (needs Tauri system prerequisites)
npm run tauri build  # package the desktop app
```

On Windows, Tauri needs the Microsoft C++ Build Tools and WebView2 (see the
[Tauri prerequisites](https://tauri.app/start/prerequisites/)). On Linux,
building the shell additionally needs WebKitGTK development packages; the
core crates, CLI, and frontend build do not.

CI (`.github/workflows/ci.yml`) runs the Rust workspace tests and frontend
build on Linux, and the Rust tests plus an unsigned, unbundled Tauri build on
Windows, uploaded as an artifact. CI produces no signed installer yet
(a local `npm run tauri build` can produce an unsigned NSIS installer).

## Repository layout

```text
crates/
  virtualburn-core/   media types, capacities, disc state machine, errors
  iso-engine/         ISO 9660 + Joliet writer (UDF deferred)
  virtual-drive/      sector-level virtual disc backend
apps/
  cli/                virtualburn command-line tool
  desktop/            Tauri 2 + React desktop shell
docs/                 SPEC, roadmap, driver architecture
```

Crates for later phases (SCSI/MMC emulator, UDF/MDF engines, Windows driver)
will be added when those phases start — there are no stub crates.

## Licence

VirtualBurn is dedicated to the public domain under
[CC0 1.0 Universal](https://creativecommons.org/publicdomain/zero/1.0/).
See [LICENSE](LICENSE) for the full legal text.
