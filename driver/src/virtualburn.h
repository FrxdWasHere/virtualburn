/*
 * VirtualBurn StorPort virtual miniport - internal definitions.
 *
 * SPDX-License-Identifier: CC0-1.0
 *
 * STATUS: skeleton, written without a WDK available and therefore
 * UNCOMPILED and UNTESTED.  See driver/README.md for the bring-up
 * checklist that must be worked through in a Windows VM with kernel
 * debugging before any of this is trusted.  Driver signing is
 * unruled (docs/driver-architecture.md section 7); nothing here
 * implies a signed or distributable package.
 *
 * Design rule: no disc logic in kernel.  The miniport validates
 * SRB/CDB/buffer shapes, forwards commands to the user-mode
 * emulator service over the protocol in
 * include/virtualburn_protocol.h, and translates responses back
 * into SRB completions.  The only commands answered in kernel are
 * the transport-level INQUIRY / REPORT LUNS fallback used while no
 * service session exists, so that cdrom.sys can claim the LUN
 * before the service starts; everything else fails cleanly as
 * "medium not present" in that state.
 */

#ifndef VIRTUALBURN_H
#define VIRTUALBURN_H

#include <ntddk.h>
#include <storport.h>
#include <scsi.h>
#include <ntddscsi.h>

#include "virtualburn_protocol.h"

/* One bus, one target, one LUN: a single virtual optical drive. */
#define VB_PATH_ID   0
#define VB_TARGET_ID 0
#define VB_LUN       0

/*
 * Bounds on kernel-side queueing.  SRBs are owned by StorPort, but
 * an unbounded pending list would let a hung service pin an
 * arbitrary number of client requests; excess SRBs fail with
 * SRB_STATUS_BUSY so clients back off instead.
 */
#define VB_MAX_QUEUED_SRBS   64UL
#define VB_MAX_SERVICE_IRPS  4UL

/* Per-SRB storage, allocated by StorPort (SrbExtensionSize). */
typedef struct _VB_SRB_EXTENSION {
    LIST_ENTRY Link;                 /* queued-SRB list node */
    PSCSI_REQUEST_BLOCK Srb;         /* back-pointer while queued */
    ULONGLONG RequestId;             /* assigned at dispatch */
    ULONG OriginalDataTransferLength;
} VB_SRB_EXTENSION, *PVB_SRB_EXTENSION;

/*
 * Per-adapter storage, allocated and zeroed by StorPort
 * (DeviceExtensionSize).  All mutable fields are guarded by Lock
 * unless noted.  No pool allocations are made anywhere in the
 * driver: list nodes live in SRB extensions and in the service
 * IRPs themselves.
 */
typedef struct _VB_DEVICE_EXTENSION {
    KSPIN_LOCK Lock;
    LIST_ENTRY QueuedSrbs;    /* VB_SRB_EXTENSION.Link */
    LIST_ENTRY ServiceIrps;   /* IRP Tail.Overlay.ListEntry */
    ULONG QueuedSrbCount;
    ULONG ServiceIrpCount;

    PSCSI_REQUEST_BLOCK InflightSrb; /* dispatched, awaiting reply */
    ULONGLONG InflightRequestId;
    ULONGLONG NextRequestId;         /* monotonic, never 0 */

    ULONG SessionId;          /* 0 = no service session */
    ULONG NextSessionId;
    PEPROCESS SessionProcess; /* referenced while SessionId != 0 */

    BOOLEAN Initialized;
    BOOLEAN Stopping;         /* adapter stop/removal in progress */
    BOOLEAN SessionTeardown;  /* VbEndSession drain in progress;
                                 HELLO is refused BUSY meanwhile so
                                 a new session cannot be drained by
                                 the old session's teardown */
} VB_DEVICE_EXTENSION, *PVB_DEVICE_EXTENSION;

#endif /* VIRTUALBURN_H */
