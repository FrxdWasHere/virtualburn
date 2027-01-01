//! Transport-agnostic SCSI/MMC command dispatch core for VirtualBurn.
//!
//! VirtualBurn emulates a writable CD/DVD drive so that ordinary burning
//! software can write to blank virtual media. This crate is the layer that
//! sits between a transport (a future Windows StorPort miniport, a test
//! harness, a trace replayer, ...) and the disc model: the transport hands
//! over a raw Command Descriptor Block (CDB) plus any data-out payload, and
//! gets back a [`Response`] carrying a SCSI status, any data-in payload, and
//! — on CHECK CONDITION — the sense data describing what went wrong.
//!
//! Nothing in this crate knows about a particular bus, operating system, or
//! driver interface. That separation is deliberate: the same dispatch core
//! can be driven from a kernel-adjacent service, from the CLI, or from unit
//! tests that replay CDBs byte for byte, and it will behave identically.
//!
//! # Never-panic guarantee
//!
//! Every byte this crate parses ultimately comes from another program (an
//! initiator), so malformed input is expected, not exceptional. All parsing
//! helpers are total functions: out-of-range CDB field accesses return
//! `None` rather than indexing, length checks return
//! [`Sense::INVALID_FIELD_IN_CDB`] rather than asserting, and no arithmetic
//! in this crate can overflow on hostile input. A bad CDB must produce a
//! CHECK CONDITION response, never a crashed drive.
//!
//! # Sense fidelity
//!
//! Host software — ImgBurn, Nero, the Windows IMAPI stack, `cdrecord` —
//! decides what to do next largely from the sense key / ASC / ASCQ triple in
//! the sense data returned after a CHECK CONDITION. A wrong ASC is not a
//! cosmetic bug: reporting `02/3A/00` (MEDIUM NOT PRESENT) where
//! `02/30/00` (INCOMPATIBLE MEDIUM INSTALLED) belongs can make a burner
//! prompt for a disc forever instead of explaining the media is wrong, and
//! missing a unit attention can leave the host working from a stale view of
//! the disc. This crate therefore models sense data as an exact
//! key/ASC/ASCQ triple (plus the optional INFORMATION field), serializes it
//! in the fixed format defined by SPC, and provides named constants for the
//! conditions an MMC data-disc drive is expected to report, so call sites
//! state intent instead of scattering magic bytes.
//!
//! # Sources
//!
//! Command semantics, status codes, sense keys, ASC/ASCQ assignments, the
//! fixed sense data format, and the unit attention reporting rules follow
//! the T10 standards: SPC (SCSI Primary Commands) for the generic command
//! set and sense machinery, and MMC (SCSI Multimedia Commands) for the
//! optical-disc command set covered by [`opcode_name`]. This is a clean-room
//! implementation from those specifications; no third-party SCSI emulator
//! code was copied.

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::fmt;

/// SCSI sense data: a sense key plus an Additional Sense Code (ASC) and
/// Additional Sense Code Qualifier (ASCQ), with an optional INFORMATION
/// field.
///
/// The triple is the exact unit of meaning defined by SPC: the key gives
/// the broad category (for example `02h` NOT READY, `05h` ILLEGAL REQUEST),
/// and ASC/ASCQ refine it to a specific condition. The named constants on
/// this type cover the conditions a writable MMC data-disc drive reports in
/// normal operation; [`Sense::new`] remains available for anything else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sense {
    /// Sense key (low nibble; e.g. `02h` NOT READY, `05h` ILLEGAL REQUEST,
    /// `06h` UNIT ATTENTION, `07h` DATA PROTECT).
    pub key: u8,
    /// Additional Sense Code.
    pub asc: u8,
    /// Additional Sense Code Qualifier.
    pub ascq: u8,
    /// Optional INFORMATION field. When present it is serialized into
    /// bytes 3..=6 of the fixed sense format and the VALID bit (bit 7 of
    /// byte 0) is set; its meaning depends on the sense key (for ILLEGAL
    /// REQUEST it commonly carries the offending field position, for
    /// NOT READY / MEDIUM ERROR style conditions a logical block address).
    pub information: Option<u32>,
}

