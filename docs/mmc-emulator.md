# VirtualBurn — SCSI/MMC emulator (Phase 3)

Phase 3 is a user-mode, transport-agnostic MMC optical-recorder
emulator in Rust. It answers CDBs the way recorder firmware would,
over the Phase 2 virtual-disc backend. It does **not** make a drive
appear in Windows — that needs the Phase 4 StorPort driver forwarding
CDBs to a service hosting this emulator — and no real burning
application (Explorer/ImgBurn/Nero) has talked to it yet; that is
Phase 5. What Phase 3 proves is that the command surface, sense
fidelity, media lifecycle, and burn data path are spec-shaped and
testable on any OS.

Implemented from MMC/SPC specification knowledge and public
documentation (T10 MMC/SPC family; OSDev ATAPI/MMC tables). No code
was copied from GPL/LGPL projects (libburn, cdrtools, WinCDEmu);
those are behaviour references only. Licence: CC0 1.0 Universal.

## Architecture

```text
crates/scsi-emulator/   transport-agnostic dispatch core (zero deps)
  Sense / Status / Response   fixed-format sense data, named sense codes
  Cdb                         bounds-checked CDB field accessors
  UnitAttentionQueue          SPC unit-attention queue + opcode exemptions
  opcode_name                 trace-log command names
crates/mmc-emulator/    the recorder
  MmcDrive::execute(cdb, data_out) -> Response   never panics on any input
  lifecycle API: insert_blank / insert_existing / insert_image /
                 eject / load / snapshot
  trace_line(cdb, data_out_len, response)        human-readable trace
crates/virtual-drive/   sector backend: track/session model, reserve,
                        close track/session, appendable state,
                        overwrite protection, read-only image insertion,
                        metadata sidecar v2 (reads v1)
crates/virtualburn-core/ media types, MMC profile codes, disc states
                         (no media / blank / writing / appendable /
                         finalized / ejected)
```

The future Phase 4 service owns an `MmcDrive`, forwards CDBs from the
kernel shim, and exposes insert/eject to the desktop app. The
emulator itself has no Windows dependency.

Demo / trace format:

```sh
cargo run -p virtualburn-cli -- emulate --output disc.vb --sectors 40
cargo run -p virtualburn-cli -- emulate --output disc.vb --image file.iso
```

prints one trace line per CDB, e.g.
`WRITE (10) [2A 00 00 00 00 00 00 00 10 00] data_out=32768 -> GOOD`
or `TEST UNIT READY [00 00 00 00 00 00] data_out=0 -> CHECK CONDITION sense 02/3A/00`.
This is the opt-in trace format Phase 5 bug reports will attach.

## Media model

Single-session, single-data-track discs. States: no media → blank →
writing → appendable (session closed, disc open) → finalized, plus
ejected. Writes are sequential at the next writable address only.
Multisession append, audio/mixed-mode, and packet writing are Phase 6
and are rejected with sense, never silently mishandled.

| Media | MMC profile | Erasable | Notes |
|---|---|---|---|
| CD-R | `0009h` | no | |
| CD-RW | `000Ah` | yes | erase via lifecycle/backend; `BLANK` CDB is Phase 6 |
| DVD-R | `0011h` | no | sequential recording profile |
| DVD-RW | `0014h` | yes | sequential recording profile (not restricted overwrite `0013h`) |
| DVD+RW | `001Ah` | yes | format-required media; `FORMAT UNIT` is Phase 6 |
| DVD+R | `001Bh` | no | |

Capacities are the Phase 1 presets (CD 650 = 333,000 sectors,
CD 700 = 360,000, DVD-R SL = 2,298,496, DVD+R SL = 2,295,104) or a
validated custom capacity. Lead-in/lead-out/border overhead is not
modelled: the full preset capacity is user-writable, and an
appendable disc's invisible track starts at the written extent.
Real-client tolerance of that simplification is a Phase 5 question.

An existing image file can be inserted as finalized read-only media
(`insert_image`); no metadata sidecar is read or written next to the
user's image. A sidecar disc (`insert_existing`) restores its exact
state, including a burn aborted mid-write (state stays `writing`,
written extent inspectable, burn resumable — never silently
finalized).

