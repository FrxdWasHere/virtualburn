/*
 * VirtualBurn StorPort virtual miniport (Phase 4 skeleton).
 *
 * SPDX-License-Identifier: CC0-1.0
 *
 * UNCOMPILED / UNTESTED: this file was written on a machine with no
 * Windows Driver Kit, against docs/driver-architecture.md and the
 * documented StorPort virtual-miniport interface.  It has never
 * been compiled, loaded, or run.  Treat every StorPort contract
 * detail as a hypothesis to verify in a VM with WinDbg and Driver
 * Verifier (checklist in driver/README.md).  Driver signing is
 * unruled; test-signing in a disposable VM is the only load path
 * contemplated until Fred rules otherwise.
 *
 * The miniport is a thin shim:
 *   - presents one root-enumerated adapter with one CD-ROM LUN;
 *   - validates SRB/CDB/buffer shapes strictly;
 *   - forwards EXECUTE_SCSI commands to the user-mode emulator
 *     service via IOCTL_MINIPORT_PROCESS_SERVICE_IRP inverted
 *     calls (include/virtualburn_protocol.h);
 *   - fails SRBs cleanly when no service session exists, except
 *     for a transport-level INQUIRY / REPORT LUNS fallback so
 *     cdrom.sys can claim the LUN before the service starts.
 * No disc, media, or MMC state lives in kernel.
 *
 * Original code written for VirtualBurn.  No GPL/LGPL code copied.
 */

#include "virtualburn.h"

/* ------------------------------------------------------------------ */
/* Prototypes (types from storport.h)                                  */
/* ------------------------------------------------------------------ */

DRIVER_INITIALIZE DriverEntry;
static HW_FIND_ADAPTER VbHwFindAdapter;
static HW_INITIALIZE VbHwInitialize;
static HW_STARTIO VbHwStartIo;
static HW_INTERRUPT VbHwInterrupt;
static HW_RESET_BUS VbHwResetBus;
static HW_ADAPTER_CONTROL VbHwAdapterControl;
static HW_FREE_ADAPTER_RESOURCES VbHwFreeAdapterResources;
static HW_PROCESS_SERVICE_REQUEST VbHwProcessServiceRequest;
static HW_COMPLETE_SERVICE_IRP VbHwCompleteServiceIrp;

static VOID VbEnsureInitialized(_Inout_ PVB_DEVICE_EXTENSION DevExt);
static VOID VbTryDispatch(_Inout_ PVB_DEVICE_EXTENSION DevExt);
static VOID VbEndSession(_Inout_ PVB_DEVICE_EXTENSION DevExt,
                         _In_ ULONG ExpectedSessionId,
                         _In_ UCHAR SrbStatus,
                         _In_ NTSTATUS ServiceIrpStatus);

/* ------------------------------------------------------------------ */
/* Small helpers                                                       */
/* ------------------------------------------------------------------ */

static VOID
VbEnsureInitialized(_Inout_ PVB_DEVICE_EXTENSION DevExt)
{
    /*
     * Called from FindAdapter/Initialize, which StorPort serialises
     * during adapter start; the device extension arrives zeroed on
     * first allocation and persists across PnP stop/start, so only
     * initialise once and never wipe a live session here.
     */
    if (!DevExt->Initialized) {
        KeInitializeSpinLock(&DevExt->Lock);
        InitializeListHead(&DevExt->QueuedSrbs);
        InitializeListHead(&DevExt->ServiceIrps);
        DevExt->NextRequestId = 1;
        DevExt->NextSessionId = 1;
        DevExt->Initialized = TRUE;
    }
}

/* Build an 18-byte fixed-format sense block. */
static VOID
VbBuildSense(_Out_writes_bytes_(18) PUCHAR Sense,
             _In_ UCHAR SenseKey,
             _In_ UCHAR Asc,
             _In_ UCHAR Ascq)
{
    RtlZeroMemory(Sense, 18);
    Sense[0] = 0x70;        /* current error, fixed format */
    Sense[2] = SenseKey;
    Sense[7] = 10;          /* additional length: 18 - 8 */
    Sense[12] = Asc;
    Sense[13] = Ascq;
}

/*
 * Complete one SRB.  Never call with DevExt->Lock held:
 * StorPortNotification(RequestComplete) may re-enter StartIo.
 * Sense may be NULL when SenseLength is 0.
 */
static VOID
VbCompleteSrb(_Inout_ PVB_DEVICE_EXTENSION DevExt,
              _Inout_ PSCSI_REQUEST_BLOCK Srb,
              _In_ UCHAR SrbStatus,
              _In_ UCHAR ScsiStatus,
              _In_ ULONG Transferred,
              _In_reads_bytes_opt_(SenseLength) const UCHAR *Sense,
              _In_ ULONG SenseLength)
{
    Srb->SrbStatus = SrbStatus;
    Srb->ScsiStatus = ScsiStatus;

    if (Srb->Function == SRB_FUNCTION_EXECUTE_SCSI) {
        Srb->DataTransferLength = Transferred;
        if (ScsiStatus == SCSISTAT_CHECK_CONDITION &&
            Sense != NULL && SenseLength > 0 &&
            Srb->SenseInfoBuffer != NULL &&
            Srb->SenseInfoBufferLength > 0) {
            ULONG CopyLength = SenseLength;
            if (CopyLength > Srb->SenseInfoBufferLength) {
                CopyLength = Srb->SenseInfoBufferLength;
            }
            RtlCopyMemory(Srb->SenseInfoBuffer, Sense, CopyLength);
            Srb->SrbStatus |= SRB_STATUS_AUTOSENSE_VALID;
        }
    }

    StorPortNotification(RequestComplete, DevExt, Srb);
}

/* Fail an EXECUTE_SCSI SRB with CHECK CONDITION and fixed sense. */
static VOID
VbFailSrbWithSense(_Inout_ PVB_DEVICE_EXTENSION DevExt,
                   _Inout_ PSCSI_REQUEST_BLOCK Srb,
                   _In_ UCHAR SenseKey,
                   _In_ UCHAR Asc,
                   _In_ UCHAR Ascq)
{
    UCHAR Sense[18];
    VbBuildSense(Sense, SenseKey, Asc, Ascq);
    VbCompleteSrb(DevExt, Srb, SRB_STATUS_ERROR,
                  SCSISTAT_CHECK_CONDITION, 0, Sense, sizeof(Sense));
}

/*
 * Remove every queued SRB (and optionally the in-flight SRB) and
 * complete them with the given SRB status.  When UseSense is TRUE
 * the completions are CHECK CONDITION with the supplied sense
 * instead (used for "service went away" = medium not present).
 * Returns the number completed.  Lock must not be held on entry.
 */
static ULONG
VbDrainSrbs(_Inout_ PVB_DEVICE_EXTENSION DevExt,
            _In_ BOOLEAN IncludeInflight,
            _In_ UCHAR SrbStatus,
            _In_ BOOLEAN UseSense,
            _In_ UCHAR SenseKey,
            _In_ UCHAR Asc,
            _In_ UCHAR Ascq)
{
    LIST_ENTRY LocalList;
    PSCSI_REQUEST_BLOCK Inflight = NULL;
    ULONG Completed = 0;
    KIRQL OldIrql;

    InitializeListHead(&LocalList);

    KeAcquireSpinLock(&DevExt->Lock, &OldIrql);
    while (!IsListEmpty(&DevExt->QueuedSrbs)) {
        PLIST_ENTRY Entry = RemoveHeadList(&DevExt->QueuedSrbs);
        InsertTailList(&LocalList, Entry);
    }
    DevExt->QueuedSrbCount = 0;
    if (IncludeInflight && DevExt->InflightSrb != NULL) {
        Inflight = DevExt->InflightSrb;
        DevExt->InflightSrb = NULL;
        DevExt->InflightRequestId = 0;
    }
    KeReleaseSpinLock(&DevExt->Lock, OldIrql);

    while (!IsListEmpty(&LocalList)) {
        PLIST_ENTRY Entry = RemoveHeadList(&LocalList);
        PVB_SRB_EXTENSION Ext =
            CONTAINING_RECORD(Entry, VB_SRB_EXTENSION, Link);
        PSCSI_REQUEST_BLOCK Srb = Ext->Srb;
        if (UseSense) {
            VbFailSrbWithSense(DevExt, Srb, SenseKey, Asc, Ascq);
        } else {
            VbCompleteSrb(DevExt, Srb, SrbStatus, SCSISTAT_GOOD, 0,
                          NULL, 0);
        }
        Completed++;
    }
    if (Inflight != NULL) {
        if (UseSense) {
            VbFailSrbWithSense(DevExt, Inflight, SenseKey, Asc, Ascq);
        } else {
            VbCompleteSrb(DevExt, Inflight, SrbStatus, SCSISTAT_GOOD,
                          0, NULL, 0);
        }
        Completed++;
    }
    return Completed;
}