impl Sense {
    /// `00/00/00` — NO SENSE. No specific sense information; also the
    /// correct reply to REQUEST SENSE when nothing is pending.
    pub const NO_SENSE: Sense = Sense::new(0x00, 0x00, 0x00);
    /// `02/3A/00` — NOT READY / MEDIUM NOT PRESENT. No disc is loaded.
    pub const MEDIUM_NOT_PRESENT: Sense = Sense::new(0x02, 0x3A, 0x00);
    /// `02/30/00` — NOT READY / INCOMPATIBLE MEDIUM INSTALLED. A disc is
    /// loaded but is not a type this drive (or this operation) can use.
    pub const INCOMPATIBLE_MEDIUM: Sense = Sense::new(0x02, 0x30, 0x00);
    /// `05/20/00` — ILLEGAL REQUEST / INVALID COMMAND OPERATION CODE.
    /// The CDB opcode is not implemented by this device.
    pub const INVALID_COMMAND: Sense = Sense::new(0x05, 0x20, 0x00);
    /// `05/24/00` — ILLEGAL REQUEST / INVALID FIELD IN CDB. A CDB field
    /// (including a too-short CDB) holds a value the device rejects.
    pub const INVALID_FIELD_IN_CDB: Sense = Sense::new(0x05, 0x24, 0x00);
    /// `05/26/00` — ILLEGAL REQUEST / INVALID FIELD IN PARAMETER LIST.
    /// A field in the data-out parameter list is invalid.
    pub const INVALID_FIELD_IN_PARAMETER_LIST: Sense = Sense::new(0x05, 0x26, 0x00);
    /// `05/21/00` — ILLEGAL REQUEST / LOGICAL BLOCK ADDRESS OUT OF RANGE.
    pub const LBA_OUT_OF_RANGE: Sense = Sense::new(0x05, 0x21, 0x00);
    /// `07/27/00` — DATA PROTECT / WRITE PROTECTED. The medium (or the
    /// addressed area of it) does not permit writing.
    pub const WRITE_PROTECTED: Sense = Sense::new(0x07, 0x27, 0x00);
    /// `05/2C/00` — ILLEGAL REQUEST / COMMAND SEQUENCE ERROR. The command
    /// is valid in isolation but not in the current drive/disc state
    /// sequence (for example closing a track that was never opened).
    pub const COMMAND_SEQUENCE_ERROR: Sense = Sense::new(0x05, 0x2C, 0x00);
    /// `06/28/00` — UNIT ATTENTION / NOT READY TO READY CHANGE, MEDIUM MAY
    /// HAVE CHANGED. Reported (once) after a disc is loaded or swapped.
    pub const MEDIUM_MAY_HAVE_CHANGED: Sense = Sense::new(0x06, 0x28, 0x00);
    /// `06/2A/01` — UNIT ATTENTION / MODE PARAMETERS CHANGED.
    pub const MODE_PARAMETERS_CHANGED: Sense = Sense::new(0x06, 0x2A, 0x01);
    /// `05/53/02` — ILLEGAL REQUEST / MEDIUM REMOVAL PREVENTED. An eject
    /// was attempted while PREVENT/ALLOW MEDIUM REMOVAL holds the medium.
    pub const MEDIUM_REMOVAL_PREVENTED: Sense = Sense::new(0x05, 0x53, 0x02);
    /// `06/5A/01` — UNIT ATTENTION / OPERATOR MEDIUM REMOVAL REQUEST.
    /// The operator pressed eject; the host should release the medium.
    pub const OPERATOR_MEDIUM_REMOVAL_REQUEST: Sense = Sense::new(0x06, 0x5A, 0x01);
    /// `05/26/02` — ILLEGAL REQUEST / PARAMETER VALUE INVALID. A parameter
    /// field is structurally fine but its value is out of the accepted
    /// range.
    pub const INVALID_PARAMETER_VALUE: Sense = Sense::new(0x05, 0x26, 0x02);
    /// `05/21/02` INVALID ADDRESS FOR WRITE: sequential-write media
    /// addressed away from the next writable address.
    pub const INVALID_ADDRESS_FOR_WRITE: Sense = Sense::new(0x05, 0x21, 0x02);
    /// `02/3A/02` MEDIUM NOT PRESENT — TRAY OPEN.
    pub const MEDIUM_NOT_PRESENT_TRAY_OPEN: Sense = Sense::new(0x02, 0x3A, 0x02);
    /// `0E/1D/00` MISCOMPARE DURING VERIFY OPERATION.
    pub const MISCOMPARE: Sense = Sense::new(0x0E, 0x1D, 0x00);

