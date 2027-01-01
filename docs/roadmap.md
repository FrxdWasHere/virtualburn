# VirtualBurn — Roadmap

Phases 2–6 mapped to concrete next steps. Phase 1 (disc-image engine:
ISO 9660 + Joliet writer, sector-level backend, CLI, desktop shell
creating ISOs directly) is specified in `docs/SPEC.md`. Driver research
behind Phase 4 is in `docs/driver-architecture.md`.

No dates or ETAs: this is a student project, phases advance when their
exit criteria are met and Fred rules on the open questions listed.
Licence is ruled: **CC0 1.0 Universal** (`CC0-1.0`), public repo
<https://github.com/FrxdWasHere/virtualburn>. Driver-signing budget
remains unruled and gates public driver distribution only (Phase 4).

---

## Phase 2 — Virtual disc backend hardening

**Status (1 Jan 2027):** implemented as part of Phase 3 and merged
with it (PR #1, merge commit `f7d73fb`, 1 Jan 2027)
(track/session model, appendable state, reserve/close, overwrite
protection, read-only image insertion, sidecar v2).
Lead-in/lead-out accounting is simplified (full preset capacity is
user-writable) and the MDF/MDS backend trait is still Phase 6 shape
work, not built.

**Goal:** turn the Phase 1 sector backend into a faithful model of a
blank/appendable/finalised disc that the MMC emulator (Phase 3) can sit
on without redesign.

**Deliverables:**

- Disc state machine: no media → blank → open session/track →
  appendable (session closed, disc open) → finalised; illegal
  transitions rejected with typed errors the emulator can map to SCSI
  sense codes.
- Track/session model: track start addresses, next writable address,
  free blocks, lead-in/lead-out accounting per media type (CD vs DVD±
  differences in where capacity is consumed).
- Sector I/O with durability semantics: writes buffered explicitly,
  flush = data durable in the image file; crash/cancel leaves the
  backend in a defined, inspectable state (never silently finalised).
- Image backends: ISO file backend now; trait/interface shaped so
  MDF/MDS (Phase 6) plugs in without touching the emulator.
- Media catalogue: CD-R/RW 650/700, DVD±R/RW SL with the capacities in
  `SPEC.md` §3, plus per-media properties (erasable, format-required,
  profile codes) the emulator will report.
- Property/round-trip tests: random write patterns within capacity,
  state-machine transition fuzzing, capacity boundary tests.

**Exit criteria:** emulator-facing API frozen enough that Phase 3 needs
no backend changes for the data-disc command set; tests above green in
CI; a scripted "burn" through the backend API alone produces a
mountable ISO.

**Risks/dependencies:** modelling DVD+R vs DVD-R differences wrong
(border/lead-out handling) and baking it in; over-engineering for
Phase 6 formats before they're needed. Depends on Phase 1 acceptance.

**Fred must rule on:** nothing blocking. (Optional: whether backend
should support multiple simultaneous discs now or later — default:
design for it, expose one.)

## Phase 3 — SCSI/MMC emulator (user mode, no driver)

**Status (1 Jan 2027):** merged (PR #1, merge commit `f7d73fb`,
1 Jan 2027). Command matrix, sense table, feature list, and
known gaps: [mmc-emulator.md](mmc-emulator.md). Harness scenarios
and the ISO-through-emulator pycdlib proof pass; real-client quirks
remain Phase 5 by design.

**Goal:** a Rust crate that answers MMC commands exactly like recorder
firmware, over the Phase 2 backend, fully testable without Windows or a
driver. Command surface and rationale:
`driver-architecture.md` §9.

**Deliverables:**

- CDB dispatch for the data-disc set: `TEST UNIT READY`,
  `REQUEST SENSE`, `INQUIRY`, `GET CONFIGURATION`,
  `GET EVENT STATUS NOTIFICATION`, `MODE SENSE/SELECT (10)`,
  `READ CAPACITY`, `READ FORMAT CAPACITIES`, `READ DISC INFORMATION`,
  `READ TRACK INFORMATION`, `READ TOC/PMA/ATIP`,
  `READ DISC STRUCTURE`, `RESERVE TRACK`, `WRITE (10)`,
  `SYNCHRONIZE CACHE`, `SEND OPC INFORMATION`, `CLOSE TRACK/SESSION`,
  `READ (10)`, `VERIFY (10)`, `PREVENT/ALLOW MEDIUM REMOVAL`,
  `START STOP UNIT`, `READ BUFFER CAPACITY`, `GET PERFORMANCE`,
  `SET CD SPEED`/`SET STREAMING` (plausible no-ops), plus clean
  `CHECK CONDITION` rejection (correct sense) for everything else,
  including `BLANK`/`FORMAT UNIT` until Phase 6.
- Sense-code fidelity: medium-not-present, incompatible medium,
  invalid field in CDB, etc., as distinct typed results — clients
  branch on these.
- Feature/profile reporting per media type so IMAPI-class clients
  recognise a recorder with blank CD-R / DVD+R / etc. loaded.
- **Test harness:** scripted CDB sequences with expected
  status/sense/data assertions, runnable in CI on any OS. Scenarios at
  minimum: blank CD-R full burn → finalise → read back; blank DVD+R
  burn; eject/insert media-change events; write past capacity rejected;
  burn aborted mid-write leaves defined state; second session attempt
  on finalised disc rejected.
- Trace logging (opt-in): human-readable CDB/response log format that
  Phase 5 bug reports can attach.

**Exit criteria:** harness scenarios green; a simulated Explorer/IMAPI
burn sequence (hand-written from the MMC spec) completes and yields a
mountable ISO; unknown/unsupported commands fail with correct sense,
never panic.

**Risks/dependencies:** MMC spec detail is deep and some client
expectations are undocumented — Phase 3 gets spec-correct, Phase 5
finds client quirks; don't gold-plate before real clients test it.
Depends on Phase 2 exit.

**Fred must rule on:** vendor/product identification strings the drive
reports in `INQUIRY` — cosmetic but visible in every burning app.
Still pending: the merged emulator reports `VIRTBURN` /
`VirtualBurn RW` / `1.00`, carried forward unchanged into Phase 4;
that is not yet a ruled, final identity, and no replacement is
invented here.

## Phase 4 — Windows driver integration

**Status (1 Jan 2027):** in progress on a pull request, **not
merged** — Fred merges. Phase 3 is merged (PR #1, `f7d73fb`,
1 Jan 2027); Phase 4 builds on it, but no virtual drive exists for
users until the Phase 4 PR merges and a driver is actually
installed. Architecture, VM/test-signing development loop with
honest security warnings, signing gate, INQUIRY-identity status,
exit criteria, and the unverified list:
[phase4-windows-driver.md](phase4-windows-driver.md).

**Goal:** the virtual recorder actually appears in Windows. Per
`driver-architecture.md`: thin StorPort virtual miniport (kernel, C)
forwarding CDBs via `IOCTL_MINIPORT_PROCESS_SERVICE_IRP` inverted calls
to a user-mode Rust emulator service; Tauri app controls media
insert/eject through the service.

**Deliverables:**

- Emulator service: owns Phase 3 emulator + backend; IOCTL channel to
  driver; local-pipe control channel to the app; install/start/stop,
  crash recovery (pending commands failed with sense, image left in
  defined state), opt-in trace logging.
- Kernel shim: root-enumerated StorPort virtual miniport, one optical
  LUN (CD-ROM type, removable), SRB handling with strict CDB/buffer
  validation and no disc logic in kernel; INF + driver package;
  test-signed builds for development.
- Dev loop: VM-based kernel debugging setup documented (WinDbg,
  test-signing in the VM only, Driver Verifier runs); reproducible
  driver build from the repo. Test-signing warnings are stated
  honestly: test mode lets any test-signed kernel code load,
  Secure Boot may need disabling first (BitLocker recovery key at
  hand), HVCI behaviour is unverified — see
  [phase4-windows-driver.md](phase4-windows-driver.md).
- App integration: insert/eject blank media, choose media type/output
  image, show real burn progress/state from the service. Drive appears
  only when the driver is actually installed and presenting it — no
  fake drive, ever.
- Honest install docs: what test-signing means, why the public build
  may require it until signing is ruled/funded, Secure Boot/HVCI
  implications (see `driver-architecture.md` §7). Never instruct
  ordinary users to weaken security without saying exactly what changes.

**Exit criteria:** on a Windows 10 and a Windows 11 test machine/VM:
drive letter appears, `cdrom.sys` claims the device, IMAPI enumerates
it as a recorder, Explorer "mastered" burn of a folder to virtual CD-R
and DVD+R completes, resulting ISO mounts and verifies; eject/insert
cycles work; service kill mid-burn fails cleanly (no BSOD, no corrupt
image presented as good). Full checklist in
[phase4-windows-driver.md](phase4-windows-driver.md). None of these
are verified yet: driver load/`cdrom.sys` claim, IMAPI enumeration,
Explorer burns through the driver, service-crash behaviour,
PnP/power edges, Secure Boot/HVCI behaviour, IOCTL throughput,
Windows 10 vs 11 differences, and the signing route in practice all
remain unverified (full list in the Phase 4 doc). Meeting the exit
criteria in a test-signed VM does not clear the signing gate for
public distribution.

**Risks/dependencies:** kernel bugs = BSOD (mitigated by thin shim +
VM debugging); signing gate for distribution (EV cert + registered
organisation, hundreds of USD/year — `driver-architecture.md` §7);
HVCI/Secure Boot friction with test-signed builds; Windows version
differences. Depends on Phase 3 exit.

**Fred must rule on:**

- **Signing budget / organisation** — the big one, still unruled.
  Both Microsoft signing paths require an EV certificate issued to a
  registered organisation (individuals cannot obtain EV). Options:
  register an organisation + buy EV and attestation-sign; find a
  sponsoring organisation; or keep the driver
  test-signed/developer-only while the ISO engine is the public
  product. Development/VM use does not wait on this; public driver
  distribution does.
- **INQUIRY identity** — keep `VIRTBURN` / `VirtualBurn RW` / `1.00`
  or rule replacements; still pending (see Phase 3 note above).
- Kernel shim language: C (recommended) vs experimental Rust
  (`windows-drivers-rs` has no StorPort story and is not
  production-ready — `driver-architecture.md` §6).
- Service model: always-on Windows service vs helper started by the app.
- x64-only vs also ARM64 (separate signed build).
- One virtual drive vs multiple.

## Phase 5 — Third-party compatibility

**Goal:** Explorer, ImgBurn, and Nero each burn successfully to the
virtual drive across the supported media, with quirks found by testing
— not assumed from the spec.

**Deliverables:**

- Test matrix, run and recorded per release: {Explorer mastered burn,
  Explorer live-file-system (expected to need UDF — record actual
  behaviour), IMAPI scripted burn, ImgBurn, Nero} × {CD-R, CD-RW*,
  DVD-R, DVD+R, DVD+RW*} × {Windows 10, Windows 11} (*rewritable rows
  complete in Phase 6; until then record how clients behave when
  erase/format is rejected). Each cell: burn completes, image mounts,
  files verify byte-identical, finalise/eject behaviour sane.
- CDB trace capture per failing cell → emulator fixes with harness
  regression scenarios added for each quirk found (Phase 3 harness
  grows from real client behaviour).
- Client-behaviour notes in docs: known quirks, unsupported modes
  (e.g. live file system pre-UDF), and workarounds, stated plainly.
- Soak/edge tests: near-capacity burns, many small files, single large
  file, unicode names, cancel mid-burn from each client, media swap
  between burns.

**Exit criteria:** matrix green for Explorer (mastered), IMAPI, and
ImgBurn on CD-R/DVD±R on both Windows versions; Nero green or its
blockers documented with traces; no known BSOD/hang in the matrix.

**Risks/dependencies:** undocumented client expectations (sense codes,
feature pages, timing); Nero/ImgBurn version differences; each fix
risks breaking another client — harness regressions are the guard.
Depends on Phase 4 exit. Nero/ImgBurn are third-party installs Fred
must have access to for testing (free/trial availability to confirm at
the time — **unverified** here).

**Fred must rule on:** which client versions are "supported" targets;
whether Nero compatibility is a release blocker or best-effort.

## Phase 6 — Advanced: MDF/MDS, multisession, rewritable, audio

**Goal:** everything ISO/single-session/write-once can't express.
Order within the phase is Fred's call; suggested order below is by
dependency, not importance.

**Deliverables (suggested order):**

1. **Rewritable semantics:** `BLANK` (CD-RW/DVD-RW erase),
   `FORMAT UNIT` (DVD+RW/DVD-RW formatting incl. background-format
   states), overwrite behaviour for formatted media; Phase 5 matrix
   rewritable rows completed.
2. **Multisession:** append sessions to CD-R/DVD±R, session/track
   structures in `READ TOC`/`READ DISC INFORMATION` across sessions,
   import-previous-session behaviour in clients; image format must
   preserve session structure (see MDF/MDS).
3. **MDF/MDS output:** writer (and reader for re-inserting an existing
   image as appendable media) representing multiple tracks/sessions,
   non-2048 sector sizes, subchannel placeholders as applicable.
   Needed before audio/mixed-mode can be saved faithfully — ISO
   cannot (SPEC §5).
4. **UDF:** writer for Phase 1-style generation and, more importantly,
   whatever the emulator must support for Explorer live-file-system
   burns to land correctly (the client writes UDF structures via
   `WRITE`; our job is media/format reporting that lets it, plus
   formatted-rewritable support from step 1). Placement note: UDF was
   deferred from Phase 1; it lands here unless Fred pulls it earlier —
   the trigger to pull it earlier would be Explorer live-file-system
   being judged essential in Phase 5.
5. **Audio / mixed-mode:** `SEND CUE SHEET` disc-at-once, audio track
   writes (2,352-byte sectors), mixed-mode layouts, saved as MDF/MDS
   (or CUE/BIN if Fred prefers — ruling needed); read-back/`READ CD`
   behaviour for verification.

**Exit criteria (per step):** each step ships with harness scenarios +
Phase 5 matrix rows for the affected clients/media; images produced
mount/play in at least one independent tool; unsupported combinations
fail with clear errors/sense, not corrupt images.

**Risks/dependencies:** format-spec depth (MDF/MDS is a proprietary
format documented mainly by reverse engineering — **unverified** how
complete public documentation is; budget research time and expect
interoperability quirks); audio timing/subchannel expectations;
scope. Depends on Phase 5 baseline.

**Fred must rule on:** order of steps; CUE/BIN vs MDF/MDS-only for
audio; whether UDF generation (Phase 1-style) matters or only
burn-target support; dual-layer/Blu-ray remain out unless explicitly
ruled in.

---

## Cross-phase notes

- **UDF placement:** deferred from Phase 1, currently Phase 6 step 4,
  pull-forward trigger = Explorer live-file-system judged essential.
- **Signing:** unruled (EV certificate + registered organisation
  gate); blocks only public distribution of the Phase 4 driver, not
  development or Phases 1–3/5–6 work.
- **INQUIRY identity:** `VIRTBURN` / `VirtualBurn RW` / `1.00` as
  merged in Phase 3, still pending Fred's ruling; not a final name.
- **Phase status (1 Jan 2027):** Phase 3 merged (PR #1, `f7d73fb`);
  Phase 4 in progress on an unmerged PR.
- **Licence hygiene:** CC0 throughout; GPL/LGPL projects (WinCDEmu,
  WinSpd, Dokan, CDEmu) are architecture references only — no code
  copied in (`driver-architecture.md` §5).
- **No fake drive, real progress, atomic output** apply in every phase
  (SPEC §7).