/* ------------------------------------------------------------------ */
/* Service IRP queueing, cancellation, dispatch                        */
/* ------------------------------------------------------------------ */

/*
 * Cancel routine for parked TRANSACT IRPs.  Runs when the service
 * process exits or cancels its overlapped I/O.  The IRP may already
 * have been claimed for dispatch (removed from the list); in that
 * case the claim path saw IoSetCancelRoutine return NULL and left
 * completion to us, so complete unconditionally once removed (or
 * confirmed absent).
 */
static VOID
VbCancelServiceIrp(_In_ PDEVICE_OBJECT DeviceObject, _Inout_ PIRP Irp)
{
    PVB_DEVICE_EXTENSION DevExt =
        (PVB_DEVICE_EXTENSION)Irp->Tail.Overlay.DriverContext[0];
    PLIST_ENTRY Entry;
    KIRQL OldIrql;

    UNREFERENCED_PARAMETER(DeviceObject);

    KeAcquireSpinLock(&DevExt->Lock, &OldIrql);
    for (Entry = DevExt->ServiceIrps.Flink;
         Entry != &DevExt->ServiceIrps;
         Entry = Entry->Flink) {
        if (Entry == &Irp->Tail.Overlay.ListEntry) {
            RemoveEntryList(Entry);
            DevExt->ServiceIrpCount--;
            break;
        }
    }
    KeReleaseSpinLock(&DevExt->Lock, OldIrql);

    Irp->IoStatus.Status = STATUS_CANCELLED;
    Irp->IoStatus.Information = 0;
    StorPortCompleteServiceIrp(DevExt, Irp);
}

/*
 * Park a TRANSACT IRP for the next command.  Returns TRUE if the
 * IRP was queued (caller should then call VbTryDispatch); FALSE if
 * cancellation already owns/completed it (caller must not touch
 * the IRP again).
 */
static BOOLEAN
VbQueueServiceIrp(_Inout_ PVB_DEVICE_EXTENSION DevExt, _Inout_ PIRP Irp)
{
    KIRQL OldIrql;

    Irp->Tail.Overlay.DriverContext[0] = DevExt;
    IoMarkIrpPending(Irp);

    KeAcquireSpinLock(&DevExt->Lock, &OldIrql);
    (VOID)IoSetCancelRoutine(Irp, VbCancelServiceIrp);
    if (Irp->Cancel) {
        /*
         * Cancellation raced with queueing.  If we can still clear
         * the routine, nobody else will complete the IRP and we do
         * it here; if clearing returns NULL the cancel routine is
         * already running and owns completion.
         */
        PDRIVER_CANCEL Previous = IoSetCancelRoutine(Irp, NULL);
        KeReleaseSpinLock(&DevExt->Lock, OldIrql);
        if (Previous != NULL) {
            Irp->IoStatus.Status = STATUS_CANCELLED;
            Irp->IoStatus.Information = 0;
            StorPortCompleteServiceIrp(DevExt, Irp);
        }
        return FALSE;
    }
    InsertTailList(&DevExt->ServiceIrps,
                   &Irp->Tail.Overlay.ListEntry);
    DevExt->ServiceIrpCount++;
    KeReleaseSpinLock(&DevExt->Lock, OldIrql);
    return TRUE;
}

/*
 * Complete every parked service IRP with the given status (adapter
 * stop/removal, session teardown).  IRPs whose cancellation is
 * already in flight are left to the cancel routine.
 */
static VOID
VbDrainServiceIrps(_Inout_ PVB_DEVICE_EXTENSION DevExt,
                   _In_ NTSTATUS Status)
{
    LIST_ENTRY LocalList;
    KIRQL OldIrql;

    InitializeListHead(&LocalList);

    KeAcquireSpinLock(&DevExt->Lock, &OldIrql);
    while (!IsListEmpty(&DevExt->ServiceIrps)) {
        PLIST_ENTRY Entry = RemoveHeadList(&DevExt->ServiceIrps);
        PIRP Irp = CONTAINING_RECORD(Entry, IRP, Tail.Overlay.ListEntry);
        DevExt->ServiceIrpCount--;
        if (IoSetCancelRoutine(Irp, NULL) != NULL) {
            InsertTailList(&LocalList, Entry); /* we own completion */
        }
        /* else: cancel routine owns it; do not touch the IRP. */
    }
    KeReleaseSpinLock(&DevExt->Lock, OldIrql);

    while (!IsListEmpty(&LocalList)) {
        PLIST_ENTRY Entry = RemoveHeadList(&LocalList);
        PIRP Irp = CONTAINING_RECORD(Entry, IRP, Tail.Overlay.ListEntry);
        Irp->IoStatus.Status = Status;
        Irp->IoStatus.Information = 0;
        StorPortCompleteServiceIrp(DevExt, Irp);
    }
}

/*
 * Hand the head queued SRB to a parked TRANSACT IRP, if both exist
 * and no command is already in flight (single in-flight slot: see
 * protocol header for the ordering rationale).
 *
 * The command buffer is filled while holding the spinlock.  That
 * includes copying up to VB_MAX_DATA_LENGTH of data-out payload,
 * which is deliberately simple rather than fast: it guarantees an
 * abort/reset on another CPU cannot complete the SRB (and release
 * its DataBuffer) underneath the copy.  A staging buffer would
 * remove the long lock hold; measure in the VM before optimising.
 */