    /// Creates sense data from a key/ASC/ASCQ triple, with no INFORMATION
    /// field.
    pub const fn new(key: u8, asc: u8, ascq: u8) -> Self {
        Sense {
            key,
            asc,
            ascq,
            information: None,
        }
    }

    /// Returns a copy of this sense data with the INFORMATION field set.
    ///
    /// In the fixed sense format this sets the VALID bit in byte 0 and
    /// places `information` big-endian in bytes 3..=6.
    pub const fn with_information(self, information: u32) -> Self {
        Sense {
            information: Some(information),
            ..self
        }
    }

    /// Serializes this sense data in the SPC fixed sense data format.
    ///
    /// The result is always 18 bytes:
    ///
    /// | Byte | Contents |
    /// |------|----------|
    /// | 0 | Response code `70h` (current error), or `F0h` when the INFORMATION field is present (VALID bit set) |
    /// | 1 | Reserved (`00h`) |
    /// | 2 | Sense key |
    /// | 3..=6 | INFORMATION field, big-endian (`00h` when absent) |
    /// | 7 | Additional sense length: `10` (bytes following byte 7) |
    /// | 8..=11 | Command-specific information (`00h`) |
    /// | 12 | ASC |
    /// | 13 | ASCQ |
    /// | 14..=17 | FRU code / sense key specific (`00h`) |
    ///
    /// Callers handing this to an initiator should still apply the
    /// initiator's allocation length (see [`truncate_to_allocation`]).
    pub fn to_fixed_bytes(&self) -> [u8; 18] {
        let mut bytes = [0u8; 18];
        bytes[0] = if self.information.is_some() {
            0xF0
        } else {
            0x70
        };
        bytes[2] = self.key;
        if let Some(information) = self.information {
            bytes[3..7].copy_from_slice(&information.to_be_bytes());
        }
        // Additional sense length: the 10 bytes after byte 7.
        bytes[7] = 10;
        bytes[12] = self.asc;
        bytes[13] = self.ascq;
        bytes
    }
}

impl fmt::Display for Sense {
    /// Human-readable form for logs and traces, e.g.
    /// `sense key 02h ASC 3Ah ASCQ 00h`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "sense key {:02X}h ASC {:02X}h ASCQ {:02X}h",
            self.key, self.asc, self.ascq
        )
    }
}

/// SCSI status returned for a command.
///
/// Only the two statuses an MMC data-disc emulator produces are modelled:
/// GOOD and CHECK CONDITION. (BUSY, RESERVATION CONFLICT and friends belong
/// to multi-initiator and task-management behaviour this device does not
/// have.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Command completed successfully (`00h`).
    Good,
    /// Command failed; sense data describes why (`02h`).
    CheckCondition,
}

impl Status {
    /// The on-the-wire status byte: `00h` for GOOD, `02h` for
    /// CHECK CONDITION.
    pub fn code(self) -> u8 {
        match self {
            Status::Good => 0x00,
            Status::CheckCondition => 0x02,
        }
    }
}

/// The result of executing one command: a status, the data-in payload
/// (possibly empty), and sense data when the status is CHECK CONDITION.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    /// Command status.
    pub status: Status,
    /// Data to return to the initiator (already truncated to the CDB's
    /// allocation length by the handler).
    pub data_in: Vec<u8>,
    /// Sense data for a CHECK CONDITION; `None` on GOOD.
    pub sense: Option<Sense>,
}

impl Response {
    /// A GOOD response carrying `data_in` as its data-in payload.
    pub fn good(data_in: Vec<u8>) -> Self {
        Response {
            status: Status::Good,
            data_in,
            sense: None,
        }
    }

    /// A GOOD response with no data-in payload.
    pub fn good_empty() -> Self {
        Response::good(Vec::new())
    }

    /// A CHECK CONDITION response reporting `sense`, with no data-in
    /// payload.
    pub fn check(sense: Sense) -> Self {
        Response {
            status: Status::CheckCondition,
            data_in: Vec::new(),
            sense: Some(sense),
        }
    }

    /// Whether the command completed with GOOD status.
    pub fn is_good(&self) -> bool {
        self.status == Status::Good
    }
}

