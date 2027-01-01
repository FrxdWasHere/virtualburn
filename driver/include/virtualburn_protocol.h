/*
 * VirtualBurn kernel <-> user-mode service protocol.
 *
 * SPDX-License-Identifier: CC0-1.0
 *
 * This header is the single documented contract between the StorPort
 * virtual miniport in driver/src and the future user-mode emulator
 * service (Phase 4, not in this directory).  The service is expected
 * to be Rust; it mirrors these layouts field by field rather than
 * including this header, so every offset below is part of the ABI.
 * Do not reorder fields without bumping VB_PROTOCOL_VERSION.
 *
 * Transport
 * ---------
 * The service opens the root-enumerated adapter device
 * (Root\VirtualBurn; see driver/README.md for discovery) and sends
 * IOCTL_MINIPORT_PROCESS_SERVICE_IRP (METHOD_BUFFERED, defined in
 * ntddscsi.h).  StorPort delivers each such IRP to the miniport's
 * HwStorProcessServiceRequest callback at PASSIVE_LEVEL.  The
 * SystemBuffer carries one of the structures below; the operation is
 * selected by the Op field, not by a private IOCTL code, because
 * StorPort only forwards the sanctioned service IOCTL to a virtual
 * miniport.
 *
 * Inverted calls
 * --------------
 * The driver never initiates contact.  The service keeps one or two
 * VB_OP_TRANSACT IRPs posted (pending) at all times.  Each TRANSACT
 * buffer does double duty:
 *
 *   - on the way in  (service -> driver) it carries the response to
 *     the previously dispatched command, identified by RequestId
 *     (RequestId == 0 means "no response, this is a fresh slot");
 *   - on the way out (driver -> service) the driver completes the
 *     IRP with the next SCSI command to execute: CDB, addressing,
 *     data-out payload (for WRITE-like commands) and the data-in
 *     capacity the response may use.
 *
 * The driver completes a TRANSACT IRP only when it has a command to
 * hand over (or when the session/adapter is going away, with an
 * error status).  The service executes the command against the
 * Phase 3 MMC emulator and posts the next TRANSACT carrying the
 * response.  Exactly one command is in flight at a time in this
 * skeleton: optical writes are sequential and must reach the
 * emulator in CDB order, and a single in-flight slot makes that
 * ordering trivially true.  RequestId is monotonically increasing,
 * so a future service that executes in RequestId order could allow
 * the driver to pipeline; that is deliberately not done yet.
 *
 * Session lifecycle
 * -----------------
 * VB_OP_HELLO opens the single service session and returns a
 * SessionId plus the transfer limits.  Only one session may exist;
 * a second HELLO is refused with STATUS_DEVICE_BUSY unless the
 * recorded session process has exited, in which case the stale
 * session is torn down and the new HELLO succeeds.  HELLO is also
 * refused BUSY while a previous session is still draining; the
 * service retries HELLO with a small delay rather than treating
 * BUSY as fatal.  TRANSACT and
 * VB_OP_BYE must carry the SessionId and come from the same process
 * that sent HELLO.  BYE (or adapter stop/removal, or cancellation
 * of the parked TRANSACT IRPs) ends the session; every queued or
 * in-flight SRB is then failed cleanly rather than left hanging.
 * If the service simply dies, its pending IRPs are cancelled by the
 * I/O manager and the next HELLO takes over as described above.
 *
 * Failure semantics the service must expect
 * -----------------------------------------
 * - A TRANSACT IRP may complete with STATUS_CANCELLED or
 *   STATUS_DEVICE_NOT_READY when the adapter stops or the session
 *   is torn down.  The service response is to re-HELLO and resume
 *   posting TRANSACT IRPs; it must not assume the disc state the
 *   driver saw, because the driver keeps no disc state at all.
 * - A response whose RequestId matches no in-flight command (for
 *   example because StorPort aborted or reset the SRB while the
 *   service was executing it) is discarded by the driver; the
 *   TRANSACT slot is still accepted for the next command.
 * - Structurally invalid responses (lengths beyond the buffers,
 *   data returned for a data-out command, sense data with GOOD
 *   status, unknown ScsiStatus) fail the matching SRB with an
 *   internal-error sense and the TRANSACT IRP itself is completed
 *   with STATUS_INVALID_PARAMETER without being parked.  The
 *   service must post a fresh TRANSACT to keep the channel alive.
 *
 * Sizes and limits
 * ----------------
 * VB_MAX_DATA_LENGTH bounds one SRB data transfer and therefore the
 * payload after VB_TRANSACT in both directions.  The miniport
 * advertises the same value as MaximumTransferLength, so StorPort
 * splits larger client transfers before they reach the driver.  A
 * TRANSACT IRP whose output buffer is smaller than
 * sizeof(VB_TRANSACT) + VB_MAX_DATA_LENGTH is rejected up front
 * with STATUS_BUFFER_TOO_SMALL, before any response it carries is
 * consumed, so the service can repost the same response in a
 * correctly sized buffer.
 *
 * This protocol was designed for VirtualBurn from the documented
 * StorPort virtual-miniport service-IRP mechanism.  No code or
 * protocol layout was copied from WinSpd, WinCDEmu, Dokan or any
 * other GPL/LGPL project; those are architecture references only
 * (see docs/driver-architecture.md section 5).
 */

#ifndef VIRTUALBURN_PROTOCOL_H
#define VIRTUALBURN_PROTOCOL_H