static VOID
VbTryDispatch(_Inout_ PVB_DEVICE_EXTENSION DevExt)
{
    KIRQL OldIrql;

    for (;;) {
        PIRP Irp;
        PVB_SRB_EXTENSION Ext;
        PSCSI_REQUEST_BLOCK Srb;
        PVB_TRANSACT Msg;
        ULONG DataOutLength = 0;
        ULONG Flags = 0;

        KeAcquireSpinLock(&DevExt->Lock, &OldIrql);

        if (DevExt->Stopping || DevExt->SessionId == 0 ||
            DevExt->InflightSrb != NULL ||
            IsListEmpty(&DevExt->QueuedSrbs) ||
            IsListEmpty(&DevExt->ServiceIrps)) {
            KeReleaseSpinLock(&DevExt->Lock, OldIrql);
            return;
        }

        /* Claim the head service IRP first. */
        {
            PLIST_ENTRY Entry = RemoveHeadList(&DevExt->ServiceIrps);
            Irp = CONTAINING_RECORD(Entry, IRP, Tail.Overlay.ListEntry);
            DevExt->ServiceIrpCount--;
            if (IoSetCancelRoutine(Irp, NULL) == NULL) {
                /* Cancel routine owns this IRP; try the next one. */
                KeReleaseSpinLock(&DevExt->Lock, OldIrql);
                continue;
            }
        }

        /* Claim the head SRB and mark it in flight. */
        {
            PLIST_ENTRY Entry = RemoveHeadList(&DevExt->QueuedSrbs);
            Ext = CONTAINING_RECORD(Entry, VB_SRB_EXTENSION, Link);
            DevExt->QueuedSrbCount--;
        }
        Srb = Ext->Srb;
        Ext->RequestId = DevExt->NextRequestId++;
        if (DevExt->NextRequestId == 0) {
            DevExt->NextRequestId = 1; /* 0 means "no response" */
        }
        DevExt->InflightSrb = Srb;
        DevExt->InflightRequestId = Ext->RequestId;

        if ((Srb->SrbFlags & SRB_FLAGS_DATA_IN) != 0) {
            Flags |= VB_FLAG_DATA_IN;
        }
        if ((Srb->SrbFlags & SRB_FLAGS_DATA_OUT) != 0) {
            Flags |= VB_FLAG_DATA_OUT;
            DataOutLength = Ext->OriginalDataTransferLength;
        }

        /*
         * Output buffer size was validated when the TRANSACT IRP
         * arrived (>= sizeof(VB_TRANSACT) + VB_MAX_DATA_LENGTH)
         * and DataOutLength <= VB_MAX_DATA_LENGTH was validated in
         * StartIo, so this fill cannot overrun the SystemBuffer.
         */
        Msg = (PVB_TRANSACT)Irp->AssociatedIrp.SystemBuffer;
        RtlZeroMemory(Msg, sizeof(*Msg));
        Msg->Header.Magic = VB_PROTOCOL_MAGIC;
        Msg->Header.Version = VB_PROTOCOL_VERSION;
        Msg->Header.Op = VB_OP_TRANSACT;
        Msg->Header.SessionId = DevExt->SessionId;
        Msg->RequestId = Ext->RequestId;
        Msg->Flags = Flags;
        Msg->CdbLength = Srb->CdbLength;
        RtlCopyMemory(Msg->Cdb, Srb->Cdb, Srb->CdbLength);
        Msg->PathId = Srb->PathId;
        Msg->TargetId = Srb->TargetId;
        Msg->Lun = Srb->Lun;
        Msg->DataLength = DataOutLength;
        Msg->DataCapacity = Ext->OriginalDataTransferLength;
        if (DataOutLength > 0) {
            RtlCopyMemory((PUCHAR)(Msg + 1), Srb->DataBuffer,
                          DataOutLength);
        }

        KeReleaseSpinLock(&DevExt->Lock, OldIrql);

        Irp->IoStatus.Status = STATUS_SUCCESS;
        Irp->IoStatus.Information = sizeof(*Msg) + DataOutLength;
        StorPortCompleteServiceIrp(DevExt, Irp);
        return; /* one in flight; next dispatch on its response */
    }
}

/*
 * Tear down the service session: forget the session process, fail
 * queued and in-flight SRBs as "medium not present" (or with the
 * supplied SRB status when SrbStatus != 0), and complete parked
 * service IRPs with ServiceIrpStatus.  Safe to call when no
 * session exists.  Lock must not be held on entry.
 *
 * ExpectedSessionId, when nonzero, limits the teardown to that
 * session: if a different session has already replaced it, this
 * call does nothing, so a slow BYE/takeover cannot kill its
 * successor.  While a teardown drains, SessionTeardown refuses
 * new HELLOs with STATUS_DEVICE_BUSY for the same reason; the
 * service retries HELLO, per the protocol header.
 */
static VOID
VbEndSession(_Inout_ PVB_DEVICE_EXTENSION DevExt,
             _In_ ULONG ExpectedSessionId,
             _In_ UCHAR SrbStatus,
             _In_ NTSTATUS ServiceIrpStatus)
{
    PEPROCESS ProcessToDeref = NULL;
    KIRQL OldIrql;

    KeAcquireSpinLock(&DevExt->Lock, &OldIrql);
    if (DevExt->SessionTeardown ||
        (ExpectedSessionId != 0 &&
         DevExt->SessionId != ExpectedSessionId)) {
        KeReleaseSpinLock(&DevExt->Lock, OldIrql);
        return;
    }
    DevExt->SessionTeardown = TRUE;
    ProcessToDeref = DevExt->SessionProcess;
    DevExt->SessionProcess = NULL;
    DevExt->SessionId = 0;
    KeReleaseSpinLock(&DevExt->Lock, OldIrql);

    if (SrbStatus != 0) {
        (VOID)VbDrainSrbs(DevExt, TRUE, SrbStatus, FALSE, 0, 0, 0);
    } else {
        (VOID)VbDrainSrbs(DevExt, TRUE, SRB_STATUS_ERROR, TRUE,
                          SCSI_SENSE_NOT_READY, 0x3A, 0x00);
    }
    VbDrainServiceIrps(DevExt, ServiceIrpStatus);

    KeAcquireSpinLock(&DevExt->Lock, &OldIrql);
    DevExt->SessionTeardown = FALSE;
    KeReleaseSpinLock(&DevExt->Lock, OldIrql);

    if (ProcessToDeref != NULL) {
        ObDereferenceObject(ProcessToDeref);
    }
}

/* ------------------------------------------------------------------ */
/* CDB validation and the no-service fallback                          */
/* ------------------------------------------------------------------ */

/*
 * Minimum CDB length for an opcode.  Known MMC opcodes (the Phase 3
 * emulator surface in docs/mmc-emulator.md) use their real lengths;
 * unknown opcodes fall back to the SCSI group length and are still
 * forwarded, so the emulator - not the kernel - produces the
 * "invalid command operation code" sense.  The kernel only refuses
 * CDBs too short to contain the fields their opcode defines.
 */
static ULONG
VbMinimumCdbLength(_In_ UCHAR Opcode)
{
    switch (Opcode) {
    /* 6-byte commands */
    case 0x00: /* TEST UNIT READY */
    case 0x03: /* REQUEST SENSE */
    case 0x04: /* FORMAT UNIT */
    case 0x12: /* INQUIRY */
    case 0x15: /* MODE SELECT (6) */
    case 0x1A: /* MODE SENSE (6) */
    case 0x1B: /* START STOP UNIT */
    case 0x1E: /* PREVENT/ALLOW MEDIUM REMOVAL */
        return 6;
    /* 10-byte commands */
    case 0x23: /* READ FORMAT CAPACITIES */
    case 0x25: /* READ CAPACITY (10) */
    case 0x28: /* READ (10) */
    case 0x2A: /* WRITE (10) */
    case 0x2B: /* SEEK (10) */
    case 0x2F: /* VERIFY (10) */
    case 0x35: /* SYNCHRONIZE CACHE (10) */
    case 0x43: /* READ TOC/PMA/ATIP */
    case 0x46: /* GET CONFIGURATION */
    case 0x4A: /* GET EVENT STATUS NOTIFICATION */
    case 0x51: /* READ DISC INFORMATION */
    case 0x52: /* READ TRACK INFORMATION */
    case 0x53: /* RESERVE TRACK */
    case 0x54: /* SEND OPC INFORMATION */
    case 0x55: /* MODE SELECT (10) */
    case 0x5A: /* MODE SENSE (10) */
    case 0x5B: /* CLOSE TRACK/SESSION */
    case 0x5C: /* READ BUFFER CAPACITY */
    case 0x5D: /* SEND CUE SHEET */
        return 10;
    /* 12-byte commands */
    case 0xA0: /* REPORT LUNS */
    case 0xA1: /* BLANK */
    case 0xA8: /* READ (12) */
    case 0xAA: /* WRITE (12) */
    case 0xAC: /* GET PERFORMANCE */
    case 0xAD: /* READ DISC STRUCTURE */
    case 0xB6: /* SET STREAMING */
    case 0xBB: /* SET CD SPEED */
    case 0xBE: /* READ CD */
        return 12;
    default:
        break;
    }

    if (Opcode < 0x20) {
        return 6;  /* group 0 */
    }
    if (Opcode < 0x60) {
        return 10; /* groups 1 and 2 */
    }
    if (Opcode >= 0x80 && Opcode < 0xA0) {
        return 16; /* group 4 */
    }
    if (Opcode >= 0xA0 && Opcode < 0xC0) {
        return 12; /* group 5 */
    }
    return 6;      /* vendor-specific / reserved: floor only */
}