/// A borrowed view over a raw Command Descriptor Block.
///
/// CDB fields are big-endian and sit at fixed byte offsets that vary per
/// command, so this type offers offset-based accessors rather than a
/// per-command struct. Every accessor is bounds-checked: asking for a field
/// that extends past the end of the CDB returns `None`, never a panic, so
/// handlers can parse first and decide on the error sense afterwards
/// (typically via [`Cdb::require_len`] up front).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cdb<'a> {
    bytes: &'a [u8],
}

impl<'a> Cdb<'a> {
    /// Wraps raw CDB bytes. No validation is performed; a zero-length CDB
    /// is representable and every accessor handles it.
    pub fn new(bytes: &'a [u8]) -> Self {
        Cdb { bytes }
    }

    /// The operation code (byte 0), or `None` for an empty CDB.
    pub fn opcode(&self) -> Option<u8> {
        self.bytes.first().copied()
    }

    /// The CDB length in bytes.
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Whether the CDB is zero-length.
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// The single byte at `index`, or `None` if out of range.
    pub fn byte(&self, index: usize) -> Option<u8> {
        self.bytes.get(index).copied()
    }

    /// The big-endian 16-bit field starting at `index`, or `None` if any
    /// of its bytes fall outside the CDB.
    pub fn be16(&self, index: usize) -> Option<u16> {
        let end = index.checked_add(2)?;
        let field = self.bytes.get(index..end)?;
        Some(u16::from_be_bytes([field[0], field[1]]))
    }

    /// The big-endian 24-bit field starting at `index` (common for MMC
    /// transfer lengths), returned as a `u32`, or `None` if any of its
    /// bytes fall outside the CDB.
    pub fn be24(&self, index: usize) -> Option<u32> {
        let end = index.checked_add(3)?;
        let field = self.bytes.get(index..end)?;
        Some(u32::from_be_bytes([0, field[0], field[1], field[2]]))
    }

    /// The big-endian 32-bit field starting at `index` (the usual LBA
    /// position in 10/12-byte commands), or `None` if any of its bytes
    /// fall outside the CDB.
    pub fn be32(&self, index: usize) -> Option<u32> {
        let end = index.checked_add(4)?;
        let field = self.bytes.get(index..end)?;
        Some(u32::from_be_bytes([field[0], field[1], field[2], field[3]]))
    }

    /// Checks the CDB is at least `minimum` bytes long.
    ///
    /// A CDB shorter than the command's defined length is an invalid field
    /// in the CDB, so the error is [`Sense::INVALID_FIELD_IN_CDB`]
    /// (`05/24/00`), ready to wrap in [`Response::check`].
    pub fn require_len(&self, minimum: usize) -> Result<(), Sense> {
        if self.bytes.len() >= minimum {
            Ok(())
        } else {
            Err(Sense::INVALID_FIELD_IN_CDB)
        }
    }
}

/// Truncates a data-in payload to the initiator's allocation length.
///
/// SPC rule: a device must never return more data than the allocation
/// length field in the CDB allows, and returning less is always legal, so
/// handlers build the full response and pass it through here. An allocation
/// length larger than the payload leaves the payload untouched (no padding
/// is added).
pub fn truncate_to_allocation(mut data: Vec<u8>, allocation_length: usize) -> Vec<u8> {
    data.truncate(allocation_length);
    data
}

/// A FIFO queue of pending unit attention conditions.
///
/// Unit attention is how the device tells the host that something changed
/// underneath it — a disc was loaded, mode parameters changed, the operator
/// asked for the medium back. Per SPC, a pending unit attention is
/// reported as CHECK CONDITION with sense key `06h` on the next command,
/// *except* that INQUIRY (`12h`), REQUEST SENSE (`03h`) and REPORT LUNS
/// (`A0h`) must execute normally without consuming it: those are exactly
/// the commands a host uses to re-discover the device, so failing them
/// would deadlock recovery. [`UnitAttentionQueue::take_for_opcode`]
/// implements that exemption.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnitAttentionQueue {
    pending: VecDeque<Sense>,
}

impl UnitAttentionQueue {
    /// An empty queue.
    pub fn new() -> Self {
        UnitAttentionQueue {
            pending: VecDeque::new(),
        }
    }

    /// Queues a unit attention condition for later reporting. Conditions
    /// are reported in the order they were pushed.
    pub fn push(&mut self, sense: Sense) {
        // Coalesce consecutive identical conditions: real drives do
        // not stack two MEDIUM MAY HAVE CHANGED unit attentions for
        // an eject+load the host never observed in between.
        if self.pending.back() != Some(&sense) {
            self.pending.push_back(sense);
        }
    }

