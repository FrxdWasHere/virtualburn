# VirtualBurn driver (Phase 4 skeleton)

Thin C StorPort virtual miniport that presents one root-enumerated
adapter with a single CD-ROM LUN and forwards SCSI/MMC commands to
the future user-mode emulator service. Design background:
[`docs/driver-architecture.md`](../docs/driver-architecture.md);
emulator surface: [`docs/mmc-emulator.md`](../docs/mmc-emulator.md).

## Status — read this first

- **Uncompiled and untested.** This directory was written on a
  machine with no Windows Driver Kit. Nothing here has been
  compiled, loaded, installed, or run on Windows. Every StorPort
  contract detail is a hypothesis until the bring-up checklist
  below is worked through in a VM with WinDbg and Driver Verifier.
- **Signing is unruled.** Loading on stock Windows 10/11 needs
  Microsoft attestation signing, which needs an EV certificate
  issued to a registered organisation
  (`docs/driver-architecture.md` §7). Until Fred rules on that,
  the only contemplated load path is a test-signed build in a
  disposable VM. **Never instruct end users to enable test-signing
  mode**; it weakens code-integrity for the whole machine, may
  require disabling Secure Boot, and interacts with HVCI/Memory
  Integrity.
- **No service yet.** The user-mode emulator service that speaks
  the protocol below is the other half of Phase 4 and does not
  exist. Without it, the drive presents as an empty optical drive
  (INQUIRY/REPORT LUNS fallback, everything else
  medium-not-present). No burning app can use it yet, and nothing
  here claims otherwise.
- Licence CC0-1.0. No code or protocol layout copied from WinSpd,
  WinCDEmu, Dokan, or any GPL/LGPL project; architecture references
  only.

## Layout

```text
driver/
  include/virtualburn_protocol.h  kernel<->service ABI (documented)
  src/virtualburn.h               internal definitions
  src/virtualburn.c               the whole miniport
  virtualburn.inf                 root-enumerated package INF
  virtualburn.vcxproj(.filters)   WDK project (unverified)
  README.md                       this file
```

## How it works

```text
Explorer / IMAPI / ImgBurn
        │  SPTI / IMAPI
        ▼
cdrom.sys ── SRBs (MMC CDBs) ──► storport.sys
                                      │
                                      ▼
                          virtualburn.sys (this shim)
                          validate, queue, forward
                                      │  IOCTL_MINIPORT_PROCESS_SERVICE_IRP
                                      │  inverted calls (protocol header)
                                      ▼
                          emulator service (future, Rust)
                          Phase 3 MMC emulator + disc backend
```

Rules the shim keeps:

- **No disc logic in kernel.** No media state, no MMC semantics
  beyond CDB length floors. The emulator owns all of it, where it
  is unit-testable.
- **Strict validation.** Wrong path/target/LUN, CDB shorter than
  its opcode requires, transfer larger than the advertised
  256 KiB maximum, missing/ambiguous data direction, and malformed
  service responses (lengths beyond buffers, data returned for a
  data-out command, sense with GOOD status, unknown SCSI status)
  all fail the SRB cleanly instead of being trusted.
- **Fail, never hang, when the service is absent.** With no
  session, standard INQUIRY (type 5, removable, `VIRTBURN` /
  `VirtualBurn RW` / `1.00`, matching the Phase 3 emulator) and
  REPORT LUNS (one LUN) are answered in kernel so `cdrom.sys` can
  claim the LUN before the service starts; every other command
  returns CHECK CONDITION `02/3A/00` (medium not present). EVPD
  INQUIRY pages are not synthesised. Commands are never queued
  waiting for a service that may never come.
- **Bounded queues.** At most 64 queued SRBs and 4 parked service
  IRPs; excess SRBs fail `SRB_STATUS_BUSY`.
- **One command in flight.** Optical writes are sequential and
  must reach the emulator in CDB order; a single in-flight slot
  makes ordering trivially true. `RequestId` is monotonic, so a
  future service that executes in `RequestId` order could allow
  pipelining — deliberately not done in the skeleton.
- **Abort/reset/stop drain cleanly.** Aborted or reset SRBs are
  completed immediately; a late service response matches no
  in-flight `RequestId` and is discarded. Adapter stop/removal
  fails all SRBs and completes parked service IRPs with an error.

Payload copies happen under the adapter spinlock (up to 256 KiB).
That is deliberately simple rather than fast: it guarantees an
abort/reset on another CPU cannot complete an SRB and release its
data buffer underneath a copy. Measure in the VM before adding a
staging buffer.

## Protocol summary

Full contract: `include/virtualburn_protocol.h` (offsets are ABI;
the Rust service mirrors them manually). Essentials:

- Transport is `IOCTL_MINIPORT_PROCESS_SERVICE_IRP`
  (`METHOD_BUFFERED`) sent to the adapter device; the operation is
  the `Op` field (`HELLO` / `TRANSACT` / `BYE`), because StorPort
  only forwards the sanctioned service IOCTL to a virtual
  miniport. Buffers start with magic `VBRN` and protocol version 1.