/*
 * Validate an EXECUTE_SCSI SRB's shape.  Returns TRUE when the SRB
 * may be forwarded (or answered by the fallback); on FALSE the SRB
 * has already been completed with a clean failure.
 */
static BOOLEAN
VbValidateExecuteSrb(_Inout_ PVB_DEVICE_EXTENSION DevExt,
                     _Inout_ PSCSI_REQUEST_BLOCK Srb)
{
    BOOLEAN DataIn = (Srb->SrbFlags & SRB_FLAGS_DATA_IN) != 0;
    BOOLEAN DataOut = (Srb->SrbFlags & SRB_FLAGS_DATA_OUT) != 0;

    if (Srb->PathId != VB_PATH_ID || Srb->TargetId != VB_TARGET_ID ||
        Srb->Lun != VB_LUN) {
        VbCompleteSrb(DevExt, Srb, SRB_STATUS_NO_DEVICE,
                      SCSISTAT_GOOD, 0, NULL, 0);
        return FALSE;
    }

    if (Srb->CdbLength < 6 || Srb->CdbLength > VB_MAX_CDB_LENGTH ||
        Srb->CdbLength < VbMinimumCdbLength(Srb->Cdb[0])) {
        /* Illegal request / invalid field in CDB. */
        VbFailSrbWithSense(DevExt, Srb, SCSI_SENSE_ILLEGAL_REQUEST,
                           0x24, 0x00);
        return FALSE;
    }

    if (Srb->SrbExtension == NULL) {
        VbCompleteSrb(DevExt, Srb, SRB_STATUS_INVALID_REQUEST,
                      SCSISTAT_GOOD, 0, NULL, 0);
        return FALSE;
    }

    if (Srb->DataTransferLength > VB_MAX_DATA_LENGTH) {
        /*
         * MaximumTransferLength advertises VB_MAX_DATA_LENGTH, so
         * StorPort should split client transfers below this.  A
         * direct pass-through that exceeds it fails cleanly rather
         * than overflowing the service protocol buffer.
         */
        VbCompleteSrb(DevExt, Srb, SRB_STATUS_DATA_OVERRUN,
                      SCSISTAT_GOOD, 0, NULL, 0);
        return FALSE;
    }

    if (Srb->DataTransferLength > 0) {
        if (Srb->DataBuffer == NULL || DataIn == DataOut) {
            /* Buffer present but direction missing or ambiguous. */
            VbCompleteSrb(DevExt, Srb, SRB_STATUS_INVALID_REQUEST,
                          SCSISTAT_GOOD, 0, NULL, 0);
            return FALSE;
        }
    }
    /*
     * Zero-length transfers ignore the direction flags: class
     * drivers are not consistent about clearing them for no-data
     * commands, and there is no buffer to protect.
     */

    return TRUE;
}

/*
 * No-service fallback for standard INQUIRY.  Identity strings match
 * the Phase 3 emulator (docs/mmc-emulator.md) so the drive does not
 * change identity when the service starts: vendor "VIRTBURN",
 * product "VirtualBurn RW", revision "1.00", peripheral type 5
 * (CD-ROM), removable-media bit set - the combination cdrom.sys
 * claims.  EVPD pages are not synthesised in kernel; they fail
 * with invalid-field sense until the service is up.
 */
static VOID
VbFallbackInquiry(_Inout_ PVB_DEVICE_EXTENSION DevExt,
                  _Inout_ PSCSI_REQUEST_BLOCK Srb)
{
    UCHAR Inquiry[36];
    ULONG AllocationLength;
    ULONG TransferLength;

    if ((Srb->Cdb[1] & 0x01) != 0) { /* EVPD set */
        VbFailSrbWithSense(DevExt, Srb, SCSI_SENSE_ILLEGAL_REQUEST,
                           0x24, 0x00);
        return;
    }

    RtlZeroMemory(Inquiry, sizeof(Inquiry));
    Inquiry[0] = 0x05; /* peripheral device type: CD-ROM */
    Inquiry[1] = 0x80; /* removable medium */
    Inquiry[2] = 0x05; /* SPC-3-ish version claim; verify in VM */
    Inquiry[3] = 0x02; /* response data format */
    Inquiry[4] = (UCHAR)(sizeof(Inquiry) - 5); /* additional length */
    RtlCopyMemory(&Inquiry[8], "VIRTBURN", 8);
    RtlCopyMemory(&Inquiry[16], "VirtualBurn RW  ", 16);
    RtlCopyMemory(&Inquiry[32], "1.00", 4);

    AllocationLength = Srb->Cdb[4];
    TransferLength = sizeof(Inquiry);
    if (TransferLength > AllocationLength) {
        TransferLength = AllocationLength;
    }
    if (TransferLength > Srb->DataTransferLength) {
        TransferLength = Srb->DataTransferLength;
    }
    if (TransferLength > 0 && Srb->DataBuffer != NULL) {
        RtlCopyMemory(Srb->DataBuffer, Inquiry, TransferLength);
    }
    VbCompleteSrb(DevExt, Srb, SRB_STATUS_SUCCESS, SCSISTAT_GOOD,
                  TransferLength, NULL, 0);
}

/*
 * No-service fallback for REPORT LUNS: exactly one LUN (LUN 0).
 * Transport-level enumeration only; no disc state involved.
 */
static VOID
VbFallbackReportLuns(_Inout_ PVB_DEVICE_EXTENSION DevExt,
                     _Inout_ PSCSI_REQUEST_BLOCK Srb)
{
    UCHAR Response[16];
    ULONG AllocationLength;
    ULONG TransferLength;

    RtlZeroMemory(Response, sizeof(Response));
    Response[3] = 8; /* LUN list length: one 8-byte entry */
    /* Entry for LUN 0 is all zeros. */

    AllocationLength = ((ULONG)Srb->Cdb[6] << 24) |
                       ((ULONG)Srb->Cdb[7] << 16) |
                       ((ULONG)Srb->Cdb[8] << 8) |
                       (ULONG)Srb->Cdb[9];
    TransferLength = sizeof(Response);
    if (TransferLength > AllocationLength) {
        TransferLength = AllocationLength;
    }
    if (TransferLength > Srb->DataTransferLength) {
        TransferLength = Srb->DataTransferLength;
    }
    if (TransferLength > 0 && Srb->DataBuffer != NULL) {
        RtlCopyMemory(Srb->DataBuffer, Response, TransferLength);
    }
    VbCompleteSrb(DevExt, Srb, SRB_STATUS_SUCCESS, SCSISTAT_GOOD,
                  TransferLength, NULL, 0);
}

/* ------------------------------------------------------------------ */
/* HwStartIo                                                           */
/* ------------------------------------------------------------------ */

