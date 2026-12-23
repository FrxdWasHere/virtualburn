# VirtualBurn — Windows Driver Architecture Research

Status: research/design document. No driver exists yet. Phase 1 is the
disc-image engine only; this document covers how the eventual writable
virtual optical drive (Phases 3–4) can actually be exposed on Windows 10/11,
what it costs, and what Fred still has to rule on.

VirtualBurn licence (ruled): **CC0 1.0 Universal** (SPDX `CC0-1.0`), public
repo <https://github.com/FrxdWasHere/virtualburn>. That decision matters
below: code under copyleft licences (GPL/LGPL) cannot simply be copied in
and re-dedicated as CC0, so other projects are architecture references, not
code sources, unless their licence is CC0-compatible.

## 1. The short answer

- A writable optical drive that Windows Explorer, IMAPI, ImgBurn, and Nero
  will burn to must appear to Windows as a real SCSI/MMC optical device in
  the storage stack. That requires a **kernel-mode driver**. There is no
  supported purely-user-mode way to register a virtual recorder from a
  Tauri app.
- The usual, Microsoft-supported route for a virtual SCSI device is a
  **StorPort virtual miniport**: a small kernel driver that registers with
  `storport.sys` as a virtual host bus adapter and presents logical units
  (here: one optical drive, SCSI peripheral type 5 / CD-ROM) to the class
  driver `cdrom.sys` above it.
- The smart split is: **kernel shim as thin as possible, emulator in
  user-mode Rust**. The driver forwards SCSI commands (CDBs) to a user-mode
  service/process that owns the virtual-disc state and image file, and
  returns data/status/sense. This is the pattern WinSpd uses for virtual
  disks (see §4), adapted to MMC optical commands.
- The hard part is not only the code. **Driver signing is the gate**:
  shipping a kernel driver that loads on a stock Windows 10/11 machine
  requires Microsoft signing via Partner Center, which requires an
  **EV code-signing certificate issued to a registered organisation** —
  individuals cannot get EV. Approximate cost is hundreds of US dollars
  per year (see §7). Free development on Fred's own machine is possible
  with test-signing mode, with real security trade-offs.
- Rust for the kernel shim is *plausible but immature*:
  Microsoft's `windows-drivers-rs` is explicitly "not yet recommended for
  production use" and targets WDM/KMDF/UMDF, not StorPort miniports
  specifically (see §6). Plan on the miniport being C (or Rust over raw
  WDM-style FFI with lots of `unsafe`), with all real logic in user-mode
  Rust where it is testable.

## 2. How Windows sees an optical drive (storage stack overview)

For a real SATA/USB optical drive, the stack is roughly:

```
Explorer / IMAPI / ImgBurn / Nero        (user mode)
        │  IMAPI COM, or IOCTL_SCSI_PASS_THROUGH(_DIRECT)  ("SPTI")
        ▼
cdrom.sys                                 (CD-ROM class driver)
        │  SCSI request blocks (SRBs) with MMC CDBs
        ▼
storport.sys  +  miniport driver          (port driver + adapter driver)
        │  hardware transport (SATA ATAPI, USB BOT/UASP, …)
        ▼
physical drive firmware                   (implements MMC)
```

Key points:

- `cdrom.sys` is the class driver that claims optical devices; removable
  media stacks have interfaces managed by both the port driver (PDO) and
  the class driver `Cdrom.sys` (FDO)
  (<https://learn.microsoft.com/en-us/previous-versions/windows/drivers/storage/acls-and-the-device-stack>).
- Burning applications do not write files through a filesystem. They send
  raw MMC commands to the device, typically via
  `IOCTL_SCSI_PASS_THROUGH` / `IOCTL_SCSI_PASS_THROUGH_DIRECT` (SPTI),
  which require a read/write handle to the device interface
  (same source as above; IOCTL semantics:
  <https://ntdoc.m417z.com/ioctl_scsi_pass_through>).
- Therefore VirtualBurn's job is to be the bottom box: something that
  answers MMC CDBs exactly like recorder firmware. Everything above —
  Explorer's burn UI, IMAPI, ImgBurn, Nero — then works unmodified, *if*
  the emulation is convincing (see §8–§9).
- StorPort (`storport.sys`) is Microsoft's current storage port driver;
  Microsoft encourages vendors to use StorPort rather than the older SCSI
  Port driver
  (<https://learn.microsoft.com/en-us/windows-hardware/drivers/storage/storport-driver-overview>).

## 3. StorPort virtual miniport — the usual route

### What it is

A StorPort miniport normally drives a physical host bus adapter (HBA).
A **virtual miniport** tells StorPort it controls no hardware: StorPort
then does not obtain a DMA object, interrupt object/lock, or non-cached
storage, and the miniport may use the full documented WDK API surface
(unlike a physical miniport, which is restricted)
(<https://www.betaarchive.com/wiki/index.php/Microsoft_KB_Archive/943295>,
archived Microsoft KB 943295 describing StorPort virtual miniports).

The driver is root-enumerated (installed via INF as e.g. `Root\VirtualBurn`),
registers with `StorPortInitialize`, and supplies callbacks in an
initialisation structure — historically `VIRTUAL_HW_INITIALIZATION_DATA`,
merged into `HW_INITIALIZATION_DATA` from Windows 8 onward
(<https://ntdoc.m417z.com/virtual_hw_initialization_data>,
<https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/storport/ns-storport-_hw_initialization_data-r1>,
<https://www.osr.com/nt-insider/2014-issue4/win7-vs-win8-storport-miniports/>).

### What the miniport must implement

At minimum, the callback set in the initialisation structure, notably:

- `HwStorInitialize` — set up adapter state.
- `HwStorFindAdapter` — report adapter configuration.
- `HwStorStartIo` — the hot path: receives SRBs. For
  `SRB_FUNCTION_EXECUTE_SCSI`, inspect the CDB:
  - `INQUIRY` — must return inquiry data identifying the logical unit;
    to be claimed by `cdrom.sys` the peripheral device type must be
    CD-ROM (type 5) with the removable-media bit set. OSR's virtual
    miniport series stresses that defining a SCSI device means responding
    to StorPort with correct `INQUIRYDATA`
    (<https://www.osr.com/nt-insider/2010-issue1/writing-virtual-storport-miniport-driver-part-iii/>).
  - `REPORT LUNS`, `TEST UNIT READY`, `REQUEST SENSE`, `MODE SENSE`, and
    then the full MMC surface (§9).
  - Data transfer via the SRB's data buffer / scatter-gather list;
    complete the SRB with correct `SrbStatus`, `ScsiStatus`,
    `DataTransferLength`, and sense data on `CHECK CONDITION`. (OSR's
    follow-up article is a good catalogue of exactly these compliance
    details — pre-zeroing buffers, updating `DataTransferLength`,
    validating buffer sizes, `AdditionalLength` in inquiry data:
    <https://www.osr.com/nt-insider/2010-issue2/virtual-storport-tweaks/>.)
- `HwStorResetBus`, `HwStorAdapterControl` (power/PnP control requests),
  and service-request handling (below).

Virtual miniports do not process interrupts (`HwInterrupt` unused) and
must support tagged queuing and scatter/gather
(<https://ntdoc.m417z.com/virtual_hw_initialization_data>).

### Kernel/user split and how the backend communicates

Two designs:

1. **Everything in kernel.** The miniport itself implements MMC and writes
   the image file from kernel mode. Possible (WinCDEmu does its emulation
   in kernel; §5), but: kernel bugs are blue screens, debugging is slow,
   file I/O and state machines in kernel are painful, and none of it is
   unit-testable in the Phase 3 harness. Not recommended.
2. **Thin kernel shim + user-mode emulator service (recommended).**
   The miniport forwards each CDB (plus data-out payload) to a user-mode
   Rust process — the same emulator core built/tested in Phase 3 — and
   waits for the response (status, sense, data-in). Mechanisms:
   - `IOCTL_MINIPORT_PROCESS_SERVICE_IRP`: the StorPort-sanctioned channel
     for a user-mode application to communicate with a virtual miniport;
     requests are delivered to the miniport's `HwProcessServiceRequest`
     callback at `PASSIVE_LEVEL`, unlike `IOCTL_SCSI_MINIPORT` which runs
     at `DISPATCH_LEVEL`
     (<https://www.osr.com/nt-insider/2010-issue1/writing-virtual-storport-miniport-driver-part-iii/>,
     <https://www.betaarchive.com/wiki/index.php/Microsoft_KB_Archive/943295>).
     The classic pattern is an "inverted call": the service posts several
     pending IOCTLs; the driver completes one per SCSI command needing
     service, the service processes it and posts the next. WinSpd uses
     exactly this shape: kernel StorPort virtual miniport + user-mode DLL
     communicating via special IOCTLs, plus a launcher service
     (<https://github.com/winfsp/winspd>).
   - Shared memory / ring buffer for bulk data (WRITE(10) payloads are
     large: a DVD burn is ~4.7 GB through this channel) with IOCTLs only
     for doorbells. This is an optimisation; start with IOCTL buffers,
     measure, then decide. **Unverified** as a requirement — no source
     says IOCTL transfer is too slow for optical speeds; virtual media
     has no real-time constraint, so even modest throughput only affects
     how long a "burn" takes, not correctness (no buffer-underrun on
     virtual media unless we emulate one, which we should not).
   - The service should be a Windows service (or a helper process the
     Tauri app spawns with elevation) so the drive survives the GUI
     closing and so exactly one process owns the image file. The Tauri
     app then talks to the service over a local pipe for insert/eject/
     media-type control; the driver only ever talks to the service.

Failure handling is part of the design: if the service dies mid-burn, the
driver must fail pending SRBs with a sensible sense code (e.g. medium
error / unit attention) rather than hang the stack, and the image file
must be left in a defined state (see risks, §10).

## 4. Other driver models, and why they don't fit

### Plain KMDF / WDM function driver

KMDF is a framework for writing function/filter/bus drivers for devices
PnP enumerates. A KMDF driver *can* be a bus driver that enumerates child
PDOs, and in principle a child PDO could claim to be a CD-ROM device…
but then `cdrom.sys` expects to talk SCSI SRBs down to a port driver;
there is no supported KMDF class-driver contract that makes
`cdrom.sys`/IMAPI/SPTI clients treat your PDO as an MMC recorder.
You would end up re-implementing the port-driver side of the storage
stack by hand (handling SRBs, pass-through IOCTLs, PnP/power in storage
semantics) — i.e. writing a worse StorPort. **Assessment, partially
unverified:** no Microsoft document was found that blesses a KMDF bus
driver as a way to present a SCSI optical device to `cdrom.sys`; the
documented virtual-device route in the storage stack is the StorPort
virtual miniport (§3), and every open-source example found (WinCDEmu,
WinSpd) uses a SCSI miniport/bus approach. Treat "KMDF function driver
instead" as not viable without contrary evidence.

UMDF (user-mode driver framework) is even less applicable: UMDF drivers
cannot sit in the kernel storage stack under `cdrom.sys`. (UMDF is one of
the models `windows-drivers-rs` targets — §6 — which is part of why that
project doesn't directly solve our problem.)

### User-mode options: Dokan / WinFsp / WinSpd — verified

The brief guessed "WinSpd/Dokan are filesystem, not optical-device,
models". Half right:

- **Dokan (Dokany)** — filesystem model. User-mode DLL + kernel
  filesystem driver (`dokan3.sys`); file operations (`CreateFile`,
  `ReadFile`, …) are proxied to callbacks in your process, FUSE-style
  (<https://github.com/dokan-dev/dokany>). It presents *files*, not a
  block device and not an optical device. Explorer could see a drive
  letter, but IMAPI/ImgBurn would not see a recorder. Not usable for
  VirtualBurn's core goal. (Licence: LGPL driver/library — also a CC0
  problem, §5.)
- **WinFsp** — same category as Dokan (user-mode filesystems), by the
  WinSpd author. Not applicable.
- **WinSpd** — *storage* model, and the closest architectural relative.
  "WinSpd enables the creation of storage units ('SCSI disks') in user
  mode… They appear to Windows as real disks that can be formatted and
  accessed via a file system such as NTFS", implemented as a kernel
  StorPort virtual miniport + user-mode DLL over IOCTLs
  (<https://github.com/winfsp/winspd>). **But:** its command set is fixed
  to disk operations (READ/WRITE/FLUSH/UNMAP, `READ CAPACITY`,
  `MODE SENSE` caching page, etc. — full list in its README). It presents
  a *disk* (claimed by `disk.sys`), not an optical device; there is no
  way to make it answer `GET CONFIGURATION`/`READ DISC INFORMATION`/
  `WRITE(10)`-as-recorder or be claimed by `cdrom.sys`. So WinSpd cannot
  be adopted as-is; it is a reference for the shim+service pattern.
  Licence: GPLv3 with a FOSS exception, commercial licence available
  (<https://github.com/winfsp/winspd>) — copying its code into a CC0
  project is not possible without the commercial licence or relicensing;
  study the architecture only. It also appears unmaintained/beta for
  years (last activity signals in search results are old; **unverified**
  current status — check the repo before relying on it).

### Why not purely from the Tauri app?

Because device registration in the storage stack is a kernel act. A
user-mode app can: create ISO files (Phase 1), mount an ISO read-only via
Windows' built-in virtual DVD support, and burn to real recorders via
IMAPI. It cannot make a new recorder appear in `IDiscMaster2`'s
enumeration or in ImgBurn's drive list. Something kernel-mode must
present the device; the only question is how thin that something is.

## 5. Reference points: WinCDEmu and others

### WinCDEmu (Sysprogs)

- Open-source utility that mounts disc images (ISO, CUE/BIN, CCD/IMG, NRG,
  MDS/MDF, RAW) as virtual CD/DVD/BD drives; it installs a kernel-mode
  driver presenting a virtual SCSI device so Windows treats the image as
  a physical optical drive
  (<https://en.wikipedia.org/wiki/WinCDEmu>,
  <https://wincdemu.org/what-is-wincdemu/>).
- Repo layout shows the split: `BazisVirtualCDBus` (kernel virtual CD bus
  driver), `BazisPortableCDBus`, `VirtualDriveManager` (user mode), built
  on **BazisLib** (Sysprogs' kernel-capable C++ library) and a
  kernel-mode STLPort fork; build requires WDK 7.x-era tooling and
  Visual Studio 2010–2015 per its README
  (<https://github.com/sysprogs/WinCDEmu>).
- It is **read-only mounting**. It does not emulate a recorder: no blank
  media, no WRITE path, no finalisation. VirtualBurn's hard part
  (writable MMC) is precisely the part WinCDEmu doesn't have. Its value
  to us is proving the virtual-SCSI-bus approach and showing how a small
  team structured kernel/user split.
- Release 4.1 dates from 2015; the project appears dormant, with no
  ARM64 driver and Windows 11 not officially promised (secondary sources:
  <https://filecobra.com/download/wincdemu-pc/>). Treat its driver code
  as a historical reference, not a foundation.
- **Licence caution (important, CC0 framing):** WinCDEmu and BazisLib are
  **LGPL-3.0** (<https://github.com/sysprogs/WinCDEmu>,
  <https://en.wikipedia.org/wiki/WinCDEmu>). VirtualBurn is CC0.
  LGPL code copied into VirtualBurn would remain LGPL — it cannot be
  re-dedicated to the public domain, and linking/deriving from it would
  impose LGPL obligations on distribution. **Rule: study WinCDEmu's
  architecture freely; do not copy its (or BazisLib's) code into
  VirtualBurn.** The same applies to WinSpd (GPLv3, §4) and Dokany
  (LGPL, §4). If Fred ever wants to reuse any of that code, that is a
  licence ruling that contradicts CC0 and must be made explicitly, not
  by accident.

### Others

- **Alcohol 120% / DAEMON Tools** — closed-source; historically they
  install virtual SCSI bus drivers (e.g. Alcohol's driver presenting a
  virtual CD-ROM on a virtual SCSI port that `cdrom.sys` then claims
  like physical hardware:
  <https://flylib.com/books/en/1.443.1.27/1/>). Architecture confirmation
  only; nothing to reuse.
- **CDEmu** — Linux optical-drive emulator (GPL-2.0-or-later per
  <https://alternativeto.net/software/power-iso/?license=opensource>).
  Useful as an MMC-emulation reference (it does writable emulation on
  Linux), but Linux VHBA/kernel interfaces don't transfer to Windows,
  and GPL code can't go into a CC0 project. Study behaviour, don't copy.
- **ImDisk** — virtual disk driver; emulates disk *volumes* (and can
  present CD/DVD-ROM images read-only), not a full optical device; its
  own project says the legacy design is not recommended for recent
  Windows (<https://hysenlabs.com/projects/ltrdata-imdisk>,
  <https://imdisk.org/how-to-use-imdisk/>). Not a recorder model.

## 6. Rust in the kernel: windows-drivers-rs maturity

Microsoft's `windows-drivers-rs`
(<https://github.com/microsoft/windows-drivers-rs> — repo URL as cited in
its README via
<https://raw.githubusercontent.com/ShabbirHasan1/windows-drivers-rs/main/README.md>
mirror of the README text) is a set of crates (`wdk-build`, `wdk-sys`,
`wdk`, `wdk-alloc`, `wdk-panic`, `wdk-macros`, plus `cargo-wdk`) enabling
Windows driver development in Rust over the WDK.

Honest status, from the project's own README:

- "This project is still in early stages of development and is **not yet
  recommended for production use**."
- Intended models: **WDM, KMDF, UMDF**, and Win32 services; support for
  WDF versions in WDK 22H2+. Crates on crates.io currently support
  **KMDF v1.33 only**; other configurations require cloning the repo and
  regenerating bindings. `wdk-build` is tested with NI eWDK, KMDF 1.33,
  UMDF 2.33, and WDM drivers.
- Significant `unsafe` Rust is still required today; safe abstractions
  over WDF are the long-term direction (Microsoft announcement coverage:
  <https://www.techspot.com/news/109351-microsoft-turning-rust-first-class-language-developing-secure.html>).
- Licence MIT OR Apache-2.0 (per repo metadata in
  <https://hysenlabs.com/projects/microsoft-windows-drivers-rs>) —
  CC0-compatible to *depend on* (notices retained), unlike the GPL/LGPL
  projects above.

What this means for VirtualBurn:

- **There is no StorPort miniport support story.** windows-drivers-rs
  targets WDF/WDM; a StorPort miniport is neither KMDF nor UMDF — it's a
  callback-table driver against `storport.sys` (`storport.h`,
  `StorPortInitialize`). In Rust that would mean raw FFI bindings to
  storport structures (which `wdk-sys`/bindgen might generate — 
  **unverified** whether storport.h binds cleanly) and hand-written
  unsafe glue for SRB handling, IRQL rules, and non-paged memory. That
  is doable for a *thin* shim, but it is pioneering, not following a
  paved path, and every bug is a BSOD.
- Realistic plan: **miniport in C** (the language all StorPort samples,
  OSR articles, WinSpd, and WinCDEmu use), kept tiny and boring;
  **everything else in Rust** (emulator core, service, CLI, Tauri app).
  Revisit Rust-for-shim if windows-drivers-rs matures or if Fred wants
  the experiment for its own sake — it's a Phase 4 sub-decision, not a
  blocker for Phases 1–3.
- Note the WDK toolchain itself (Visual Studio + WDK/eWDK, `inf2cat`,
  `signtool`) is required either way, and driver development realistically
  wants a second machine or VM for kernel debugging (WinDbg) so BSODs
  don't take down the dev machine. **Unverified** whether Fred's current
  hardware setup supports a comfortable VM+debugger loop; flag for
  Phase 4 planning.

## 7. Driver signing reality (the money gate)

### The rules

- 64-bit Windows requires kernel-mode code to carry an acceptable digital
  signature to load; test-signing aside (§7.3), that signature must come
  from Microsoft via the Hardware Dev Center / Partner Center
  (<https://learn.microsoft.com/en-us/windows-hardware/drivers/dashboard/driver-signing-offerings>,
  <https://codesigncert.com/blog/kernel-driver-attestation-signing-hardware-dev-center>).
- **Both** Microsoft signing paths require an **EV (Extended Validation)
  code-signing certificate** associated with the Partner Center account:
  "To submit binaries for attestation signing or to submit binaries for
  Windows Hardware Lab Kit (HLK) certification, you need a Hardware Dev
  Center dashboard account. Your account must have an extended validation
  (EV) certificate associated with it"
  (<https://learn.microsoft.com/en-us/windows-hardware/drivers/dashboard/>).
  Registration is for the Microsoft Windows Hardware Developer Program in
  Partner Center; the organisation name must match the EV certificate
  (<https://codesigncert.com/blog/kernel-driver-attestation-signing-hardware-dev-center>).

### Attestation signing vs HLK/WHQL certification

| | Attestation signing | HLK certification (WHQL/WHCP) |
|---|---|---|
| HLK tests required | No | Yes — run HLK, submit `.hlkx` package (<https://learn.microsoft.com/en-us/windows-hardware/drivers/dashboard/hardware-submission-create>) |
| EV cert + Partner Center | Yes | Yes |
| Windows Certified / Windows Update (retail) | No — not published to Windows Update for retail audiences | Yes, eligible |
| OS scope | Windows 10 Desktop and later only | Broader, incl. Server/downlevel per submission |
| Boot-start drivers | Not supported (per secondary source <https://libertypartnersusa.com/blog/windows-kernel-driver-signing-2026>; VirtualBurn's driver is not boot-start, so this doesn't bite) | Supported |
| Turnaround | Minutes–hours to a few business days | Longer; manual review possible |

Sources: Microsoft attestation walkthrough
(<https://learn.microsoft.com/en-us/windows-hardware/drivers/dashboard/code-signing-attestation>),
signing options overview
(<https://learn.microsoft.com/en-us/windows-hardware/drivers/dashboard/driver-signing-offerings>).

For VirtualBurn, **attestation signing is the relevant path** if signing
is ever paid for: desktop-only, non-boot-start, no Windows Update
distribution needed — users would download the installer from GitHub
Releases. HLK/WHQL buys certification and Server support we don't need.

### EV certificate cost and the organisation problem

- **EV is issued only to registered organisations, not individuals.**
  Multiple sources state this plainly: "EV is only issued to registered
  organizations, so a sole developer usually needs to register a company
  first" (<https://codesigncert.com/blog/kernel-driver-attestation-signing-hardware-dev-center>);
  "Only registered organizations qualify; individuals do not"
  (<https://www.ssldragon.com/ssl-certificates/code-signing/>).
  For Fred this is the crux: as a student without a registered business,
  he likely **cannot obtain an EV certificate at all** right now,
  regardless of budget. (Whether a Philippine sole proprietorship/DTI
  registration would satisfy a CA's EV vetting is **unverified** and a
  legal/admin question, not something to assume.)
- **Approximate prices** (vary by CA/reseller, key storage, term; checked
  against late-2026 comparisons): EV one-year list prices roughly
  **US$349–$1,272/yr** depending on provider and token/cloud-HSM option —
  e.g. SSL.com EV $349 + key storage, Sectigo EV ~$829 direct / ~$453+
  via resellers, DigiCert EV $972–$1,272
  (<https://my-ssl.com/learn/code-signing-certificate-providers>,
  <https://www.cysoro.com/blog/best-code-signing-certificate/>,
  <https://www.postquantumfield.com/blog/code-signing-certificates-compared/>).
  One source summarises "around USD 400 to 700 per year… plus one-time
  fees for the hardware token"
  (<https://libertypartnersusa.com/blog/windows-kernel-driver-signing-2026>).
  Treat all figures as approximate and perishable; certificate validity
  is now capped at ~460 days, so this is a recurring cost, not one-off
  (<https://my-ssl.com/learn/code-signing-certificate-providers>).
- The private key must live on a hardware token or cloud HSM; signing
  involves the token/PIN or cloud service per signature (same sources).

### Free path: test-signing on your own machine

- `bcdedit -set TESTSIGNING ON` + reboot lets Windows load drivers signed
  with any (self-created test) certificate; a "Test Mode" watermark shows
  on the desktop
  (<https://learn.microsoft.com/en-us/windows-hardware/drivers/install/the-testsigning-boot-configuration-option>).
- Limits that matter:
  - If Secure Boot policy protects the setting, enabling test-signing
    requires disabling Secure Boot in firmware first (Microsoft's own
    instructions say so; BitLocker recovery key should be at hand).
  - With Memory Integrity / HVCI enabled, unsigned binaries still won't
    load — the driver must be test-signed with a test certificate
    (same source). Whether HVCI must be turned *off* for a test-signed
    StorPort miniport in practice is **unverified**; assume friction.
  - Test mode is a persistent weakening of the machine's code-integrity
    posture: any test-signed kernel code loads. Fine for a dev VM,
    questionable as instructions to end users. **VirtualBurn must not
    ship telling ordinary users to enable test mode** — that's a
    security downgrade we'd be asking strangers to accept, and many
    won't/can't (managed laptops, Secure Boot locked, HVCI on).

### Student-project framing

- **Free and feasible now:** Phases 1–3 entirely (no driver); Phase 4
  development and personal use via test-signing in a VM / on Fred's own
  machine.
- **Costs money + organisation:** distributing a driver that loads on
  stock Windows for other people. EV cert (hundreds of USD/year) +
  registered organisation + Partner Center enrolment. This is a Fred
  ruling (signing budget / business registration / find a sponsoring
  organisation / stay test-signed-only), explicitly **unruled** as of
  this document.
- **Middle options to rule on later (unverified feasibility):** a
  school/club/organisation submitting on the project's behalf; waiting
  until Fred can register a business; shipping Phase 1–3 value (ISO
  creation) as the public product while the driver remains a
  build-it-yourself/test-signed component with honest docs.

## 8. IMAPI's role and limits

IMAPI (Image Mastering API v2) is Microsoft's COM API for burning:
enumerate recorders (`MsftDiscMaster2`/`IDiscMaster2`), bind a recorder
(`MsftDiscRecorder2`/`IDiscRecorder2`), build a filesystem image
(ISO 9660/Joliet/UDF via `MsftFileSystemImage`), and write it
(`MsftDiscFormat2Data`/`IDiscFormat2Data`), with sibling interfaces for
erase, raw CD, and track-at-once audio
(<https://learn.microsoft.com/en-us/windows/win32/imapi/burning-a-disc>,
<https://learn.microsoft.com/en-us/windows/win32/imapi/what-s-new>).

- IMAPI is a **client** API. There is no IMAPI provider/plugin model for
  registering a virtual recorder; recorders appear in its enumeration
  because they exist as optical devices in the storage stack. So IMAPI
  cannot be used to *create* the VirtualBurn drive.
- Conversely, Explorer's built-in burning goes through IMAPI to the
  device, so the virtual device must satisfy IMAPI's expectations of a
  recorder: correct `GET CONFIGURATION` feature/profile reporting,
  media status via `READ DISC INFORMATION`/`READ TRACK INFORMATION`,
  write parameters via MODE pages, and so on (§9). If IMAPI is happy,
  Explorer is happy.
- IMAPI is still useful to VirtualBurn as a **test client**: a small
  script/program using IMAPI to burn to the virtual drive is a
  reproducible Phase 5 test that doesn't depend on clicking Explorer.
  (Also note: IMAPI could burn VirtualBurn's Phase 1 ISOs to *real*
  media — out of scope unless Fred asks.)

## 9. SCSI/MMC command surface for a recorder

Optical drives are governed by the MMC (Multimedia Commands) part of
SCSI; discs are structured in sessions and tracks
(<https://wiki.osdev.org/index.php?title=ATAPI&oldid=28969>). The
emulator must implement, at minimum, the following (opcodes from the
same OSDev ATAPI/MMC table and
<https://hhdsoftwaredocs.online/dms/data-processing/mass-storage-view/overview.html>).
This is the Phase 3 worklist; exact parameter/response details come from
the MMC spec during implementation, and per-application differences are
found by compatibility testing (Phase 5), not by spec reading alone.

**Identity / status (every client, immediately):**

- `TEST UNIT READY` (0x00), `REQUEST SENSE` (0x03)
- `INQUIRY` (0x12) — CD-ROM type, removable, vendor/product strings
- `GET CONFIGURATION` (0x46) — profiles/features: this is how IMAPI and
  burning apps learn the drive can write CD-R/DVD+R/etc. and what media
  is loaded. Getting features/current-profile right is make-or-break.
- `GET EVENT STATUS NOTIFICATION` (0x4A) — media insert/eject events
- `MODE SENSE (6/10)` (0x1A/0x5A) and `MODE SELECT (10)` (0x55) —
  including the write-parameters page (write type, session format,
  finalisation behaviour) clients set before burning
- `READ CAPACITY` (0x25), `READ FORMAT CAPACITIES` (0x23)
- `PREVENT/ALLOW MEDIUM REMOVAL` (0x1E), `START STOP UNIT` (0x1B) —
  tray lock/eject semantics
- `READ BUFFER CAPACITY` (0x5C), `GET PERFORMANCE` (0xAC),
  `SET CD SPEED` (0xBB) / `SET STREAMING` (0xB6) — clients probe these;
  return plausible values

**Disc/track state:**

- `READ DISC INFORMATION` (0x51) — disc status (blank/appendable/
  finalised), sessions, erasable flag
- `READ TRACK INFORMATION` (0x52) — next writable address, free blocks,
  track state — clients compute remaining space from this
- `READ TOC/PMA/ATIP` (0x43) — table of contents; ATIP for blank CD-R(W)
  identification
- `READ DISC STRUCTURE` (0xAD) — DVD physical format info etc.
- `RESERVE TRACK` (0x53) — some write strategies reserve first

**Writing:**

- `WRITE (10)` (0x2A) (and possibly `WRITE (12)` 0xAA) — the data path;
  sequential, at the next writable address, in the negotiated sector
  type/size
- `SYNCHRONIZE CACHE` (0x35) — flush; for us: commit sectors to the
  image file durably before reporting success
- `SEND OPC INFORMATION` (0x54) — optimum power calibration; virtual
  drive accepts and no-ops (but must not error, or clients abort)
- `CLOSE TRACK/SESSION` (0x5B) — close track, close session, finalise
  disc; drives the state machine from blank → appendable → finalised
- `SEND CUE SHEET` (0x5D) — disc-at-once CD writing (Phase 6 audio/
  mixed-mode; may be stubbed/rejected cleanly before then)

**Rewritable / formatting:**

- `BLANK` (0xA1) — erase CD-RW/DVD-RW
- `FORMAT UNIT` (0x04) — format DVD+RW/DVD-RW (background format states
  included); required before some rewritable media types accept writes

**Reading back (so the burned image verifies and mounts):**

- `READ (10)` (0x28) / `READ (12)` (0xA8), `SEEK (10)` (0x2B),
  `VERIFY (10)` (0x2F)

Sense codes matter as much as success paths: clients branch on
`CHECK CONDITION` sense key/ASC/ASCQ (e.g. "medium not present",
"incompatible medium", "invalid command operation code"). Returning
generic errors where a client expects a specific sense is a classic
cause of "drive seen but burn fails instantly". **Unverified** per-app
quirks (Explorer vs ImgBurn vs Nero) — that's Phase 5's test matrix,
by design.

## 10. Recommended Phase 3 → 4 path

1. **Phase 3: emulator in user-mode Rust, no driver.** A `mmc` crate
   implementing the §9 surface over the Phase 2 virtual-disc backend,
   driven by a test harness that replays scripted CDB sequences
   (recorded expectations: blank CD-R insert → GET CONFIGURATION →
   MODE SELECT → WRITE… → CLOSE SESSION → READ TOC). Everything
   testable in CI on any OS. This is where correctness is won.
2. **Phase 4a: thin StorPort virtual miniport in C**, test-signed,
   forwarding CDBs to the emulator service via
   `IOCTL_MINIPORT_PROCESS_SERVICE_IRP` inverted calls. Success =
   drive letter appears, `cdrom.sys` claims it, IMAPI enumerates it,
   Explorer burns a folder to a virtual CD-R and the resulting ISO
   mounts. Development in a VM with kernel debugging.
3. **Phase 4b: hardening** — service lifecycle (install/start/stop,
   crash recovery), media insert/eject from the Tauri app, multiple
   drives (only if Fred rules it in), power/PnP edge cases, HVCI/
   Secure Boot behaviour documented honestly.
4. **Signing decision gate** before any public driver release (§7).
   Until Fred rules, public releases are Phase 1–3 functionality plus
   clearly-labelled test-signed driver builds for developers.

### Risks

| Risk | Impact | Mitigation |
|---|---|---|
| Signing cost / EV organisation requirement | Driver can't load on stock Windows for other users | Test-signed dev path; Fred ruling on budget/organisation; ship ISO engine as public value meanwhile |
| MMC quirks per client (Explorer/IMAPI vs ImgBurn vs Nero) | Burn fails or media misreported in one app | Phase 3 harness + Phase 5 matrix; sense-code fidelity; log CDB traces (opt-in) for bug reports |
| Data integrity (service crash/power loss mid-burn) | Corrupt image presented as good burn | Atomic commit semantics in backend; SYNCHRONIZE CACHE = durable flush; incomplete-burn state recorded in image metadata, never silently finalised |
| Kernel bugs | BSOD, possible filesystem damage on host | Thin shim, no parsing in kernel beyond CDB length checks; emulator in user mode; VM debugging; Driver Verifier during development |
| Performance of IOCTL forwarding | Slow "burns" (annoying, not incorrect) | Batch/large buffers first; shared-memory ring only if measured necessary |
| Windows version differences (10 vs 11, HVCI defaults, ARM64) | Driver loads on one, not another | Test matrix; x64 first, ARM64 only on Fred's ruling (needs its own signed build) |
| Licence contamination | CC0 project accidentally containing LGPL/GPL code | §5 rule: architecture study only; dependency licence check in CI/reviews |
| Scope creep (UDF, audio, Blu-ray, copy protection) | Never ships | SPEC non-goals; roadmap phases gate each addition |

## 11. Open rulings for Fred

1. **Signing budget / organisation** — pay for EV + register an
   organisation, find a sponsor, or remain test-signed/developer-only
   for the driver? (Blocks public driver distribution, nothing else.)
2. **Kernel shim language** — C (recommended) vs experimental Rust via
   windows-drivers-rs raw FFI.
3. **ARM64 Windows** — support or x64-only?
4. **Multiple simultaneous virtual drives** — needed, or one drive?
5. **Service model** — always-on Windows service vs helper process
   started by the app (affects whether the drive exists when the app is
   closed).

Decided already (not open): CC0 1.0 licence; public repo
<https://github.com/FrxdWasHere/virtualburn>; no fake drive — the drive
appears only when a real driver presents it.

## 12. Sources

Microsoft Learn:

- StorPort overview — <https://learn.microsoft.com/en-us/windows-hardware/drivers/storage/storport-driver-overview>
- HW_INITIALIZATION_DATA — <https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/storport/ns-storport-_hw_initialization_data-r1>
- Driver signing options — <https://learn.microsoft.com/en-us/windows-hardware/drivers/dashboard/driver-signing-offerings>
- Attestation signing — <https://learn.microsoft.com/en-us/windows-hardware/drivers/dashboard/code-signing-attestation>
- Partner Center for Windows Hardware — <https://learn.microsoft.com/en-us/windows-hardware/drivers/dashboard/>
- Create a hardware submission (HLK) — <https://learn.microsoft.com/en-us/windows-hardware/drivers/dashboard/hardware-submission-create>
- Test-signing boot option — <https://learn.microsoft.com/en-us/windows-hardware/drivers/install/the-testsigning-boot-configuration-option>
- IMAPI burning a disc — <https://learn.microsoft.com/en-us/windows/win32/imapi/burning-a-disc>
- IMAPI what's new — <https://learn.microsoft.com/en-us/windows/win32/imapi/what-s-new>
- ACLs and the device stack (cdrom.sys) — <https://learn.microsoft.com/en-us/previous-versions/windows/drivers/storage/acls-and-the-device-stack>

Projects and references:

- WinCDEmu — <https://github.com/sysprogs/WinCDEmu>, <https://en.wikipedia.org/wiki/WinCDEmu>, <https://wincdemu.org/what-is-wincdemu/>
- WinSpd — <https://github.com/winfsp/winspd>
- Dokany — <https://github.com/dokan-dev/dokany>
- ImDisk — <https://imdisk.org/how-to-use-imdisk/>, <https://hysenlabs.com/projects/ltrdata-imdisk>
- windows-drivers-rs — <https://github.com/microsoft/windows-drivers-rs> (README text via <https://raw.githubusercontent.com/ShabbirHasan1/windows-drivers-rs/main/README.md>), coverage <https://www.techspot.com/news/109351-microsoft-turning-rust-first-class-language-developing-secure.html>
- OSR virtual StorPort miniport series — <https://www.osr.com/nt-insider/2010-issue1/writing-virtual-storport-miniport-driver-part-iii/>, <https://www.osr.com/nt-insider/2010-issue2/virtual-storport-tweaks/>, <https://www.osr.com/nt-insider/2014-issue4/win7-vs-win8-storport-miniports/>
- Archived MS KB 943295 (virtual miniports) — <https://www.betaarchive.com/wiki/index.php/Microsoft_KB_Archive/943295>
- MMC/ATAPI command table — <https://wiki.osdev.org/index.php?title=ATAPI&oldid=28969>, <https://hhdsoftwaredocs.online/dms/data-processing/mass-storage-view/overview.html>

Signing costs (approximate, perishable):

- <https://my-ssl.com/learn/code-signing-certificate-providers>
- <https://www.cysoro.com/blog/best-code-signing-certificate/>
- <https://www.postquantumfield.com/blog/code-signing-certificates-compared/>
- <https://www.ssldragon.com/ssl-certificates/code-signing/>
- <https://codesigncert.com/blog/kernel-driver-attestation-signing-hardware-dev-center>
- <https://libertypartnersusa.com/blog/windows-kernel-driver-signing-2026>

Unverified items are marked inline where they occur (KMDF-bus-driver
assessment, WinSpd maintenance status, IOCTL throughput sufficiency,
HVCI + test-signed miniport behaviour, Philippine business registration
satisfying EV vetting, per-app MMC quirks, storport.h bindgen viability).