## Command matrix

Implemented (data-in layouts per MMC; allocation-length truncation
honoured everywhere):

| Opcode | Command | Notes |
|---|---|---|
| `00h` | TEST UNIT READY | medium-not-present sense when empty |
| `03h` | REQUEST SENSE | fixed-format 18 bytes; reports/clears UA or last sense |
| `12h` | INQUIRY | type `05h`, removable; EVPD pages `00h/80h/83h` |
| `15h`/`55h` | MODE SELECT (6)/(10) | write-parameters page validated + stored; other pages echo-only |
| `1Ah`/`5Ah` | MODE SENSE (6)/(10) | pages `01h`, `05h`, `1Ah`, `2Ah`, `3Fh`; PC current/changeable/default/saved |
| `1Bh` | START STOP UNIT | load/eject; power-condition bits accepted as no-op |
| `1Eh` | PREVENT/ALLOW MEDIUM REMOVAL | tray lock persists across media changes |
| `23h` | READ FORMAT CAPACITIES | unformatted/formatted/no-media descriptors |
| `25h` | READ CAPACITY (10) | full capacity blank/writing, written extent appendable/finalized |
| `28h`/`A8h` | READ (10)/(12) | readable extent = written sectors |
| `2Ah`/`AAh` | WRITE (10)/(12) | sequential at next writable address only; no partial writes |
| `2Bh` | SEEK (10) | bounds-checked |
| `2Fh` | VERIFY (10) | optional byte-compare (BYTCHK) |
| `35h` | SYNCHRONIZE CACHE (10) | synchronous backend flush + metadata persist |
| `43h` | READ TOC/PMA/ATIP | formats `0` (TOC) and `1` (session info), LBA and MSF |
| `46h` | GET CONFIGURATION | RT 0/1/2; see feature list below |
| `4Ah` | GET EVENT STATUS NOTIFICATION | media class, polled; new-media/removal events consumed once |
| `51h` | READ DISC INFORMATION | standard data type; empty/incomplete/complete, erasable bit, sessions/tracks |
| `52h` | READ TRACK INFORMATION | by LBA/track/session; NWA, free blocks, track size, blank/complete |
| `53h` | RESERVE TRACK | total track size reservation; must precede writing |
| `54h` | SEND OPC INFORMATION | accepted no-op (virtual laser needs no calibration) |
| `5Bh` | CLOSE TRACK/SESSION | close track / close session (appendable) / finalize functions |
| `5Ch` | READ BUFFER CAPACITY | 2 MiB buffer reported |
| `ACh` | GET PERFORMANCE | type 0 write-performance descriptor from stored speed |
| `ADh` | READ DISC STRUCTURE | DVD format `00h` physical format info (fields plausible, unverified against hardware) |
| `B6h` | SET STREAMING | stored; speed derived from write size/time |
| `BBh` | SET CD SPEED | stored, clamped per media family when reported |

Accepted as no-op success: SEND OPC INFORMATION, START STOP UNIT
spin up/down and power conditions, zero-block READ/WRITE/VERIFY,
MODE SELECT with parameter length 0.

Cleanly rejected with `CHECK CONDITION` (Phase 6 / out of scope):
`BLANK` (`A1h`), `FORMAT UNIT` (`04h`), `SEND CUE SHEET` (`5Dh`),
`READ CD` (`BEh`) — all `05/20/00` invalid command operation code.
Also rejected with invalid-field sense: READ TOC formats 2/3/4
(full TOC/PMA/ATIP), READ DISC STRUCTURE formats other than DVD
`00h`, GET PERFORMANCE types other than 0, unknown mode pages,
unknown INQUIRY VPD pages, GET CONFIGURATION RT=3, asynchronous
(non-polled) event notification. Unknown opcodes get `05/20/00`;
short/malformed CDBs for known opcodes get `05/24/00`. Random-CDB
fuzzing (10,000 cases in the harness; blank disc, 0–16-byte CDBs,
tiny payloads) never panics. A single READ/WRITE/VERIFY transfer is
capped at 32,768 sectors (64 MiB); larger requests get `05/24/00`
instead of forcing a huge allocation.