static BOOLEAN
VbHwStartIo(_In_ PVOID DeviceExtension, _In_ PSCSI_REQUEST_BLOCK Srb)
{
    PVB_DEVICE_EXTENSION DevExt = (PVB_DEVICE_EXTENSION)DeviceExtension;
    KIRQL OldIrql;

    if (DevExt == NULL || Srb == NULL) {
        return FALSE;
    }
    VbEnsureInitialized(DevExt);

    switch (Srb->Function) {
    case SRB_FUNCTION_EXECUTE_SCSI: {
        BOOLEAN HasSession;
        BOOLEAN Stopping;

        if (!VbValidateExecuteSrb(DevExt, Srb)) {
            break;
        }

        KeAcquireSpinLock(&DevExt->Lock, &OldIrql);
        HasSession = DevExt->SessionId != 0;
        Stopping = DevExt->Stopping;
        KeReleaseSpinLock(&DevExt->Lock, OldIrql);

        if (Stopping) {
            VbCompleteSrb(DevExt, Srb, SRB_STATUS_ABORTED,
                          SCSISTAT_GOOD, 0, NULL, 0);
            break;
        }

        if (!HasSession) {
            /*
             * Service absent: present an empty optical drive.
             * INQUIRY/REPORT LUNS are answered so the LUN exists;
             * everything else is medium-not-present.  No command
             * is queued waiting for a service that may never come.
             */
            if (Srb->Cdb[0] == SCSIOP_INQUIRY) {
                VbFallbackInquiry(DevExt, Srb);
            } else if (Srb->Cdb[0] == 0xA0) { /* REPORT LUNS */
                VbFallbackReportLuns(DevExt, Srb);
            } else {
                VbFailSrbWithSense(DevExt, Srb, SCSI_SENSE_NOT_READY,
                                   0x3A, 0x00);
            }
            break;
        }

        /* Queue for the service, bounded. */
        {
            PVB_SRB_EXTENSION Ext =
                (PVB_SRB_EXTENSION)Srb->SrbExtension;
            BOOLEAN Queued = FALSE;

            RtlZeroMemory(Ext, sizeof(*Ext));
            Ext->Srb = Srb;
            Ext->OriginalDataTransferLength = Srb->DataTransferLength;

            KeAcquireSpinLock(&DevExt->Lock, &OldIrql);
            if (DevExt->SessionId != 0 && !DevExt->Stopping &&
                DevExt->QueuedSrbCount < VB_MAX_QUEUED_SRBS) {
                InsertTailList(&DevExt->QueuedSrbs, &Ext->Link);
                DevExt->QueuedSrbCount++;
                Queued = TRUE;
            }
            KeReleaseSpinLock(&DevExt->Lock, OldIrql);

            if (!Queued) {
                /*
                 * Session ended under us, adapter stopping, or the
                 * queue is full: fail cleanly, never hang.
                 */
                VbCompleteSrb(DevExt, Srb, SRB_STATUS_BUSY,
                              SCSISTAT_BUSY, 0, NULL, 0);
                break;
            }
            StorPortNotification(NextRequest, DevExt);
            VbTryDispatch(DevExt);
            return TRUE;
        }
    }

    case SRB_FUNCTION_ABORT_COMMAND: {
        /*
         * Abort the SRB named by NextSrb if it is still ours.  If
         * it was already dispatched, the service may still answer;
         * that late response matches no in-flight RequestId and is
         * discarded by the TRANSACT path.
         */
        PSCSI_REQUEST_BLOCK Target = Srb->NextSrb;
        BOOLEAN Found = FALSE;

        if (Target != NULL) {
            PLIST_ENTRY Entry;
            KeAcquireSpinLock(&DevExt->Lock, &OldIrql);
            if (DevExt->InflightSrb == Target) {
                DevExt->InflightSrb = NULL;
                DevExt->InflightRequestId = 0;
                Found = TRUE;
            } else {
                for (Entry = DevExt->QueuedSrbs.Flink;
                     Entry != &DevExt->QueuedSrbs;
                     Entry = Entry->Flink) {
                    PVB_SRB_EXTENSION Ext = CONTAINING_RECORD(
                        Entry, VB_SRB_EXTENSION, Link);
                    if (Ext->Srb == Target) {
                        RemoveEntryList(Entry);
                        DevExt->QueuedSrbCount--;
                        Found = TRUE;
                        break;
                    }
                }
            }
            KeReleaseSpinLock(&DevExt->Lock, OldIrql);
        }
        if (Found) {
            VbCompleteSrb(DevExt, Target, SRB_STATUS_ABORTED,
                          SCSISTAT_GOOD, 0, NULL, 0);
        }
        VbCompleteSrb(DevExt, Srb, SRB_STATUS_SUCCESS, SCSISTAT_GOOD,
                      0, NULL, 0);
        /* A slot may have freed for the next queued command. */
        VbTryDispatch(DevExt);
        break;
    }

    case SRB_FUNCTION_RESET_BUS:
    case SRB_FUNCTION_RESET_DEVICE:
    case SRB_FUNCTION_RESET_LOGICAL_UNIT:
        (VOID)VbDrainSrbs(DevExt, TRUE, SRB_STATUS_BUS_RESET, FALSE,
                          0, 0, 0);
        VbCompleteSrb(DevExt, Srb, SRB_STATUS_SUCCESS, SCSISTAT_GOOD,
                      0, NULL, 0);
        break;

    case SRB_FUNCTION_SHUTDOWN:
    case SRB_FUNCTION_FLUSH:
        /*
         * CachesData is FALSE and the kernel holds no disc data;
         * durability is the service's SYNCHRONIZE CACHE contract.
         */
        VbCompleteSrb(DevExt, Srb, SRB_STATUS_SUCCESS, SCSISTAT_GOOD,
                      0, NULL, 0);
        break;

    case SRB_FUNCTION_PNP:
    case SRB_FUNCTION_POWER:
        /*
         * No hardware state to transition.  UNVERIFIED: whether
         * StorPort expects more than success here for a virtual
         * miniport is a VM bring-up item.
         */
        VbCompleteSrb(DevExt, Srb, SRB_STATUS_SUCCESS, SCSISTAT_GOOD,
                      0, NULL, 0);
        break;

    default:
        /* IO_CONTROL, WMI, CLAIM_DEVICE, ...: not supported. */
        VbCompleteSrb(DevExt, Srb, SRB_STATUS_INVALID_REQUEST,
                      SCSISTAT_GOOD, 0, NULL, 0);
        break;
    }

    StorPortNotification(NextRequest, DevExt);
    return TRUE;
}

/* ------------------------------------------------------------------ */
/* Service IRP handling (HwProcessServiceRequest, PASSIVE_LEVEL)       */
/* ------------------------------------------------------------------ */

static VOID
VbCompleteServiceIrp(_Inout_ PVB_DEVICE_EXTENSION DevExt,
                     _Inout_ PIRP Irp,
                     _In_ NTSTATUS Status,
                     _In_ ULONG_PTR Information)
{
    Irp->IoStatus.Status = Status;
    Irp->IoStatus.Information = Information;
    StorPortCompleteServiceIrp(DevExt, Irp);
}

