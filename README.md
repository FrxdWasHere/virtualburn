# VirtualBurn

**Your virtual optical drive. No physical disc required.**

VirtualBurn is a Rust-first Windows desktop application that will emulate a
writable CD/DVD optical drive, so familiar tools — Windows Explorer, ImgBurn,
Nero — can "burn" to virtual blank media and save the result as a disc image
instead of a physical disc.

> **Status:** Phase 1 (disc-image engine) and Phase 3 (the SCSI/MMC
> emulator) are on `main` — Phase 3 merged 1 Jan 2027 (PR #1, merge
> commit `f7d73fb`); see [docs/mmc-emulator.md](docs/mmc-emulator.md).
> Phase 4 (Windows driver integration) is in progress on a pull
> request and is **not merged**; see
> [docs/phase4-windows-driver.md](docs/phase4-windows-driver.md).
> The virtual drive still does not exist for users: no merged Windows
> driver, no drive letter, no Explorer/ImgBurn/Nero integration until
> Phase 4 lands and a driver is actually installed (Phase 5 is
> third-party compatibility). Nothing here pretends to be a drive.

## What works today (Phases 1 and 3 on main)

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
  read/write within capacity, track/session model with reserve,
  close-track/session and appendable state, overwrite protection on
  write-once media, read-only insertion of existing images, sync,
  finalized = write-protected, blank/erase semantics per media type,
  persisted metadata sidecar (v2, reads v1).
- **SCSI/MMC emulator** (`crates/scsi-emulator` + `crates/mmc-emulator`,
  Phase 3, merged): transport-agnostic CDB dispatch answering like recorder
  firmware — INQUIRY, GET CONFIGURATION profiles/features, disc/track
  information, sequential WRITE (10)/(12), CLOSE TRACK/SESSION,
  unit attention, media events, sense-code fidelity — over the sector
  backend, with a scripted CDB test harness. User-mode only; no driver
  presents it to Windows yet. See [docs/mmc-emulator.md](docs/mmc-emulator.md).
- **CLI** (`apps/cli`): create or estimate an ISO from a folder without the
  GUI, with progress on stderr; `emulate` runs a scripted MMC burn
  session (demo sectors or `--image file.iso`) with a CDB trace.
- **Desktop shell** (`apps/desktop`): Tauri 2 + React + TypeScript +
  Tailwind + shadcn-style components. Media picker with real capacities,
  file/folder adding, live capacity meter from the real backend estimate,
  output picker, and Create ISO with real progress events from Rust.

Generated images are covered by structural unit/integration tests, and a
sample image was validated manually against an independent reader
(pycdlib) listing both the ISO 9660 and Joliet trees and extracting files
byte-for-byte. Automating that independent check is still to do.

## What does not exist yet

- No virtual optical drive or Explorer/ImgBurn/Nero integration yet.
  Phase 4 (thin StorPort virtual miniport forwarding CDBs to a
  user-mode Rust emulator service) is in progress on an unmerged PR;
  the merged Phase 3 emulator is not reachable by any burning app
  until that lands and a driver is installed. Even then, public
  driver distribution is gated on the unruled signing question
  (EV certificate + registered organisation — see
  [docs/phase4-windows-driver.md](docs/phase4-windows-driver.md));
  development builds are test-signed and belong in a VM, never as
  instructions for ordinary users to weaken their machine's security.
  The emulator's INQUIRY identity (`VIRTBURN` / `VirtualBurn RW` /
  `1.00`) is likewise still pending Fred's ruling, not a final name.
- No UDF filesystem (deferred; ISO 9660 + Joliet only).
- No MDF/MDS output, multisession, audio CD, or mixed-mode support
  (Phase 6). Note ISO cannot represent audio/mixed-mode/raw layouts.
- Files larger than 4 GiB − 1 are rejected (multi-extent support is later).
- More than 65,535 directories are rejected (16-bit path-table parent
  index); very deep trees / very long Joliet paths may exceed what some
  Windows mounters accept — no depth limit is enforced yet.

See [docs/SPEC.md](docs/SPEC.md) for the condensed spec and Phase 1
acceptance criteria, [docs/roadmap.md](docs/roadmap.md) for phases 2–6,
[docs/phase4-windows-driver.md](docs/phase4-windows-driver.md) for the
in-progress Phase 4 architecture, VM/test-signing development loop,
signing gate, exit criteria, and unverified list, and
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
cargo run -p virtualburn-cli -- emulate --output disc.vb --sectors 40
cargo run -p virtualburn-cli -- emulate --output disc.vb --image disc.iso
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
  scsi-emulator/      sense data, CDB parsing, unit attention (Phase 3)
  mmc-emulator/       MMC recorder command surface (Phase 3)
apps/
  cli/                virtualburn command-line tool
  desktop/            Tauri 2 + React desktop shell
docs/                 SPEC, roadmap, driver architecture, MMC emulator,
                      Phase 4 Windows driver
```

Crates for later phases (UDF/MDF engines, Windows driver) will be added
when those phases start — there are no stub crates.

## Licence

VirtualBurn is dedicated to the public domain under
[CC0 1.0 Universal](https://creativecommons.org/publicdomain/zero/1.0/).
See [LICENSE](LICENSE) for the full legal text.