/*
 * Include order: kernel code includes <ntddk.h>/<storport.h> first,
 * user-mode C includes <windows.h> first; both provide ULONG,
 * ULONGLONG and UCHAR.  A Rust service mirrors the layouts manually.
 */

#define VB_PROTOCOL_MAGIC   0x4E524256UL /* bytes 'V','B','R','N' LE */
#define VB_PROTOCOL_VERSION 1UL

#define VB_MAX_CDB_LENGTH   16UL
#define VB_MAX_SENSE_LENGTH 32UL
#define VB_MAX_DATA_LENGTH  (256UL * 1024UL)

#define VB_OP_HELLO    1UL
#define VB_OP_TRANSACT 2UL
#define VB_OP_BYE      3UL

/* Command direction flags (driver -> service, VB_TRANSACT.Flags). */
#define VB_FLAG_DATA_IN  0x00000001UL /* service returns DataLength bytes */
#define VB_FLAG_DATA_OUT 0x00000002UL /* payload after header is data-out */

/*
 * Common prefix of every message.  Offsets: Magic 0, Version 4,
 * Op 8, SessionId 12; size 16.
 */
typedef struct _VB_PROTOCOL_HEADER {
    ULONG Magic;     /* VB_PROTOCOL_MAGIC */
    ULONG Version;   /* VB_PROTOCOL_VERSION */
    ULONG Op;        /* VB_OP_* */
    ULONG SessionId; /* 0 in HELLO request; assigned by driver */
} VB_PROTOCOL_HEADER, *PVB_PROTOCOL_HEADER;

/*
 * HELLO request and response (same buffer, METHOD_BUFFERED).
 * Request: header with Op=VB_OP_HELLO, SessionId=0, rest zero.
 * Response: SessionId assigned, limits filled in.
 * Offsets: Header 0, MaxDataLength 16, MaxCdbLength 20,
 * MaxSenseLength 24, Reserved 28; size 32.
 */
typedef struct _VB_HELLO {
    VB_PROTOCOL_HEADER Header;
    ULONG MaxDataLength;  /* VB_MAX_DATA_LENGTH */
    ULONG MaxCdbLength;   /* VB_MAX_CDB_LENGTH */
    ULONG MaxSenseLength; /* VB_MAX_SENSE_LENGTH */
    ULONG Reserved;       /* must be zero */
} VB_HELLO, *PVB_HELLO;

/*
 * TRANSACT message.  The payload (DataLength bytes) immediately
 * follows the structure in the same SystemBuffer.
 *
 * Service -> driver (response half):
 *   RequestId   command being answered, or 0 for a fresh slot
 *   ScsiStatus  0x00 GOOD, 0x02 CHECK CONDITION, 0x08 BUSY
 *   DataLength  data-in bytes in payload (0 unless the command was
 *               VB_FLAG_DATA_IN; never more than its DataCapacity)
 *   SenseLength/Sense  fixed-format sense, only with CHECK
 *               CONDITION, at most VB_MAX_SENSE_LENGTH bytes
 *   Flags, Cdb*, PathId/TargetId/Lun, DataCapacity: ignored
 *
 * Driver -> service (command half, on IRP completion):
 *   RequestId   new nonzero command identifier
 *   Flags       VB_FLAG_DATA_IN / VB_FLAG_DATA_OUT / neither
 *   CdbLength/Cdb  the CDB, CdbLength significant bytes (6..16)
 *   PathId/TargetId/Lun  always 0/0/0 in this skeleton (one LUN)
 *   DataLength  data-out bytes in payload (VB_FLAG_DATA_OUT only)
 *   DataCapacity  SRB data buffer size; the response DataLength
 *               must not exceed it
 *   SenseLength/Sense/ScsiStatus: zero
 *
 * Offsets: Header 0, RequestId 16, Flags 24, CdbLength 28, Cdb 32,
 * PathId 48, TargetId 49, Lun 50, Reserved0 51, DataLength 52,
 * DataCapacity 56, SenseLength 60, Sense 64, ScsiStatus 96,
 * Reserved1 97; size 104.
 */
typedef struct _VB_TRANSACT {
    VB_PROTOCOL_HEADER Header;
    ULONGLONG RequestId;
    ULONG Flags;
    ULONG CdbLength;
    UCHAR Cdb[VB_MAX_CDB_LENGTH];
    UCHAR PathId;
    UCHAR TargetId;
    UCHAR Lun;
    UCHAR Reserved0; /* must be zero */
    ULONG DataLength;
    ULONG DataCapacity;
    ULONG SenseLength;
    UCHAR Sense[VB_MAX_SENSE_LENGTH];
    UCHAR ScsiStatus;
    UCHAR Reserved1[3]; /* must be zero */
} VB_TRANSACT, *PVB_TRANSACT;

/* BYE is just the common header with Op=VB_OP_BYE. */

#if defined(_Static_assert) || (defined(__STDC_VERSION__) && (__STDC_VERSION__ >= 201112L))
_Static_assert(sizeof(VB_PROTOCOL_HEADER) == 16, "VB_PROTOCOL_HEADER ABI size");
_Static_assert(sizeof(VB_HELLO) == 32, "VB_HELLO ABI size");
_Static_assert(sizeof(VB_TRANSACT) == 104, "VB_TRANSACT ABI size");
#endif

#endif /* VIRTUALBURN_PROTOCOL_H */