static VOID
VbHandleHello(_Inout_ PVB_DEVICE_EXTENSION DevExt,
              _Inout_ PIRP Irp,
              _In_ ULONG InputLength,
              _In_ ULONG OutputLength)
{
    PVB_HELLO Msg = (PVB_HELLO)Irp->AssociatedIrp.SystemBuffer;
    PEPROCESS Requestor = IoGetRequestorProcess(Irp);
    ULONG Attempt;

    if (Requestor == NULL || InputLength < sizeof(VB_HELLO) ||
        OutputLength < sizeof(VB_HELLO) ||
        Msg->Header.SessionId != 0) {
        VbCompleteServiceIrp(DevExt, Irp, STATUS_INVALID_PARAMETER, 0);
        return;
    }

    ObReferenceObject(Requestor);

    for (Attempt = 0; Attempt < 4; Attempt++) {
        KIRQL OldIrql;
        PEPROCESS ExistingProcess = NULL;
        ULONG ExistingSessionId = 0;
        BOOLEAN StaleSession;

        KeAcquireSpinLock(&DevExt->Lock, &OldIrql);
        if (DevExt->Stopping) {
            KeReleaseSpinLock(&DevExt->Lock, OldIrql);
            ObDereferenceObject(Requestor);
            VbCompleteServiceIrp(DevExt, Irp,
                                 STATUS_DEVICE_NOT_READY, 0);
            return;
        }
        if (DevExt->SessionTeardown) {
            /* Previous session still draining; service retries. */
            KeReleaseSpinLock(&DevExt->Lock, OldIrql);
            ObDereferenceObject(Requestor);
            VbCompleteServiceIrp(DevExt, Irp, STATUS_DEVICE_BUSY, 0);
            return;
        }
        if (DevExt->SessionId == 0) {
            DevExt->SessionId = DevExt->NextSessionId++;
            if (DevExt->NextSessionId == 0) {
                DevExt->NextSessionId = 1;
            }
            DevExt->SessionProcess = Requestor; /* reference kept */
            Msg->Header.SessionId = DevExt->SessionId;
            Msg->MaxDataLength = VB_MAX_DATA_LENGTH;
            Msg->MaxCdbLength = VB_MAX_CDB_LENGTH;
            Msg->MaxSenseLength = VB_MAX_SENSE_LENGTH;
            Msg->Reserved = 0;
            KeReleaseSpinLock(&DevExt->Lock, OldIrql);
            VbCompleteServiceIrp(DevExt, Irp, STATUS_SUCCESS,
                                 sizeof(VB_HELLO));
            return;
        }
        /*
         * A session exists.  It is only takeable if its process
         * has exited (service crash without BYE); a live session,
         * including one owned by the caller itself, is busy.
         * Check the exit status outside the spinlock, on a
         * referenced process object.
         */
        ExistingSessionId = DevExt->SessionId;
        ExistingProcess = DevExt->SessionProcess;
        if (ExistingProcess != NULL) {
            ObReferenceObject(ExistingProcess);
        }
        KeReleaseSpinLock(&DevExt->Lock, OldIrql);

        StaleSession = ExistingProcess == NULL ||
            PsGetProcessExitStatus(ExistingProcess) != STATUS_PENDING;
        if (ExistingProcess != NULL) {
            ObDereferenceObject(ExistingProcess);
        }
        if (!StaleSession) {
            ObDereferenceObject(Requestor);
            VbCompleteServiceIrp(DevExt, Irp, STATUS_DEVICE_BUSY, 0);
            return;
        }
        /*
         * Tear that specific dead session down (a successor
         * session, if one raced in, is left alone), then retry
         * installing ours.
         */
        VbEndSession(DevExt, ExistingSessionId, 0, STATUS_CANCELLED);
    }

    ObDereferenceObject(Requestor);
    VbCompleteServiceIrp(DevExt, Irp, STATUS_DEVICE_BUSY, 0);
}

static VOID
VbHandleBye(_Inout_ PVB_DEVICE_EXTENSION DevExt, _Inout_ PIRP Irp)
{
    PVB_PROTOCOL_HEADER Header =
        (PVB_PROTOCOL_HEADER)Irp->AssociatedIrp.SystemBuffer;
    PEPROCESS Requestor = IoGetRequestorProcess(Irp);
    BOOLEAN Valid;
    KIRQL OldIrql;

    KeAcquireSpinLock(&DevExt->Lock, &OldIrql);
    Valid = DevExt->SessionId != 0 &&
            Header->SessionId == DevExt->SessionId &&
            Requestor != NULL &&
            Requestor == DevExt->SessionProcess;
    KeReleaseSpinLock(&DevExt->Lock, OldIrql);

    if (!Valid) {
        VbCompleteServiceIrp(DevExt, Irp, STATUS_DEVICE_NOT_READY, 0);
        return;
    }

    VbEndSession(DevExt, Header->SessionId, 0, STATUS_CANCELLED);
    VbCompleteServiceIrp(DevExt, Irp, STATUS_SUCCESS,
                         sizeof(VB_PROTOCOL_HEADER));
}

static VOID
VbHandleTransact(_Inout_ PVB_DEVICE_EXTENSION DevExt,
                 _Inout_ PIRP Irp,
                 _In_ ULONG InputLength,
                 _In_ ULONG OutputLength)
{
    PVB_TRANSACT Msg = (PVB_TRANSACT)Irp->AssociatedIrp.SystemBuffer;
    PEPROCESS Requestor = IoGetRequestorProcess(Irp);
    PSCSI_REQUEST_BLOCK CompletedSrb = NULL;
    UCHAR CompletedSrbStatus = SRB_STATUS_SUCCESS;
    UCHAR CompletedScsiStatus = SCSISTAT_GOOD;
    ULONG CompletedTransferred = 0;
    UCHAR CompletedSense[VB_MAX_SENSE_LENGTH];
    ULONG CompletedSenseLength = 0;
    BOOLEAN ProtocolError = FALSE;
    BOOLEAN SessionValid;
    ULONG ParkedCount;
    KIRQL OldIrql;

    /*
     * Structural validation first, before consuming any response:
     * an undersized output buffer rejects the whole IRP so the
     * service can repost the same response correctly sized.
     */
    if (InputLength < sizeof(VB_TRANSACT) ||
        OutputLength < sizeof(VB_TRANSACT) + VB_MAX_DATA_LENGTH ||
        Msg->DataLength > InputLength - sizeof(VB_TRANSACT) ||
        Msg->SenseLength > VB_MAX_SENSE_LENGTH) {
        VbCompleteServiceIrp(DevExt, Irp, STATUS_BUFFER_TOO_SMALL, 0);
        return;
    }
    if (Msg->RequestId == 0) {
        /* Fresh slot must not smuggle a response. */
        if (Msg->DataLength != 0 || Msg->SenseLength != 0 ||
            Msg->ScsiStatus != SCSISTAT_GOOD) {
            VbCompleteServiceIrp(DevExt, Irp,
                                 STATUS_INVALID_PARAMETER, 0);
            return;
        }
    } else if (Msg->ScsiStatus != SCSISTAT_GOOD &&
               Msg->ScsiStatus != SCSISTAT_CHECK_CONDITION &&
               Msg->ScsiStatus != SCSISTAT_BUSY) {
        ProtocolError = TRUE;
    }

    KeAcquireSpinLock(&DevExt->Lock, &OldIrql);
    SessionValid = DevExt->SessionId != 0 && !DevExt->Stopping &&
                   Msg->Header.SessionId == DevExt->SessionId &&
                   Requestor != NULL &&
                   Requestor == DevExt->SessionProcess;
    ParkedCount = DevExt->ServiceIrpCount;

    if (SessionValid && Msg->RequestId != 0 &&
        Msg->RequestId == DevExt->InflightRequestId &&
        DevExt->InflightSrb != NULL) {
        PSCSI_REQUEST_BLOCK Srb = DevExt->InflightSrb;
        BOOLEAN DataIn = (Srb->SrbFlags & SRB_FLAGS_DATA_IN) != 0;
        BOOLEAN DataOut = (Srb->SrbFlags & SRB_FLAGS_DATA_OUT) != 0;

        /* Claim the in-flight SRB whatever happens next. */
        DevExt->InflightSrb = NULL;
        DevExt->InflightRequestId = 0;
        CompletedSrb = Srb;

        if (!ProtocolError) {
            if (Msg->SenseLength > 0 &&
                Msg->ScsiStatus != SCSISTAT_CHECK_CONDITION) {
                ProtocolError = TRUE;
            } else if (Msg->DataLength > 0 && !DataIn) {
                ProtocolError = TRUE;
            } else if (Msg->DataLength > Srb->DataTransferLength) {
                ProtocolError = TRUE;
            } else if (Msg->ScsiStatus == SCSISTAT_BUSY &&
                       Msg->DataLength > 0) {
                ProtocolError = TRUE;
            }
        }

        if (ProtocolError) {
            /* Hardware error / internal target failure. */
            UCHAR Sense[18];
            VbBuildSense(Sense, SCSI_SENSE_HARDWARE_ERROR, 0x44, 0x00);
            RtlCopyMemory(CompletedSense, Sense, sizeof(Sense));
            CompletedSenseLength = sizeof(Sense);
            CompletedSrbStatus = SRB_STATUS_ERROR;
            CompletedScsiStatus = SCSISTAT_CHECK_CONDITION;
            CompletedTransferred = 0;
        } else {
            CompletedScsiStatus = Msg->ScsiStatus;
            if (Msg->ScsiStatus == SCSISTAT_GOOD) {
                CompletedSrbStatus = SRB_STATUS_SUCCESS;
                CompletedTransferred = DataIn
                    ? Msg->DataLength
                    : (DataOut ? Srb->DataTransferLength : 0);
            } else if (Msg->ScsiStatus == SCSISTAT_BUSY) {
                CompletedSrbStatus = SRB_STATUS_BUSY;
                CompletedTransferred = 0;
            } else {
                CompletedSrbStatus = SRB_STATUS_ERROR;
                CompletedTransferred = 0;
                CompletedSenseLength = Msg->SenseLength;
                if (CompletedSenseLength > 0) {
                    RtlCopyMemory(CompletedSense, Msg->Sense,
                                  CompletedSenseLength);
                }
            }
            if (DataIn && Msg->DataLength > 0) {
                /*
                 * Copy data-in payload out of the SystemBuffer
                 * before this IRP is parked and reused for the
                 * next command.  Under the spinlock for the same
                 * abort-race reason as dispatch (see VbTryDispatch).
                 */
                RtlCopyMemory(Srb->DataBuffer, (PUCHAR)(Msg + 1),
                              Msg->DataLength);
            }
        }
    }
    /*
     * A response matching no in-flight command (aborted/reset
     * while executing) is discarded; the slot is still usable.
     */
    KeReleaseSpinLock(&DevExt->Lock, OldIrql);

    if (!SessionValid) {
        VbCompleteServiceIrp(DevExt, Irp, STATUS_DEVICE_NOT_READY, 0);
        return;
    }

    if (CompletedSrb != NULL) {
        VbCompleteSrb(DevExt, CompletedSrb, CompletedSrbStatus,
                      CompletedScsiStatus, CompletedTransferred,
                      CompletedSense, CompletedSenseLength);
        StorPortNotification(NextRequest, DevExt);
    }

    if (ProtocolError) {
        /* Do not park a slot that just broke the protocol. */
        VbCompleteServiceIrp(DevExt, Irp, STATUS_INVALID_PARAMETER, 0);
        return;
    }
    if (ParkedCount >= VB_MAX_SERVICE_IRPS) {
        VbCompleteServiceIrp(DevExt, Irp, STATUS_DEVICE_BUSY, 0);
        return;
    }

    if (VbQueueServiceIrp(DevExt, Irp)) {
        VbTryDispatch(DevExt);
    }
}