- `HELLO` opens the single session and returns a `SessionId` plus
  limits (256 KiB max data, 16-byte CDB, 32-byte sense). A second
  `HELLO` gets `STATUS_DEVICE_BUSY` unless the recorded session
  process has exited, in which case the stale session is torn
  down and the new one installed. `TRANSACT`/`BYE` must carry the
  `SessionId` and come from the same process that sent `HELLO`.
- The service keeps 1–2 `TRANSACT` IRPs posted. Each carries the
  response to the previous command (`RequestId`, `ScsiStatus`,
  data-in payload, sense) and is completed by the driver with the
  next command (CDB, direction flags, data-out payload, data-in
  capacity). Output buffers must be at least
  `sizeof(VB_TRANSACT) + 256 KiB`; undersized IRPs are rejected
  before their response is consumed so it can be reposted.
- A `TRANSACT` completing with `STATUS_CANCELLED` /
  `STATUS_DEVICE_NOT_READY` means the session or adapter went
  away: the service re-`HELLO`s and resumes. It must not assume
  driver-side disc state; there is none.
- Service discovery: enumerate the `Root\VirtualBurn` adapter
  devnode (SetupAPI, SCSIAdapter class) and open its device path.
  Probing `\\.\ScsiN:` ports with a `HELLO` is a fallback only —
  it sends a service IRP to adapters that may belong to other
  virtual miniports, so prefer exact enumeration. Opening a SCSI
  adapter is expected to require administrator rights; verify the
  actual device ACL in the VM and record it here.

Service obligations (future work, not in this directory): own the
Phase 3 `MmcDrive`, execute CDBs in arrival order, post the next
`TRANSACT` promptly, handle re-`HELLO` after error completions,
and expose insert/eject to the app over a local pipe. The driver
only ever talks to the service.

## Building (once a WDK machine exists)

Prerequisites: Visual Studio 2022 with the Windows Driver Kit
matching the target Windows 10/11 build, x64. ARM64 is a separate
build and a Fred ruling.

```powershell
msbuild driver\virtualburn.vcxproj /p:Configuration=Debug /p:Platform=x64
```

The project file is unverified (authored without VS/WDK); expect
to reconcile it with a WDK-generated empty WDM driver template on
first build and record the changes. Signing is `Off` in the
project on purpose. For VM bring-up only: create a test
certificate, test-sign `virtualburn.sys`, generate the catalog
with `inf2cat`, sign the catalog, and enable test-signing **in
the VM** (`bcdedit /set testsigning on`, reboot; Secure Boot/HVCI
may need VM firmware/settings changes — document exactly what was
changed). Run `InfVerif` on the INF and fix what it reports.

Install in the VM (root-enumerated, so a devnode must be created;
`pnputil /add-driver /install` alone will not create one):

```powershell
devcon install virtualburn.inf Root\VirtualBurn
```

or Device Manager → Add legacy hardware → have disk. Uninstall by
removing the devnode and the driver package (`pnputil
/delete-driver`). Keep the VM disposable: kernel bugs are BSODs,
and a second machine/VM with WinDbg attached is the debugging
loop, not the development host.

## Bring-up checklist (first WDK/VM session)

Nothing is verified until these are observed, in roughly this
order:

1. Project builds clean at `/W4 /WX`; fix template drift in the
   `.vcxproj` and record it. `InfVerif` clean.
2. `HwFindAdapter` signature: with `HW_INITIALIZATION_DATA` +
   `STOR_FEATURE_VIRTUAL_MINIPORT` (Windows 8+), confirm StorPort
   calls the six-argument form used here, not the pre-Windows-8
   seven-argument `VirtualHwStorFindAdapter` form.
3. Driver loads test-signed in the VM; adapter appears as a
   virtual-bus SCSI adapter (INF `BusType=0xE`), not Fibre
   Channel; exactly one LUN enumerates.
4. `cdrom.sys` claims the LUN from the INQUIRY fallback with no
   service running; drive letter appears as an empty optical
   drive; TEST UNIT READY returns medium-not-present, no hangs,
   no repeated error storms in the event log.
5. `MapBuffers = STOR_MAP_ALL_BUFFERS_INCLUDING_READ_WRITE`
   really yields system-VA `DataBuffer` for READ/WRITE SRBs, and
   `NeedPhysicalAddresses = FALSE` is accepted for a virtual
   miniport.
6. PnP/power SRB handling (currently bare success), adapter
   stop/restart, surprise removal, and `HwCompleteServiceIrp`
   semantics; Driver Verifier (standard + StorPort rules) clean
   across install/start/stop/remove cycles.
7. With a stub service: HELLO/TRANSACT/BYE round-trip, session
   takeover after killing the service mid-command, abort/reset
   during a WRITE, queue-full behaviour, malformed-response
   handling. Then the real emulator service and Phase 5 client
   matrix (Explorer mastered burn, IMAPI, ImgBurn).

## Open rulings

Signing budget/organisation, ARM64, multiple drives, and service
model (always-on service vs app-started helper) remain Fred's
calls (`docs/driver-architecture.md` §11). This skeleton assumes
one drive, x64, C shim, and whichever service model — the protocol
does not depend on that choice.
