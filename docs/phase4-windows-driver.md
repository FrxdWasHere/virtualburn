# VirtualBurn — Phase 4: Windows driver integration

**Status (1 Jan 2027): in progress on a pull request; not merged.**
Phase 3 (the SCSI/MMC emulator) was merged on 1 Jan 2027 (PR #1,
merge commit `f7d73fb`). Phase 4 builds on that merged emulator, but
until the Phase 4 PR is merged — and, after that, until a driver is
actually installed on a given machine — there is still no virtual
drive for users: no drive letter, no Explorer/ImgBurn/Nero
integration, and nothing in the app that pretends otherwise. This
document describes the Phase 4 architecture, development loop, and
exit criteria; it is not a claim that any of the exit criteria have
been met yet. See [roadmap.md](roadmap.md) for the phase plan and
[driver-architecture.md](driver-architecture.md) for the research
behind the driver model and signing gate.

## Architecture

The split ruled by the research in `driver-architecture.md` §3:
a thin kernel shim, all disc logic in user-mode Rust.

```text
Explorer / IMAPI / ImgBurn / Nero          (user mode, unmodified)
        │  IMAPI COM, or IOCTL_SCSI_PASS_THROUGH(_DIRECT) ("SPTI")
        ▼
cdrom.sys                                  (Windows CD-ROM class driver)
        │  SRBs carrying MMC CDBs
        ▼
storport.sys + VirtualBurn miniport        (kernel: thin StorPort
        │                                   virtual miniport shim)
        │  IOCTL_MINIPORT_PROCESS_SERVICE_IRP inverted calls
        ▼
VirtualBurn emulator service               (user-mode Rust)
        │  owns MmcDrive (Phase 3, merged) + virtual-drive backend
        ▼
disc image file on disk
        ▲
        │  local-pipe control channel (insert/eject/media/output)
VirtualBurn desktop app (Tauri)
```

### Kernel shim (planned: C, minimal)

- Root-enumerated StorPort virtual miniport presenting **one**
  optical LUN: SCSI peripheral type 5 (CD-ROM), removable-media bit
  set, so `cdrom.sys` claims it like a physical recorder.
- Forwards each SCSI command (CDB plus any data-out payload) to the
  emulator service and completes the SRB with the service's status,
  sense data, and data-in payload. It contains **no disc logic**:
  no media state machine, no image-file I/O, no MMC semantics beyond
  what StorPort requires to enumerate the LUN.