static VOID
VbHwProcessServiceRequest(_In_ PVOID DeviceExtension, _In_ PVOID IrpPtr)
{
    PVB_DEVICE_EXTENSION DevExt = (PVB_DEVICE_EXTENSION)DeviceExtension;
    PIRP Irp = (PIRP)IrpPtr;
    PIO_STACK_LOCATION Stack;
    PVB_PROTOCOL_HEADER Header;
    ULONG InputLength;
    ULONG OutputLength;

    if (DevExt == NULL || Irp == NULL) {
        return;
    }
    VbEnsureInitialized(DevExt);
    Stack = IoGetCurrentIrpStackLocation(Irp);

    if (Stack->MajorFunction != IRP_MJ_DEVICE_CONTROL ||
        Stack->Parameters.DeviceIoControl.IoControlCode !=
            IOCTL_MINIPORT_PROCESS_SERVICE_IRP ||
        Irp->AssociatedIrp.SystemBuffer == NULL) {
        VbCompleteServiceIrp(DevExt, Irp,
                             STATUS_INVALID_DEVICE_REQUEST, 0);
        return;
    }

    InputLength = Stack->Parameters.DeviceIoControl.InputBufferLength;
    OutputLength = Stack->Parameters.DeviceIoControl.OutputBufferLength;
    if (InputLength < sizeof(VB_PROTOCOL_HEADER) ||
        OutputLength < sizeof(VB_PROTOCOL_HEADER)) {
        VbCompleteServiceIrp(DevExt, Irp, STATUS_BUFFER_TOO_SMALL, 0);
        return;
    }

    Header = (PVB_PROTOCOL_HEADER)Irp->AssociatedIrp.SystemBuffer;
    if (Header->Magic != VB_PROTOCOL_MAGIC ||
        Header->Version != VB_PROTOCOL_VERSION) {
        /*
         * Also the answer a probing service gets from the wrong
         * adapter: not VirtualBurn, or a protocol it cannot speak.
         */
        VbCompleteServiceIrp(DevExt, Irp, STATUS_INVALID_PARAMETER, 0);
        return;
    }

    switch (Header->Op) {
    case VB_OP_HELLO:
        VbHandleHello(DevExt, Irp, InputLength, OutputLength);
        break;
    case VB_OP_TRANSACT:
        VbHandleTransact(DevExt, Irp, InputLength, OutputLength);
        break;
    case VB_OP_BYE:
        VbHandleBye(DevExt, Irp);
        break;
    default:
        VbCompleteServiceIrp(DevExt, Irp, STATUS_INVALID_PARAMETER, 0);
        break;
    }
}

static VOID
VbHwCompleteServiceIrp(_In_ PVOID DeviceExtension)
{
    PVB_DEVICE_EXTENSION DevExt = (PVB_DEVICE_EXTENSION)DeviceExtension;
    KIRQL OldIrql;

    if (DevExt == NULL) {
        return;
    }
    VbEnsureInitialized(DevExt);

    /* Adapter is being removed: nothing may stay pending. */
    KeAcquireSpinLock(&DevExt->Lock, &OldIrql);
    DevExt->Stopping = TRUE;
    KeReleaseSpinLock(&DevExt->Lock, OldIrql);
    VbEndSession(DevExt, 0, SRB_STATUS_ABORTED, STATUS_CANCELLED);
}

/* ------------------------------------------------------------------ */
/* Adapter lifecycle callbacks                                         */
/* ------------------------------------------------------------------ */

static ULONG
VbHwFindAdapter(_In_ PVOID DeviceExtension,
                _In_ PVOID HwContext,
                _In_ PVOID BusInformation,
                _In_ PCHAR ArgumentString,
                _Inout_ PPORT_CONFIGURATION_INFORMATION ConfigInfo,
                _In_ PBOOLEAN Reserved3)
{
    PVB_DEVICE_EXTENSION DevExt = (PVB_DEVICE_EXTENSION)DeviceExtension;

    UNREFERENCED_PARAMETER(HwContext);
    UNREFERENCED_PARAMETER(BusInformation);
    UNREFERENCED_PARAMETER(ArgumentString);
    UNREFERENCED_PARAMETER(Reserved3);

    if (DevExt == NULL || ConfigInfo == NULL) {
        return SP_RETURN_ERROR;
    }
    VbEnsureInitialized(DevExt);

    /*
     * ConfigInfo arrives partially initialised by StorPort and must
     * not be zeroed.  Only the fields this virtual adapter owns are
     * set.  BusType=BusTypeVirtual (0xE) comes from the INF
     * Parameters registry value, per documented virtual-miniport
     * behaviour; AdapterInterfaceType is Internal (DriverEntry).
     *
     * UNVERIFIED signature: with HW_INITIALIZATION_DATA and
     * STOR_FEATURE_VIRTUAL_MINIPORT on Windows 8+, StorPort is
     * expected to call this six-argument HwFindAdapter form rather
     * than the pre-Windows-8 seven-argument VirtualHwStorFindAdapter
     * form.  First VM bring-up item.
     */
    ConfigInfo->VirtualDevice = TRUE;
    ConfigInfo->NumberOfBuses = 1;
    ConfigInfo->MaximumNumberOfTargets = 1;
    ConfigInfo->MaximumNumberOfLogicalUnits = 1;
    ConfigInfo->InitiatorBusId[0] = 7;
    ConfigInfo->MaximumTransferLength = VB_MAX_DATA_LENGTH;
    ConfigInfo->NumberOfPhysicalBreaks =
        (VB_MAX_DATA_LENGTH / PAGE_SIZE) + 1;
    ConfigInfo->AlignmentMask = 0; /* memcpy-based: byte aligned */
    ConfigInfo->ScatterGather = TRUE;
    ConfigInfo->CachesData = FALSE;
    ConfigInfo->SynchronizationModel = StorSynchronizeFullDuplex;

    return SP_RETURN_FOUND;
}