    /// Removes and returns the oldest pending unit attention, if any,
    /// regardless of which command is being processed. Prefer
    /// [`UnitAttentionQueue::take_for_opcode`] in command dispatch so the
    /// SPC exemptions are honoured.
    pub fn pop(&mut self) -> Option<Sense> {
        self.pending.pop_front()
    }

    /// Whether no unit attention is pending.
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Drops every pending unit attention (for example on device reset).
    pub fn clear(&mut self) {
        self.pending.clear();
    }

    /// Returns the pending unit attention that should pre-empt a command
    /// with the given `opcode`, consuming it.
    ///
    /// INQUIRY (`12h`), REQUEST SENSE (`03h`) and REPORT LUNS (`A0h`) are
    /// exempt per SPC: for those opcodes this returns `None` and leaves
    /// the queue untouched. For any other opcode the oldest pending unit
    /// attention is popped and returned, or `None` if the queue is empty.
    pub fn take_for_opcode(&mut self, opcode: u8) -> Option<Sense> {
        match opcode {
            // INQUIRY, REQUEST SENSE, REPORT LUNS: never pre-empted by
            // unit attention.
            0x12 | 0x03 | 0xA0 => None,
            _ => self.pending.pop_front(),
        }
    }
}

/// A device that executes SCSI commands.
///
/// Implementors receive the raw CDB and the data-out payload (empty for
/// commands without a data-out phase) and return a [`Response`]. Dispatch
/// — including unit attention pre-emption and rejecting unknown opcodes
/// with [`Sense::INVALID_COMMAND`] — is the implementor's job; this trait
/// is the seam a transport drives.
pub trait CommandHandler {
    /// Executes one command. Must not panic on malformed CDBs or payloads:
    /// report [`Status::CheckCondition`] with appropriate sense instead.
    fn execute(&mut self, cdb: &[u8], data_out: &[u8]) -> Response;
}