- Strict validation at the kernel boundary before anything is
  forwarded or copied back: CDB length, transfer direction, buffer
  sizes, and `DataTransferLength` accounting. A malformed request
  fails with sense data; it must never fault in kernel mode. Kernel
  bugs are blue screens, so the shim stays as small and boring as
  possible (see `driver-architecture.md` §6 for why C is the
  recommended language and Rust-in-kernel is not the plan of record;
  final language ruling remains Fred's — see "Open rulings" below).
- INF + driver package for installation; test-signed builds for
  development only (see "Development loop" and "Signing gate").

### Emulator service (user-mode Rust)

- Owns the merged Phase 3 emulator (`crates/mmc-emulator` over
  `crates/virtual-drive`) and therefore the disc state and image
  file. Exactly one process owns the virtual drive.
- Talks to the driver over the inverted-call IOCTL channel: the
  service keeps several `IOCTL_MINIPORT_PROCESS_SERVICE_IRP`
  requests pending; the driver completes one per SCSI command that
  needs service, the service executes the CDB against `MmcDrive`,
  returns status/sense/data, and posts the next request.
- Talks to the desktop app over a local pipe for control only:
  insert/eject blank or existing media, choose media type and output
  image, and report real burn state/progress from the emulator —
  never simulated progress.
- Lifecycle is part of the design, not an afterthought:
  install/start/stop, and crash recovery. If the service dies
  mid-burn, pending commands must fail cleanly with sense data (not
  hang the storage stack, not blue-screen), and the image must be
  left in its true, inspectable state — a mid-burn disc reopens as
  `writing`, never silently finalised or presented as a good burn.
- Opt-in CDB trace logging in the Phase 3 trace format, so Phase 5
  compatibility bug reports can attach a trace.

### Desktop app

- Insert/eject and media/output selection go through the service;
  the app never talks to the driver directly.
- The drive is shown as present only when the driver is actually
  installed and presenting it. No fake drive, ever (SPEC §7): if the
  driver is absent, stopped, or unsigned-and-refused by Windows,
  the app says so plainly and remains an ISO creator.

## Development loop (VM + test-signing)

Driver development happens in a **virtual machine**, never by
weakening the security posture of a machine used for anything else.
Kernel debugging and test-signing both belong in the VM.

1. Build the driver package and service from the repo (WDK toolchain
   for the miniport; Cargo for the service). A reproducible driver
   build from a clean checkout is a Phase 4 deliverable.
2. Snapshot the VM before installing anything, so a bad driver is a
   snapshot revert, not a rebuild.
3. In the VM only, enable test-signing
   (`bcdedit -set TESTSIGNING ON`, then reboot) and install the
   test-signed package. Attach WinDbg from the host for kernel
   debugging, and run Driver Verifier against the miniport during
   development.
4. Exercise the drive from inside the VM: device enumeration,
   IMAPI recorder listing, Explorer mastered burn, eject/insert
   cycles, service-kill-mid-burn.
5. Revert the snapshot / disable test-signing when done. Test mode
   is a development state, not a configuration to live in.

### Honest security warnings about test-signing

These are not boilerplate; they are why test-signed builds are a
developer path and not a distribution strategy
(`driver-architecture.md` §7.3):

- **Test mode weakens code integrity machine-wide.** With
  test-signing on, Windows loads *any* kernel driver signed with
  *any* test certificate — not just VirtualBurn's. That removes a
  real line of defence against malicious or buggy kernel code for
  as long as it stays on. A "Test Mode" watermark shows on the
  desktop while it is enabled.
- **Secure Boot may have to be disabled first.** If firmware policy
  protects the setting, enabling test-signing requires turning
  Secure Boot off in firmware, which itself lowers boot-integrity
  protection. Have the BitLocker recovery key at hand before
  changing boot settings; changing them can trigger a recovery
  prompt.
- **Memory Integrity / HVCI friction is expected.** HVCI-enabled
  systems still refuse unsigned kernel binaries, so the driver must
  at minimum be test-signed; whether a test-signed StorPort
  miniport loads cleanly with HVCI on in practice is **unverified**
  (see below). Do not assume "just turn HVCI off" is an acceptable
  instruction — that is another security downgrade.
- **Never instruct ordinary users to do any of this.** VirtualBurn
  must not ship telling end users to enable test mode, disable
  Secure Boot, or disable HVCI to use the drive. Until the signing
  gate below is ruled and funded, public releases are the ISO
  engine (Phases 1–3 functionality), and driver builds are clearly
  labelled developer/test-signed artefacts for people who
  understand exactly what they are changing on a machine they can
  afford to break — ideally a VM.

## Signing gate (unruled)

Distributing a driver that loads on stock Windows 10/11 requires
Microsoft signing through Partner Center, and both signing paths
(attestation and HLK certification) require an **EV code-signing
certificate issued to a registered organisation** — individuals
cannot obtain EV. Attestation signing is the relevant path if this
is ever paid for (desktop-only, non-boot-start, no Windows Update
distribution needed). Cost is on the order of hundreds of US
dollars per year, recurring, plus the organisation/registration
question. Full research: `driver-architecture.md` §7.

**This gate is unruled.** Fred has not ruled on registering an
organisation and buying EV, finding a sponsoring organisation, or
keeping the driver test-signed/developer-only while the ISO engine
is the public product. Phase 4 development and personal/VM use do
not wait on that ruling; public driver distribution does. Nothing
in Phase 4 should be described — in the app, in release notes, or
here — as installable by ordinary users on stock Windows until the
ruling exists and a Microsoft-signed package actually loads on a
stock machine.

## INQUIRY identity (pending Fred's ruling)

The merged Phase 3 emulator currently reports, in `INQUIRY`:

- vendor: `VIRTBURN`
- product: `VirtualBurn RW`
- revision: `1.00`

**These strings are still pending Fred's ruling.** They are the
constants shipped in Phase 3, carried forward unchanged; Fred has
not yet ruled on whether they stay or change, and Phase 4 does not
invent a replacement. They are cosmetic but visible in every
burning app's drive list, so the ruling should land before any
public driver release — whenever that is. Until then, docs and UI
must not present `VIRTBURN` / `VirtualBurn RW` / `1.00` as a final,
ruled identity.

## Exit criteria

Phase 4 is done when all of the following are demonstrated, on
**both** a Windows 10 and a Windows 11 test machine/VM:

- [ ] The test-signed driver package installs from a reproducible
      repo build; the virtual recorder enumerates and `cdrom.sys`
      claims it; a drive letter appears.
- [ ] IMAPI enumerates the device as a recorder.
- [ ] Explorer "mastered" burn of a folder to virtual CD-R and to
      virtual DVD+R completes; each resulting image mounts and its
      files verify byte-identical.
- [ ] Eject/insert cycles work through the app/service, including
      media-change events reaching clients.
- [ ] Killing the emulator service mid-burn fails cleanly: no BSOD,
      no hang, pending commands fail with sense, and the image is
      left in its true state — never presented as a good burn.
- [ ] Driver Verifier runs clean against the miniport during the
      above; kernel debugging via WinDbg is set up and documented.
- [ ] Install/development docs state the test-signing security
      trade-offs exactly as above, with no instruction for ordinary
      users to weaken their machine.

Meeting these criteria in a test-signed VM proves the drive works;
it does **not** clear the signing gate for public distribution.

## Unverified

Explicitly not yet verified — do not claim otherwise:

- That the Phase 4 PR's driver loads at all, on any Windows
  version; that `cdrom.sys` claims the LUN; that a drive letter
  appears. (PR not merged; no merged-driver behaviour exists yet.)
- IMAPI enumeration as a recorder, and Explorer mastered burns to
  CD-R/DVD+R completing with mountable, byte-identical results.
- ImgBurn/Nero behaviour against the real driver (Phase 5 matrix;
  no real client has talked to the emulator through a driver yet).
- Service-crash-mid-burn behaviour end to end (clean sense failure,
  no BSOD/hang, image state) — designed above, not demonstrated.
- PnP/power edge cases: sleep/resume, device removal/reinstall,
  driver upgrade/uninstall cleanliness.
- Secure Boot / HVCI (Memory Integrity) behaviour with the
  test-signed miniport in practice.
- IOCTL inverted-call throughput for a full DVD burn (~4.7 GB
  through the channel) — expected to affect burn duration only,
  not correctness, but unmeasured; shared-memory optimisation only
  if measurement says so.
- Windows 10 vs Windows 11 differences; ARM64 (separate signed
  build; x64-first unless Fred rules otherwise).
- The signing route in practice: EV vetting for any organisation
  form available to Fred, Partner Center enrolment, attestation
  submission acceptance. All unruled and untested.
- Client acceptance of the current INQUIRY strings
  (`VIRTBURN` / `VirtualBurn RW` / `1.00`), which are themselves
  pending Fred's ruling.

## Open rulings for Fred

- **Signing budget / organisation** (the gate above) — blocks
  public driver distribution only.
- **INQUIRY identity strings** — keep `VIRTBURN` /
  `VirtualBurn RW` / `1.00` or rule replacements.
- Kernel shim language: C (recommended) vs experimental Rust.
- Service model: always-on Windows service vs helper started by
  the app (whether the drive exists when the app is closed).
- x64-only vs also ARM64.
- One virtual drive vs multiple.