static BOOLEAN
VbHwInitialize(_In_ PVOID DeviceExtension)
{
    PVB_DEVICE_EXTENSION DevExt = (PVB_DEVICE_EXTENSION)DeviceExtension;
    KIRQL OldIrql;

    if (DevExt == NULL) {
        return FALSE;
    }
    VbEnsureInitialized(DevExt);

    KeAcquireSpinLock(&DevExt->Lock, &OldIrql);
    DevExt->Stopping = FALSE;
    KeReleaseSpinLock(&DevExt->Lock, OldIrql);
    return TRUE;
}

static BOOLEAN
VbHwInterrupt(_In_ PVOID DeviceExtension)
{
    /* Virtual adapter: no interrupt object, never called. */
    UNREFERENCED_PARAMETER(DeviceExtension);
    return FALSE;
}

static BOOLEAN
VbHwResetBus(_In_ PVOID DeviceExtension, _In_ ULONG PathId)
{
    PVB_DEVICE_EXTENSION DevExt = (PVB_DEVICE_EXTENSION)DeviceExtension;

    if (DevExt == NULL || PathId != VB_PATH_ID) {
        return FALSE;
    }
    VbEnsureInitialized(DevExt);

    /*
     * Fail everything outstanding; keep the session and parked
     * service IRPs.  A late response to a reset in-flight command
     * is discarded by RequestId.  The emulator's disc state is the
     * service's business - a bus reset does not eject media here.
     */
    (VOID)VbDrainSrbs(DevExt, TRUE, SRB_STATUS_BUS_RESET, FALSE,
                      0, 0, 0);
    StorPortNotification(NextRequest, DevExt);
    return TRUE;
}

static STOR_ADAPTER_CONTROL_STATUS
VbHwAdapterControl(_In_ PVOID DeviceExtension,
                   _In_ SCSI_ADAPTER_CONTROL_TYPE ControlType,
                   _In_ PVOID Parameters)
{
    PVB_DEVICE_EXTENSION DevExt = (PVB_DEVICE_EXTENSION)DeviceExtension;
    KIRQL OldIrql;

    if (DevExt == NULL) {
        return ScsiAdapterControlUnsuccessful;
    }
    VbEnsureInitialized(DevExt);

    switch (ControlType) {
    case ScsiQuerySupportedControlTypes: {
        PSCSI_SUPPORTED_CONTROL_TYPE_LIST List =
            (PSCSI_SUPPORTED_CONTROL_TYPE_LIST)Parameters;
        ULONG i;
        if (List == NULL) {
            return ScsiAdapterControlUnsuccessful;
        }
        for (i = 0; i <= List->MaxControlType; i++) {
            List->SupportedTypeList[i] = FALSE;
        }
        if (List->MaxControlType >=
            (ULONG)ScsiQuerySupportedControlTypes) {
            List->SupportedTypeList[ScsiQuerySupportedControlTypes] =
                TRUE;
        }
        if (List->MaxControlType >= (ULONG)ScsiStopAdapter) {
            List->SupportedTypeList[ScsiStopAdapter] = TRUE;
        }
        if (List->MaxControlType >= (ULONG)ScsiRestartAdapter) {
            List->SupportedTypeList[ScsiRestartAdapter] = TRUE;
        }
        return ScsiAdapterControlSuccess;
    }

    case ScsiStopAdapter:
        KeAcquireSpinLock(&DevExt->Lock, &OldIrql);
        DevExt->Stopping = TRUE;
        KeReleaseSpinLock(&DevExt->Lock, OldIrql);
        VbEndSession(DevExt, 0, SRB_STATUS_ABORTED,
                     STATUS_DEVICE_NOT_READY);
        return ScsiAdapterControlSuccess;

    case ScsiRestartAdapter:
        /*
         * Session was torn down at stop; the service sees its
         * parked IRPs complete with an error and re-HELLOs.
         */
        KeAcquireSpinLock(&DevExt->Lock, &OldIrql);
        DevExt->Stopping = FALSE;
        KeReleaseSpinLock(&DevExt->Lock, OldIrql);
        return ScsiAdapterControlSuccess;

    default:
        return ScsiAdapterControlUnsuccessful;
    }
}

static VOID
VbHwFreeAdapterResources(_In_ PVOID DeviceExtension)
{
    PVB_DEVICE_EXTENSION DevExt = (PVB_DEVICE_EXTENSION)DeviceExtension;
    KIRQL OldIrql;

    if (DevExt == NULL) {
        return;
    }
    VbEnsureInitialized(DevExt);

    KeAcquireSpinLock(&DevExt->Lock, &OldIrql);
    DevExt->Stopping = TRUE;
    KeReleaseSpinLock(&DevExt->Lock, OldIrql);
    VbEndSession(DevExt, 0, SRB_STATUS_ABORTED, STATUS_CANCELLED);
}

/* ------------------------------------------------------------------ */
/* DriverEntry                                                         */
/* ------------------------------------------------------------------ */

NTSTATUS
DriverEntry(_In_ PDRIVER_OBJECT DriverObject,
            _In_ PUNICODE_STRING RegistryPath)
{
    HW_INITIALIZATION_DATA InitData;

    RtlZeroMemory(&InitData, sizeof(InitData));
    InitData.HwInitializationDataSize = sizeof(HW_INITIALIZATION_DATA);
    InitData.AdapterInterfaceType = Internal;
    InitData.HwInitialize = VbHwInitialize;
    InitData.HwStartIo = VbHwStartIo;
    InitData.HwInterrupt = VbHwInterrupt;
    InitData.HwFindAdapter = (PVOID)VbHwFindAdapter;
    InitData.HwResetBus = VbHwResetBus;
    /* HwDmaStarted / HwAdapterState must be NULL for StorPort. */
    InitData.DeviceExtensionSize = sizeof(VB_DEVICE_EXTENSION);
    InitData.SpecificLuExtensionSize = 0;
    InitData.SrbExtensionSize = sizeof(VB_SRB_EXTENSION);
    InitData.NumberOfAccessRanges = 0;
    /*
     * Map every SRB buffer, including read/write, to a system VA:
     * there is no DMA and no scatter/gather walk in this shim, the
     * payload is memcpy'd to/from the service IRP buffer.
     * STOR_MAP_ALL_BUFFERS_INCLUDING_READ_WRITE needs Windows 8+,
     * which the unified HW_INITIALIZATION_DATA already assumes.
     */
    InitData.MapBuffers = STOR_MAP_ALL_BUFFERS_INCLUDING_READ_WRITE;
    InitData.NeedPhysicalAddresses = FALSE;
    InitData.TaggedQueuing = TRUE;
    InitData.AutoRequestSense = TRUE;
    InitData.MultipleRequestPerLu = TRUE;
    InitData.HwAdapterControl = VbHwAdapterControl;
    InitData.HwBuildIo = NULL; /* must be NULL for virtual miniports */
    InitData.HwFreeAdapterResources = VbHwFreeAdapterResources;
    InitData.HwProcessServiceRequest = VbHwProcessServiceRequest;
    InitData.HwCompleteServiceIrp = VbHwCompleteServiceIrp;
    InitData.FeatureSupport = STOR_FEATURE_VIRTUAL_MINIPORT;
    InitData.SrbTypeFlags = SRB_TYPE_FLAG_SCSI_REQUEST_BLOCK;
    InitData.AddressTypeFlags = ADDRESS_TYPE_FLAG_BTL8;

    return StorPortInitialize(DriverObject, RegistryPath, &InitData,
                              NULL);
}