/// The SPC/MMC name of an opcode in the data-disc command set, for trace
/// logging.
///
/// Covers the commands a writable CD/DVD drive is expected to see from
/// burning software; anything else is `"UNKNOWN"` (which, in a trace, is
/// itself a useful signal — the host is probing for a feature this device
/// does not claim).
pub fn opcode_name(opcode: u8) -> &'static str {
    match opcode {
        0x00 => "TEST UNIT READY",
        0x03 => "REQUEST SENSE",
        0x04 => "FORMAT UNIT",
        0x12 => "INQUIRY",
        0x15 => "MODE SELECT (6)",
        0x1A => "MODE SENSE (6)",
        0x1B => "START STOP UNIT",
        0x1E => "PREVENT/ALLOW MEDIUM REMOVAL",
        0x23 => "READ FORMAT CAPACITIES",
        0x25 => "READ CAPACITY (10)",
        0x28 => "READ (10)",
        0x2A => "WRITE (10)",
        0x2B => "SEEK (10)",
        0x2F => "VERIFY (10)",
        0x35 => "SYNCHRONIZE CACHE (10)",
        0x43 => "READ TOC/PMA/ATIP",
        0x46 => "GET CONFIGURATION",
        0x4A => "GET EVENT STATUS NOTIFICATION",
        0x51 => "READ DISC INFORMATION",
        0x52 => "READ TRACK INFORMATION",
        0x53 => "RESERVE TRACK",
        0x54 => "SEND OPC INFORMATION",
        0x55 => "MODE SELECT (10)",
        0x5A => "MODE SENSE (10)",
        0x5B => "CLOSE TRACK/SESSION",
        0x5C => "READ BUFFER CAPACITY",
        0x5D => "SEND CUE SHEET",
        0xA1 => "BLANK",
        0xA8 => "READ (12)",
        0xAA => "WRITE (12)",
        0xAC => "GET PERFORMANCE",
        0xAD => "READ DISC STRUCTURE",
        0xB6 => "SET STREAMING",
        0xBB => "SET CD SPEED",
        0xBE => "READ CD",
        _ => "UNKNOWN",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sense_constants_carry_their_triples() {
        let cases = [
            (Sense::NO_SENSE, (0x00, 0x00, 0x00)),
            (Sense::MEDIUM_NOT_PRESENT, (0x02, 0x3A, 0x00)),
            (Sense::INCOMPATIBLE_MEDIUM, (0x02, 0x30, 0x00)),
            (Sense::INVALID_COMMAND, (0x05, 0x20, 0x00)),
            (Sense::INVALID_FIELD_IN_CDB, (0x05, 0x24, 0x00)),
            (Sense::INVALID_FIELD_IN_PARAMETER_LIST, (0x05, 0x26, 0x00)),
            (Sense::LBA_OUT_OF_RANGE, (0x05, 0x21, 0x00)),
            (Sense::WRITE_PROTECTED, (0x07, 0x27, 0x00)),
            (Sense::COMMAND_SEQUENCE_ERROR, (0x05, 0x2C, 0x00)),
            (Sense::MEDIUM_MAY_HAVE_CHANGED, (0x06, 0x28, 0x00)),
            (Sense::MODE_PARAMETERS_CHANGED, (0x06, 0x2A, 0x01)),
            (Sense::MEDIUM_REMOVAL_PREVENTED, (0x05, 0x53, 0x02)),
            (Sense::OPERATOR_MEDIUM_REMOVAL_REQUEST, (0x06, 0x5A, 0x01)),
            (Sense::INVALID_PARAMETER_VALUE, (0x05, 0x26, 0x02)),
        ];
        for (sense, (key, asc, ascq)) in cases {
            assert_eq!(sense.key, key);
            assert_eq!(sense.asc, asc);
            assert_eq!(sense.ascq, ascq);
            assert_eq!(sense.information, None);
        }
    }

    #[test]
    fn fixed_bytes_without_information() {
        let bytes = Sense::MEDIUM_NOT_PRESENT.to_fixed_bytes();
        assert_eq!(bytes.len(), 18);
        assert_eq!(bytes[0], 0x70); // current error, VALID bit clear
        assert_eq!(bytes[1], 0x00);
        assert_eq!(bytes[2], 0x02); // sense key
        assert_eq!(&bytes[3..7], &[0, 0, 0, 0]); // no information
        assert_eq!(bytes[7], 10); // additional sense length
        assert_eq!(&bytes[8..12], &[0, 0, 0, 0]);
        assert_eq!(bytes[12], 0x3A); // ASC
        assert_eq!(bytes[13], 0x00); // ASCQ
        assert_eq!(&bytes[14..18], &[0, 0, 0, 0]);
    }

    #[test]
    fn fixed_bytes_with_information() {
        let sense = Sense::LBA_OUT_OF_RANGE.with_information(0x0002_4E3F);
        assert_eq!(sense.information, Some(0x0002_4E3F));
        // The triple is untouched by attaching information.
        assert_eq!((sense.key, sense.asc, sense.ascq), (0x05, 0x21, 0x00));

        let bytes = sense.to_fixed_bytes();
        assert_eq!(bytes[0], 0xF0); // current error, VALID bit set
        assert_eq!(bytes[2], 0x05);
        assert_eq!(&bytes[3..7], &[0x00, 0x02, 0x4E, 0x3F]); // big-endian
        assert_eq!(bytes[7], 10);
        assert_eq!(bytes[12], 0x21);
        assert_eq!(bytes[13], 0x00);
    }

    #[test]
    fn fixed_bytes_with_zero_information_still_sets_valid_bit() {
        // Information present-but-zero is distinct from absent.
        let bytes = Sense::NO_SENSE.with_information(0).to_fixed_bytes();
        assert_eq!(bytes[0], 0xF0);
        assert_eq!(&bytes[3..7], &[0, 0, 0, 0]);
    }

    #[test]
    fn sense_display_is_human_readable() {
        assert_eq!(
            Sense::MEDIUM_NOT_PRESENT.to_string(),
            "sense key 02h ASC 3Ah ASCQ 00h"
        );
        assert_eq!(
            Sense::MODE_PARAMETERS_CHANGED.to_string(),
            "sense key 06h ASC 2Ah ASCQ 01h"
        );
    }

    #[test]
    fn status_codes() {
        assert_eq!(Status::Good.code(), 0x00);
        assert_eq!(Status::CheckCondition.code(), 0x02);
    }

    #[test]
    fn response_constructors() {
        let good = Response::good(vec![1, 2, 3]);
        assert!(good.is_good());
        assert_eq!(good.status, Status::Good);
        assert_eq!(good.data_in, vec![1, 2, 3]);
        assert_eq!(good.sense, None);

        let empty = Response::good_empty();
        assert!(empty.is_good());
        assert!(empty.data_in.is_empty());
        assert_eq!(empty.sense, None);

        let check = Response::check(Sense::WRITE_PROTECTED);
        assert!(!check.is_good());
        assert_eq!(check.status, Status::CheckCondition);
        assert!(check.data_in.is_empty());
        assert_eq!(check.sense, Some(Sense::WRITE_PROTECTED));
    }

    #[test]
    fn cdb_basic_accessors() {
        // A READ (10)-shaped CDB: opcode, flags, LBA, group, length, control.
        let raw = [0x28, 0x00, 0x00, 0x01, 0x02, 0x03, 0x00, 0x00, 0x20, 0x00];
        let cdb = Cdb::new(&raw);
        assert_eq!(cdb.opcode(), Some(0x28));
        assert_eq!(cdb.len(), 10);
        assert!(!cdb.is_empty());
        assert_eq!(cdb.byte(0), Some(0x28));
        assert_eq!(cdb.byte(9), Some(0x00));
        assert_eq!(cdb.be32(2), Some(0x0001_0203)); // LBA
        assert_eq!(cdb.be16(7), Some(0x0020)); // transfer length
        assert_eq!(cdb.be24(2), Some(0x0001_02));
    }

    #[test]
    fn cdb_out_of_range_access_returns_none() {
        let raw = [0x12, 0x00, 0x00];
        let cdb = Cdb::new(&raw);
        assert_eq!(cdb.byte(3), None);
        assert_eq!(cdb.byte(usize::MAX), None);
        assert_eq!(cdb.be16(2), None); // second byte missing
        assert_eq!(cdb.be16(3), None);
        assert_eq!(cdb.be24(1), None); // third byte missing
        assert_eq!(cdb.be32(0), None); // fourth byte missing
        assert_eq!(cdb.be32(usize::MAX), None); // must not overflow
        assert_eq!(cdb.be16(usize::MAX), None);
        assert_eq!(cdb.be24(usize::MAX), None);
    }

    #[test]
    fn cdb_empty() {
        let cdb = Cdb::new(&[]);
        assert_eq!(cdb.opcode(), None);
        assert_eq!(cdb.len(), 0);
        assert!(cdb.is_empty());
        assert_eq!(cdb.byte(0), None);
        assert_eq!(cdb.be16(0), None);
        assert_eq!(cdb.be24(0), None);
        assert_eq!(cdb.be32(0), None);
    }

    #[test]
    fn cdb_require_len() {
        let raw = [0x00; 6];
        let cdb = Cdb::new(&raw);
        assert_eq!(cdb.require_len(0), Ok(()));
        assert_eq!(cdb.require_len(6), Ok(()));
        assert_eq!(cdb.require_len(7), Err(Sense::INVALID_FIELD_IN_CDB));
        assert_eq!(
            Cdb::new(&[]).require_len(1),
            Err(Sense::INVALID_FIELD_IN_CDB)
        );
    }

    #[test]
    fn truncation_to_allocation_length() {
        assert_eq!(truncate_to_allocation(vec![1, 2, 3, 4], 2), vec![1, 2]);
        assert_eq!(
            truncate_to_allocation(vec![1, 2, 3, 4], 4),
            vec![1, 2, 3, 4]
        );
        // Allocation larger than the payload: no padding is invented.
        assert_eq!(truncate_to_allocation(vec![1, 2], 96), vec![1, 2]);
        assert_eq!(truncate_to_allocation(vec![1, 2, 3], 0), Vec::<u8>::new());
        assert_eq!(truncate_to_allocation(Vec::new(), 16), Vec::<u8>::new());
    }

    #[test]
    fn unit_attention_fifo_order() {
        let mut queue = UnitAttentionQueue::new();
        assert!(queue.is_empty());
        assert_eq!(queue.pop(), None);

        queue.push(Sense::MEDIUM_MAY_HAVE_CHANGED);
        queue.push(Sense::MODE_PARAMETERS_CHANGED);
        assert!(!queue.is_empty());
        assert_eq!(queue.pop(), Some(Sense::MEDIUM_MAY_HAVE_CHANGED));
        assert_eq!(queue.pop(), Some(Sense::MODE_PARAMETERS_CHANGED));
        assert_eq!(queue.pop(), None);
        assert!(queue.is_empty());
    }

    #[test]
    fn unit_attention_clear_and_default() {
        let mut queue = UnitAttentionQueue::default();
        assert!(queue.is_empty());
        queue.push(Sense::OPERATOR_MEDIUM_REMOVAL_REQUEST);
        queue.clear();
        assert!(queue.is_empty());
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn unit_attention_opcode_exemptions() {
        let mut queue = UnitAttentionQueue::new();
        queue.push(Sense::MEDIUM_MAY_HAVE_CHANGED);

        // INQUIRY, REQUEST SENSE and REPORT LUNS execute normally and do
        // not consume the pending unit attention.
        for exempt in [0x12u8, 0x03, 0xA0] {
            assert_eq!(queue.take_for_opcode(exempt), None);
            assert!(!queue.is_empty());
        }

        // The next ordinary command (TEST UNIT READY here) is pre-empted.
        assert_eq!(
            queue.take_for_opcode(0x00),
            Some(Sense::MEDIUM_MAY_HAVE_CHANGED)
        );
        assert!(queue.is_empty());
        // And once consumed, ordinary commands proceed.
        assert_eq!(queue.take_for_opcode(0x00), None);
    }

    #[test]
    fn opcode_names_cover_the_mmc_data_disc_set() {
        let cases = [
            (0x00, "TEST UNIT READY"),
            (0x03, "REQUEST SENSE"),
            (0x04, "FORMAT UNIT"),
            (0x12, "INQUIRY"),
            (0x15, "MODE SELECT (6)"),
            (0x1A, "MODE SENSE (6)"),
            (0x1B, "START STOP UNIT"),
            (0x1E, "PREVENT/ALLOW MEDIUM REMOVAL"),
            (0x23, "READ FORMAT CAPACITIES"),
            (0x25, "READ CAPACITY (10)"),
            (0x28, "READ (10)"),
            (0x2A, "WRITE (10)"),
            (0x2B, "SEEK (10)"),
            (0x2F, "VERIFY (10)"),
            (0x35, "SYNCHRONIZE CACHE (10)"),
            (0x43, "READ TOC/PMA/ATIP"),
            (0x46, "GET CONFIGURATION"),
            (0x4A, "GET EVENT STATUS NOTIFICATION"),
            (0x51, "READ DISC INFORMATION"),
            (0x52, "READ TRACK INFORMATION"),
            (0x53, "RESERVE TRACK"),
            (0x54, "SEND OPC INFORMATION"),
            (0x55, "MODE SELECT (10)"),
            (0x5A, "MODE SENSE (10)"),
            (0x5B, "CLOSE TRACK/SESSION"),
            (0x5C, "READ BUFFER CAPACITY"),
            (0x5D, "SEND CUE SHEET"),
            (0xA1, "BLANK"),
            (0xA8, "READ (12)"),
            (0xAA, "WRITE (12)"),
            (0xAC, "GET PERFORMANCE"),
            (0xAD, "READ DISC STRUCTURE"),
            (0xB6, "SET STREAMING"),
            (0xBB, "SET CD SPEED"),
            (0xBE, "READ CD"),
        ];
        for (opcode, name) in cases {
            assert_eq!(opcode_name(opcode), name, "opcode {opcode:02X}h");
        }
    }

    #[test]
    fn opcode_name_unknown_for_everything_else() {
        // A sample of unimplemented / non-MMC opcodes, including REPORT
        // LUNS (exempt from unit attention but not in the named set).
        for opcode in [0x01u8, 0x08, 0x1D, 0x29, 0xA0, 0xC0, 0xFF] {
            assert_eq!(opcode_name(opcode), "UNKNOWN", "opcode {opcode:02X}h");
        }
    }

    #[test]
    fn command_handler_trait_is_object_safe_enough_for_dispatch() {
        struct AlwaysInvalid;
        impl CommandHandler for AlwaysInvalid {
            fn execute(&mut self, cdb: &[u8], _data_out: &[u8]) -> Response {
                match Cdb::new(cdb).opcode() {
                    Some(_) => Response::check(Sense::INVALID_COMMAND),
                    None => Response::check(Sense::INVALID_FIELD_IN_CDB),
                }
            }
        }
        let mut handler = AlwaysInvalid;
        let response = handler.execute(&[0xFF], &[]);
        assert_eq!(response.sense, Some(Sense::INVALID_COMMAND));
        let response = handler.execute(&[], &[]);
        assert_eq!(response.sense, Some(Sense::INVALID_FIELD_IN_CDB));
    }
}