Commands that succeed with no media loaded: INQUIRY, REQUEST SENSE,
GET CONFIGURATION (current profile `0000h`), GET EVENT STATUS
NOTIFICATION, READ FORMAT CAPACITIES (no-media descriptor),
MODE SENSE, MODE SELECT, PREVENT/ALLOW, START STOP UNIT,
READ BUFFER CAPACITY, GET PERFORMANCE, SET CD SPEED, SET STREAMING.
Media commands return `02/3A/00` medium not present. Phase 6 opcodes
return invalid-command regardless of media.

## GET CONFIGURATION features advertised

Only what is implemented — no sector-erasable (`0022h`), formattable
(`0023h`), restricted-overwrite (`0026h`), CD mastering (`002Eh`),
MultiRead (`001Dh`), or CD Read (`001Eh`) claims: the last two
normatively require READ CD, which is Phase 6. Media-dependent
features carry the persistent bit clear, per MMC.

| Feature | Name | Current when |
|---|---|---|
| `0000h` | Profile List | always (profiles `0008/0009/000A/0010/0011/0014/001A/001B`) |
| `0001h` | Core | always |
| `0002h` | Morphing | always |
| `0003h` | Removable Medium | always (tray, load/eject) |
| `0004h` | Write Protect | never current (current means the host may change persistent write-protect state, which we do not support) |
| `0010h` | Random Readable | media present (2048-byte blocks) |
| `001Fh` | DVD Read | DVD media present |
| `0021h` | Incremental Streaming Writable | blank/writing media loaded (version 1, BUF set) |
| `002Ah` | DVD+RW | DVD+RW loaded |
| `002Bh` | DVD+R | DVD+R loaded |
| `002Dh` | CD Track at Once | writable CD media loaded |
| `002Fh` | DVD-R/-RW Write | DVD-R/RW loaded (version 1; BLANK pairing is Phase 6) |
| `0107h` | Real Time Streaming | always (version 3, SCS bit only) |

INQUIRY identity (constants in `crates/mmc-emulator/src/lib.rs`,
Fred may rule otherwise before merge): vendor `VIRTBURN`, product
`VirtualBurn RW`, revision `1.00`. The VPD page `83h` designator is
the constant `VIRTBURN`, not a registered NAA.

## Sense codes

Clients branch on these; each is a distinct typed result.

| Sense | Meaning | Raised when |
|---|---|---|
| `02/3A/00` | Medium not present | media command with empty drive |
| `02/3A/02` | Medium not present — tray open | TEST UNIT READY with an ejected disc in the slot |
| `03/11/00` | Unrecovered read error | backend I/O failure |
| `0E/1D/00` | Miscompare during verify | VERIFY (BYTCHK) byte mismatch |
| `05/20/00` | Invalid command operation code | unknown opcode; Phase 6 opcodes |
| `05/21/00` | Logical block address out of range | READ/WRITE/SEEK/VERIFY beyond extent; WRITE past capacity/reservation |
| `05/21/02` | Invalid address for write | non-sequential WRITE (not at next writable address) |
| `05/24/00` | Invalid field in CDB | short CDB; bad format/page/function fields |
| `05/26/00` | Invalid field in parameter list | truncated/mismatched MODE SELECT or SET STREAMING list; WRITE data length mismatch |
| `05/26/02` | Parameter value invalid | MODE SELECT write type / multi-session / track mode / session format values we don't model |
| `05/2C/00` | Command sequence error | write to appendable (multisession) or closed track; illegal CLOSE/RESERVE state |
| `05/53/02` | Medium removal prevented | eject while tray locked |
| `06/28/00` | Not ready to ready change, medium may have changed | unit attention after insert/eject/load |
| `07/27/00` | Write protected | WRITE to finalized or read-only image |

Unit attention follows SPC: queued on every media change, reported
as CHECK CONDITION on the next command except INQUIRY, REQUEST
SENSE, and REPORT LUNS, which never consume it. There is no
power-on unit attention and no mode-parameters-changed UA (single
initiator model).

Judgement calls worth knowing (Phase 5 may revise them against real
clients): write-past-capacity uses `05/21/00`; appendable-disc WRITE
uses `05/2C/00`; READ extent is
the written extent (unwritten sectors are not readable zeros);
zero-block WRITE is a good no-op even on finalized media; CLOSE on
finalized media is a sequence error, not idempotent; READ CAPACITY
on blank media reports full capacity; reported speeds are CD 48×
(8467 kB/s) and DVD 16× (22160 kB/s) maxima with a 2 MiB buffer —
plausible constants, not measurements.

## Lifecycle API

```rust
let mut drive = MmcDrive::new();
drive.insert_blank(backing_path, media_definition)?; // creates backend disc
drive.insert_existing(backing_path)?;                // sidecar disc, any state
drive.insert_image(iso_path, MediaType::CdR)?;       // finalized, read-only
let response = drive.execute(&cdb, &data_out);
drive.eject()?;   // fails if removal prevented; disc stays loadable
drive.load()?;    // re-insert ejected disc
let snapshot = drive.snapshot();
```

Inserting discards any ejected disc. Eject syncs the backend and
keeps the sidecar in the disc's true state, so dropping the drive
and re-inserting the backing file restores a mid-burn disc exactly.

## Testing

- `crates/scsi-emulator`: 18 unit tests (sense bytes, CDB helpers,
  truncation, UA exemptions, opcode names).
- `crates/mmc-emulator/tests/harness.rs`: 12 scripted CDB scenarios —
  no-media probing; blank CD-R full burn → finalize → byte-identical
  read-back; DVD+R burn; eject/insert UA + events + tray lock;
  write past capacity/reservation with no partial write; aborted
  burn resume; appendable session handling; 10,000 random CDBs
  never panic; allocation truncation; read-only image insertion;
  mode pages/speeds/VERIFY/SEEK/MSF TOC; reviewer byte-layout
  regressions (page `2Ah` bits, feature payloads, disc-info
  offsets, reserve-after-write, transfer cap, aborted burn without
  sync).
- `crates/mmc-emulator/tests/e2e_iso_burn.rs`: ISO generated by
  iso-engine, burned sector-by-sector through the emulator,
  finalized, read back byte-identical.
- External proof (manual, 23 Dec 2026): the same flow via the CLI
  (`create` then `emulate --image`) produced a backing file whose
  written extent equals the source ISO byte-for-byte; the independent
  pycdlib reader listed both ISO 9660 and Joliet trees and extracted
  4 files via Joliet (including `Résumé — final version (2026).txt`
  and a 200 KiB blob) plus 1 via ISO 9660, all byte-identical.
  Automating the pycdlib check in CI is still to do.
- Backend: core 12 + virtual-drive 12 tests, including
  reopen-after-abort and appendable persistence.

## Known gaps

- Multisession append, audio/mixed-mode, packet writing: Phase 6.
- `BLANK` / `FORMAT UNIT` (rewritable erase/format through CDBs):
  Phase 6. Until then rewritable media can be erased only through
  the backend/lifecycle layer, not by a burning app.
- READ TOC full/PMA/ATIP formats, READ DISC STRUCTURE beyond DVD
  format `00h`: rejected cleanly.
- Lead-in/lead-out/border capacity accounting not modelled. READ
  DISC INFORMATION lead-in/lead-out MSF fields are CD-oriented
  (finalized discs report `FFh`); DVD discs report zeros there —
  the later-MMC DVD+R LBA form is unverified.
- DVD+RW is format-required media, yet the model accepts sequential
  writes without a FORMAT UNIT (rejected until Phase 6); a real
  client may insist on formatting first.
- On appendable/closed-track discs the invisible track is reported
  in track information while WRITE to it sequence-errors until
  multisession (Phase 6) exists.
- Mode page `2Ah` uses the legacy MMC-2 length (`1Ch`); the longer
  MMC-3+ form is not emitted.
- Durability: backend metadata is persisted after every write (and
  the sidecar temp file fsynced before its atomic rename), so an
  aborted burn reopens in `Writing` with its high-water mark intact
  and resumable — never silently finalized or blank. Sector data
  itself is only guaranteed durable after SYNCHRONIZE CACHE.
- No real client has tested this: Explorer/IMAPI/ImgBurn/Nero
  quirks, Windows driver, and mounting a burned image on Windows
  are Phase 4/5 and unverified.
