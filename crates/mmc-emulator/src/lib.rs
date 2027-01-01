//! MMC optical-drive emulator for VirtualBurn (Phase 3).
//!
//! [`MmcDrive`] answers SCSI CDBs the way recorder firmware does, over the
//! sector-level backend in `virtual-drive`. Command semantics, parameter
//! layouts, feature/profile codes, and sense triples follow the T10
//! MMC (Multimedia Commands) and SPC (SCSI Primary Commands) command
//! sets, as summarised in `docs/driver-architecture.md` §9 and
//! `docs/roadmap.md` Phase 3. This is an original implementation from
//! those specifications: no code is taken from any existing burning or
//! virtual-drive project (several are GPL/LGPL; VirtualBurn is CC0).
//!
//! There is no driver and no transport here: a caller (test harness now,
//! the Phase 4 emulator service later) hands [`MmcDrive::execute`] a raw
//! CDB plus the data-out payload and gets back a [`Response`] with a
//! status, a data-in payload already truncated to the CDB's allocation
//! length, and sense data on CHECK CONDITION. `execute` never panics on
//! any input; malformed CDBs are CHECK CONDITIONs, not crashes.
//!
//! # Model
//!
//! One drive, one loaded disc at a time, plus an "ejected" slot: ejecting
//! moves the disc there so [`MmcDrive::load`] (or START STOP UNIT with
//! LoEj+Start) can re-insert the same disc, the way a tray left open
//! still holds the disc. Inserting a different disc while one sits in
//! the ejected slot discards the ejected disc (the operator took it out).
//! The disc itself is a single sequential data track in a single
//! session: WRITE must land exactly at the next writable address.
//! Multisession appends, rewritable erase/format, audio, and disc-at-once
//! are Phase 6; the commands for them (BLANK, FORMAT UNIT, SEND CUE
//! SHEET, READ CD) are rejected with INVALID COMMAND even when no media
//! is loaded — an unimplemented opcode is unimplemented regardless of
//! tray state.
//!
//! # No-media behaviour
//!
//! With the tray empty, media commands fail with MEDIUM NOT PRESENT
//! (`02/3A/00`). These commands succeed without media, because clients
//! use them to discover the drive itself: INQUIRY, REQUEST SENSE,
//! GET CONFIGURATION (current profile `0000h`), GET EVENT STATUS
//! NOTIFICATION, READ FORMAT CAPACITIES (descriptor type `11b`, zero
//! blocks), MODE SENSE (zero-capacity block descriptor), MODE SELECT,
//! PREVENT/ALLOW MEDIUM REMOVAL, START STOP UNIT, READ BUFFER CAPACITY,
//! GET PERFORMANCE (CD defaults), SET CD SPEED, and SET STREAMING.
//! TEST UNIT READY reports MEDIUM NOT PRESENT, as firmware does.
//!
//! # Unit attention
//!
//! Loading, ejecting, or swapping media queues a MEDIUM MAY HAVE CHANGED
//! (`06/28/00`) unit attention and a media-class event for GET EVENT
//! STATUS NOTIFICATION. The next non-exempt command fails once with that
//! sense (INQUIRY, REQUEST SENSE, and REPORT LUNS are exempt, per SPC);
//! REQUEST SENSE instead reports and clears it. There is no power-on
//! unit attention: a freshly constructed drive answers immediately.
//! Mode-parameter changes do not queue MODE PARAMETERS CHANGED — with a
//! single initiator that would only fail the client's own next command.
//!
//! # Honesty rules
//!
//! GET CONFIGURATION advertises only features that are implemented:
//! notably not Sector Erasable (`0022h`), Formattable (`0023h`),
//! Restricted Overwrite (`0026h`), or CD Track-at-Once / Session-at-Once
//! mastering (`002Dh`/`002Eh`). READ TOC/PMA/ATIP implements formats 0
//! (TOC) and 1 (session info) only; full TOC, PMA, and ATIP are rejected
//! with INVALID FIELD IN CDB. Speeds, buffer size, and capability bits
//! are plausible constants for a fast virtual recorder, documented at
//! their definitions; several rarely-read parameter bytes are simplified
//! where MMC leaves room, and each such choice is noted in the code.

use std::fmt;
use std::path::Path;

use scsi_emulator::{
    opcode_name, truncate_to_allocation, Cdb, CommandHandler, Response, Sense, Status,
    UnitAttentionQueue,
};
use virtual_drive::{DiscInfo, DriveError, VirtualDrive};
use virtualburn_core::{DiscState, MediaDefinition, MediaFamily, MediaType, SECTOR_SIZE};

/// INQUIRY vendor identification (8 bytes, space-padded on the wire).
///
/// One definition site on purpose: Fred has not yet ruled on the final
/// vendor/product strings (roadmap Phase 3), so changing them later is a
/// one-line edit here.
pub const VENDOR_ID: &str = "VIRTBURN";
/// INQUIRY product identification (space-padded to 16 bytes on the wire).
pub const PRODUCT_ID: &str = "VirtualBurn RW";
/// INQUIRY product revision level (4 bytes on the wire).
pub const PRODUCT_REVISION: &str = "1.00";

/// Unit serial number reported by INQUIRY VPD page `80h`.
const SERIAL_NUMBER: &str = "VB0000000001";
/// Advertised data buffer size: 2 MiB (READ BUFFER CAPACITY, mode page
/// `2Ah`). A virtual drive has no real buffer; 2 MiB is a plausible
/// recorder figure and bounds nothing in this implementation.
const BUFFER_BYTES: u32 = 2 * 1024 * 1024;

/// Largest single READ/WRITE/VERIFY transfer, in sectors (64 MiB).
/// A hostile or buggy CDB must not force a multi-gigabyte allocation;
/// clients chunk transfers well below this in practice.
pub const MAX_TRANSFER_SECTORS: u64 = 32_768;
/// Fastest CD speed advertised, in kB/s as SET CD SPEED counts them:
/// 48x, where 1x CD is 176.4 kB/s raw (2352 bytes x 75 frames/s), so
/// 48 x 176.4 = 8467.2, reported as 8467 like real 48x recorders.
const CD_MAX_KBPS: u32 = 8467;
/// Fastest DVD speed advertised, in kB/s: 16x, where 1x DVD is
/// 1385 kB/s, so 16 x 1385 = 22160.
const DVD_MAX_KBPS: u32 = 22160;
/// GET PERFORMANCE end LBA with no media loaded: the last sector of an
/// 80-minute CD blank (360,000 sectors), matching the CD speed defaults
/// reported in that state.
const NO_MEDIA_END_LBA: u64 = 359_999;

/// Errors from the media-management API ([`MmcDrive::insert_blank`] and
/// friends). CDB execution does not use this type; it reports sense data.
#[derive(Debug)]
pub enum MmcError {
    /// The sector backend failed (I/O, corrupt sidecar, clobber refusal).
    Drive(DriveError),
    /// Eject was attempted while medium removal is prevented.
    RemovalPrevented,
    /// Insert/load was attempted while a disc is already loaded.
    MediaAlreadyPresent,
    /// Eject/load was attempted with nothing to eject or load.
    NoMedia,
    /// The supplied media/image is not usable as a disc. Reserved for
    /// media validation the backend cannot express; current insert paths
    /// surface backend failures as [`MmcError::Drive`].
    InvalidMedia(String),
}

impl fmt::Display for MmcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MmcError::Drive(err) => write!(f, "{err}"),
            MmcError::RemovalPrevented => {
                write!(f, "medium removal is prevented (drive is locked)")
            }
            MmcError::MediaAlreadyPresent => {
                write!(f, "a disc is already loaded in the drive")
            }
            MmcError::NoMedia => write!(f, "no media in the drive"),
            MmcError::InvalidMedia(msg) => write!(f, "invalid media: {msg}"),
        }
    }
}

impl std::error::Error for MmcError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            MmcError::Drive(err) => Some(err),
            _ => None,
        }
    }
}

impl From<DriveError> for MmcError {
    fn from(err: DriveError) -> Self {
        MmcError::Drive(err)
    }
}

/// A point-in-time view of the drive for UI/status callers, without
/// speaking CDBs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriveSnapshot {
    /// A disc is loaded and addressable.
    pub media_present: bool,
    /// An ejected disc is still in the tray slot and can be re-loaded.
    pub ejected_media_present: bool,
    /// Loaded disc state, if any.
    pub state: Option<DiscState>,
    /// Loaded disc media type, if any.
    pub media_type: Option<MediaType>,
    /// Loaded disc capacity in 2048-byte sectors, if any.
    pub capacity_sectors: Option<u64>,
    /// Written high-water mark of the loaded disc, if any.
    pub written_sectors: Option<u64>,
    /// Whether PREVENT/ALLOW MEDIUM REMOVAL currently locks the tray.
    pub prevent_removal: bool,
}

/// Stored MODE SELECT write-parameters page (`05h`), kept as the full
/// 52-byte page so fields this emulator does not interpret (media
/// catalog number, ISRC, packet size) round-trip through MODE SENSE.
#[derive(Debug, Clone)]
struct WriteParameters {
    page: Vec<u8>,
}

impl Default for WriteParameters {
    fn default() -> Self {
        // MMC write-parameters page layout: byte 2 test write|BUFE|
        // write type, byte 3 multi-session (bits 7-6) | FP/copy bits |
        // track mode (bits 3-0), byte 4 data block type, byte 5 link
        // size, byte 6 reserved, byte 7 host application code,
        // byte 8 session format,
        // bytes 10..14 packet size, bytes 14..16 audio pause length,
        // bytes 16..32 media catalog number, bytes 32..48 ISRC,
        // bytes 48..52 sub-header. Defaults: buffer-underrun protection
        // on, write type 1 (track-at-once), multi-session 0 (no next
        // session planned), track mode 4 (data, uninterrupted), data
        // block type 8 (Mode 1, 2048-byte user data — the only sector
        // type VirtualBurn writes), session format 0 (CD-DA/CD-ROM),
        // audio pause 150 frames.
        let mut page = vec![0u8; 52];
        page[0] = 0x80 | 0x05; // PS (savable) + page code
        page[1] = 0x32; // page length
        page[2] = 0x40 | 1; // BUFE + TAO
        page[3] = 4; // multi-session 0 + track mode 4 (data)
        page[4] = 8; // data block type: Mode 1 2048
        page[14..16].copy_from_slice(&150u16.to_be_bytes());
        WriteParameters { page }
    }
}

impl WriteParameters {
    fn write_type(&self) -> u8 {
        self.page[2] & 0x0F
    }
    fn multi_session(&self) -> u8 {
        self.page[3] >> 6
    }
    fn track_mode(&self) -> u8 {
        self.page[3] & 0x0F
    }
}

/// The virtual MMC recorder. See the crate docs for the model.
pub struct MmcDrive {
    /// Loaded disc, if any.
    drive: Option<VirtualDrive>,
    /// Ejected disc still in the tray, re-loadable with [`Self::load`].
    ejected: Option<VirtualDrive>,
    /// PREVENT/ALLOW MEDIUM REMOVAL lock. Persists across media changes,
    /// like a real tray lock.
    prevent_removal: bool,
    /// Queued unit-attention conditions.
    unit_attention: UnitAttentionQueue,
    /// Sense from the most recent CHECK CONDITION, for REQUEST SENSE.
    last_sense: Option<Sense>,
    /// Pending media-class event code for GET EVENT STATUS
    /// NOTIFICATION: 2 = new media, 3 = media removal. Consumed once.
    media_event: Option<u8>,
    /// Stored write-parameters mode page.
    write_parameters: WriteParameters,
    /// Client-set read speed in kB/s (SET CD SPEED / SET STREAMING);
    /// `None` means "drive maximum for the loaded media family".
    read_speed_kbps: Option<u32>,
    /// Client-set write speed in kB/s; see `read_speed_kbps`.
    write_speed_kbps: Option<u32>,
}

impl Default for MmcDrive {
    fn default() -> Self {
        Self::new()
    }
}

impl MmcDrive {
    /// An empty drive: tray closed, no media, removal allowed.
    pub fn new() -> Self {
        MmcDrive {
            drive: None,
            ejected: None,
            prevent_removal: false,
            unit_attention: UnitAttentionQueue::new(),
            last_sense: None,
            media_event: None,
            write_parameters: WriteParameters::default(),
            read_speed_kbps: None,
            write_speed_kbps: None,
        }
    }

    /// Insert a fresh blank disc backed by a new file at `backing_path`.
    ///
    /// Fails with [`MmcError::MediaAlreadyPresent`] if a disc is loaded
    /// (checked before the backing file is created, so a refused insert
    /// leaves no file behind), and with [`MmcError::Drive`] if the
    /// backend refuses (e.g. the backing file already exists). A disc
    /// sitting in the ejected slot is discarded. Raises a
    /// MEDIUM MAY HAVE CHANGED unit attention and a new-media event.
    pub fn insert_blank(
        &mut self,
        backing_path: &Path,
        media: MediaDefinition,
    ) -> Result<(), MmcError> {
        if self.drive.is_some() {
            return Err(MmcError::MediaAlreadyPresent);
        }
        let drive = VirtualDrive::create(backing_path, media)?;
        self.load_disc(drive);
        Ok(())
    }

    /// Insert an existing VirtualBurn disc (backing file + sidecar) in
    /// whatever state it was left in — blank, partially written,
    /// appendable, or finalized. A disc whose sidecar says "ejected" is
    /// loaded into the drive. Same failure and event rules as
    /// [`Self::insert_blank`].
    pub fn insert_existing(&mut self, backing_path: &Path) -> Result<(), MmcError> {
        if self.drive.is_some() {
            return Err(MmcError::MediaAlreadyPresent);
        }
        let mut drive = VirtualDrive::open(backing_path)?;
        if drive.state() == DiscState::Ejected {
            drive.insert()?;
        }
        if drive.state() == DiscState::NoMedia {
            return Err(MmcError::InvalidMedia(
                "sidecar describes a slot with no media".to_string(),
            ));
        }
        self.load_disc(drive);
        Ok(())
    }

    /// Insert an existing image file (e.g. an ISO) as finalized,
    /// read-only media of `media_type`. Writes report WRITE PROTECTED.
    /// Same failure and event rules as [`Self::insert_blank`].
    pub fn insert_image(
        &mut self,
        image_path: &Path,
        media_type: MediaType,
    ) -> Result<(), MmcError> {
        if self.drive.is_some() {
            return Err(MmcError::MediaAlreadyPresent);
        }
        let drive = VirtualDrive::open_image(image_path, media_type)?;
        self.load_disc(drive);
        Ok(())
    }

    /// Eject the loaded disc into the ejected slot, syncing it first.
    /// The disc stays re-loadable via [`Self::load`]. Fails with
    /// [`MmcError::RemovalPrevented`] while the tray is locked and
    /// [`MmcError::NoMedia`] when empty. Raises unit attention and a
    /// media-removal event.
    ///
    /// The backend's own eject is deliberately not used: the sidecar
    /// keeps describing the disc's real state (writing/appendable/…)
    /// rather than "ejected", so dropping the drive after an eject and
    /// re-inserting the backing file later restores the exact state.
    pub fn eject(&mut self) -> Result<(), MmcError> {
        if self.prevent_removal {
            return Err(MmcError::RemovalPrevented);
        }
        if self.drive.is_none() {
            return Err(MmcError::NoMedia);
        }
        self.eject_loaded().map_err(MmcError::Drive)
    }

    /// Re-insert the ejected disc, if one is in the tray slot. Fails
    /// with [`MmcError::MediaAlreadyPresent`] if a disc is loaded and
    /// [`MmcError::NoMedia`] if the ejected slot is empty.
    pub fn load(&mut self) -> Result<(), MmcError> {
        if self.drive.is_some() {
            return Err(MmcError::MediaAlreadyPresent);
        }
        match self.ejected.take() {
            Some(drive) => {
                self.drive = Some(drive);
                self.note_media_change(2);
                Ok(())
            }
            None => Err(MmcError::NoMedia),
        }
    }

    /// Current drive/disc status for UI callers.
    pub fn snapshot(&self) -> DriveSnapshot {
        let info = self.info();
        DriveSnapshot {
            media_present: self.drive.is_some(),
            ejected_media_present: self.ejected.is_some(),
            state: info.map(|i| i.state),
            media_type: info.map(|i| i.media_type),
            capacity_sectors: info.map(|i| i.capacity_sectors),
            written_sectors: info.map(|i| i.written_sectors),
            prevent_removal: self.prevent_removal,
        }
    }

    /// Place a disc in the drive, discarding any ejected disc, and
    /// signal the media change.
    fn load_disc(&mut self, drive: VirtualDrive) {
        self.ejected = None;
        self.drive = Some(drive);
        self.note_media_change(2);
    }

    /// Sync and move the loaded disc to the ejected slot. Caller has
    /// already checked media presence and the removal lock.
    fn eject_loaded(&mut self) -> Result<(), DriveError> {
        if let Some(drive) = self.drive.as_mut() {
            drive.sync()?;
        }
        self.ejected = self.drive.take();
        self.note_media_change(3);
        Ok(())
    }

    fn note_media_change(&mut self, event_code: u8) {
        self.unit_attention.push(Sense::MEDIUM_MAY_HAVE_CHANGED);
        self.media_event = Some(event_code);
    }

    /// Backend snapshot of the loaded disc, if any.
    fn info(&self) -> Option<DiscInfo> {
        self.drive.as_ref().map(|drive| drive.disc_info())
    }

    /// Effective read speed in kB/s for the loaded media family (CD
    /// defaults when empty), clamped to the family maximum.
    fn effective_read_kbps(&self) -> u32 {
        effective_kbps(self.read_speed_kbps, self.info().map(|i| i.media_type))
    }

    /// Effective write speed in kB/s; see [`Self::effective_read_kbps`].
    fn effective_write_kbps(&self) -> u32 {
        effective_kbps(self.write_speed_kbps, self.info().map(|i| i.media_type))
    }
}

/// Family speed ceiling in kB/s; no media means CD defaults.
fn family_max_kbps(media_type: Option<MediaType>) -> u32 {
    match media_type.map(|m| m.family()) {
        Some(MediaFamily::Dvd) => DVD_MAX_KBPS,
        _ => CD_MAX_KBPS,
    }
}

fn effective_kbps(stored: Option<u32>, media_type: Option<MediaType>) -> u32 {
    let max = family_max_kbps(media_type);
    stored.map(|speed| speed.min(max)).unwrap_or(max)
}

/// Minimum CDB length for each implemented opcode, or `None` for an
/// opcode this drive does not implement. The four Phase 6 opcodes
/// (FORMAT UNIT, SEND CUE SHEET, BLANK, READ CD) are deliberately
/// absent: they report INVALID COMMAND at any CDB length.
fn minimum_cdb_len(opcode: u8) -> Option<usize> {
    Some(match opcode {
        0x00 | 0x03 | 0x12 | 0x15 | 0x1A | 0x1B | 0x1E => 6,
        0x23 | 0x25 | 0x28 | 0x2A | 0x2B | 0x2F | 0x35 | 0x43 | 0x46 | 0x4A | 0x51 | 0x52
        | 0x53 | 0x54 | 0x55 | 0x5A | 0x5B | 0x5C => 10,
        0xA8 | 0xAA | 0xAC | 0xAD | 0xB6 | 0xBB => 12,
        _ => return None,
    })
}

impl MmcDrive {
    /// Execute one CDB with its data-out payload.
    ///
    /// Never panics, whatever the input: an empty CDB is INVALID FIELD
    /// IN CDB, a short CDB for a known opcode is INVALID FIELD IN CDB,
    /// and an unknown opcode is INVALID COMMAND. A pending unit
    /// attention pre-empts every command except INQUIRY, REQUEST SENSE,
    /// and REPORT LUNS (SPC exemptions); REPORT LUNS itself is not
    /// implemented, so after the exemption it reports INVALID COMMAND
    /// without consuming the unit attention.
    pub fn execute(&mut self, cdb: &[u8], data_out: &[u8]) -> Response {
        let Some(&opcode) = cdb.first() else {
            return self.check(Sense::INVALID_FIELD_IN_CDB);
        };
        if let Some(sense) = self.unit_attention.take_for_opcode(opcode) {
            return self.check(sense);
        }
        let Some(minimum) = minimum_cdb_len(opcode) else {
            return self.check(Sense::INVALID_COMMAND);
        };
        if cdb.len() < minimum {
            return self.check(Sense::INVALID_FIELD_IN_CDB);
        }
        match opcode {
            0x00 => self.test_unit_ready(),
            0x03 => self.request_sense(cdb),
            0x12 => self.inquiry(cdb),
            0x15 => self.mode_select(cdb, data_out, false),
            0x1A => self.mode_sense(cdb, false),
            0x1B => self.start_stop_unit(cdb),
            0x1E => self.prevent_allow_removal(cdb),
            0x23 => self.read_format_capacities(cdb),
            0x25 => self.read_capacity(),
            0x28 => self.read(cdb, false),
            0x2A => self.write(cdb, data_out, false),
            0x2B => self.seek(cdb),
            0x2F => self.verify(cdb, data_out),
            0x35 => self.synchronize_cache(),
            0x43 => self.read_toc(cdb),
            0x46 => self.get_configuration(cdb),
            0x4A => self.get_event_status(cdb),
            0x51 => self.read_disc_information(cdb),
            0x52 => self.read_track_information(cdb),
            0x53 => self.reserve_track(cdb),
            0x54 => self.send_opc(),
            0x55 => self.mode_select(cdb, data_out, true),
            0x5A => self.mode_sense(cdb, true),
            0x5B => self.close_track_session(cdb),
            0x5C => self.read_buffer_capacity(cdb),
            0xA8 => self.read(cdb, true),
            0xAA => self.write(cdb, data_out, true),
            0xAC => self.get_performance(cdb),
            0xAD => self.read_disc_structure(cdb),
            0xB6 => self.set_streaming(cdb, data_out),
            0xBB => self.set_cd_speed(cdb),
            _ => self.check(Sense::INVALID_COMMAND),
        }
    }

    /// CHECK CONDITION response; also remembered for REQUEST SENSE.
    fn check(&mut self, sense: Sense) -> Response {
        self.last_sense = Some(sense);
        Response::check(sense)
    }

    /// GOOD response with data-in truncated to the allocation length.
    fn good_data(&mut self, data: Vec<u8>, allocation: usize) -> Response {
        Response::good(truncate_to_allocation(data, allocation))
    }

    /// Loaded-disc info, or the MEDIUM NOT PRESENT response to return.
    /// For media commands the no-media check runs before CDB field
    /// validation (after the length check in `execute`): an empty tray
    /// is the answer clients branch on first.
    fn require_media(&mut self) -> Result<DiscInfo, Response> {
        match self.info() {
            Some(info) => Ok(info),
            None => Err(self.check(Sense::MEDIUM_NOT_PRESENT)),
        }
    }

    fn test_unit_ready(&mut self) -> Response {
        if self.drive.is_some() {
            Response::good_empty()
        } else if self.ejected.is_some() {
            // Disc sitting in the open tray.
            self.check(Sense::MEDIUM_NOT_PRESENT_TRAY_OPEN)
        } else {
            self.check(Sense::MEDIUM_NOT_PRESENT)
        }
    }

    fn request_sense(&mut self, cdb: &[u8]) -> Response {
        // Allocation length is CDB byte 4. Report a pending unit
        // attention first, else the last CHECK CONDITION's sense, else
        // NO SENSE; whatever is reported is cleared, even if the
        // allocation length truncates it away.
        let allocation = cdb[4] as usize;
        let sense = match self.unit_attention.pop() {
            Some(ua) => {
                // Reporting the unit attention supersedes any older
                // stored sense; it must not resurface next time.
                self.last_sense = None;
                ua
            }
            None => self.last_sense.take().unwrap_or(Sense::NO_SENSE),
        };
        self.good_data(sense.to_fixed_bytes().to_vec(), allocation)
    }

    fn inquiry(&mut self, cdb: &[u8]) -> Response {
        let view = Cdb::new(cdb);
        let evpd = cdb[1] & 0x01 != 0;
        let page = cdb[2];
        let allocation = view.be16(3).unwrap_or(0) as usize;
        if !evpd {
            if page != 0 {
                return self.check(Sense::INVALID_FIELD_IN_CDB);
            }
            // Standard INQUIRY data, 36 bytes: peripheral device type
            // 05h (CD-ROM), removable medium, SPC version 05h, response
            // data format 02h with HiSup/NormACA bits (32h), additional
            // length 31, then vendor/product/revision space-padded.
            let mut data = vec![0u8; 36];
            data[0] = 0x05;
            data[1] = 0x80;
            data[2] = 0x05;
            data[3] = 0x32;
            data[4] = 31;
            put_padded(&mut data[8..16], VENDOR_ID);
            put_padded(&mut data[16..32], PRODUCT_ID);
            put_padded(&mut data[32..36], PRODUCT_REVISION);
            return self.good_data(data, allocation);
        }
        let data = match page {
            // Supported VPD pages.
            0x00 => vec![0x05, 0x00, 0x00, 0x03, 0x00, 0x80, 0x83],
            // Unit serial number.
            0x80 => {
                let mut data = vec![0x05, 0x80, 0x00, SERIAL_NUMBER.len() as u8];
                data.extend_from_slice(SERIAL_NUMBER.as_bytes());
                data
            }
            // Device identification: one descriptor, code set 1
            // (binary), PIV set, association 0 (logical unit),
            // designator type 3 (NAA), 8-byte designator. The
            // designator value is a fixed constant, not a registered
            // NAA — documented simplification for a virtual drive.
            0x83 => {
                let mut data = vec![0x05, 0x83, 0x00, 12, 0x01, 0x83, 0x00, 8];
                data.extend_from_slice(b"VIRTBURN");
                data
            }
            _ => return self.check(Sense::INVALID_FIELD_IN_CDB),
        };
        self.good_data(data, allocation)
    }

    fn get_configuration(&mut self, cdb: &[u8]) -> Response {
        let view = Cdb::new(cdb);
        let request_type = cdb[1] & 0x03;
        let starting_feature = view.be16(2).unwrap_or(0);
        let allocation = view.be16(7).unwrap_or(0) as usize;
        if request_type == 3 {
            return self.check(Sense::INVALID_FIELD_IN_CDB);
        }
        let info = self.info();
        let current_profile = info.map(|i| i.media_type.profile_code()).unwrap_or(0);
        let features = self.features(info);
        let mut data = vec![0u8; 8];
        data[6..8].copy_from_slice(&current_profile.to_be_bytes());
        for feature in features {
            let included = match request_type {
                // RT 0: every feature from the starting feature on.
                0 => feature.code >= starting_feature,
                // RT 1: current features only, from the starting one on.
                1 => feature.current && feature.code >= starting_feature,
                // RT 2: only the starting feature, if it exists.
                _ => feature.code == starting_feature,
            };
            if included {
                feature.write_to(&mut data);
            }
        }
        // Data length counts everything after its own 4 bytes.
        let length = (data.len() - 4) as u32;
        data[0..4].copy_from_slice(&length.to_be_bytes());
        self.good_data(data, allocation)
    }

    /// The feature list GET CONFIGURATION reports. Only implemented
    /// features appear; "current" follows the loaded media and state.
    fn features(&self, info: Option<DiscInfo>) -> Vec<Feature> {
        let media_type = info.map(|i| i.media_type);
        let writable = matches!(
            info.map(|i| i.state),
            Some(DiscState::Blank) | Some(DiscState::Writing)
        ) && !info.map(|i| i.read_only_image).unwrap_or(false);
        let family = media_type.map(|m| m.family());

        // Profile list: every profile this drive can read or write,
        // with the current bit on the loaded media's profile. 0008h is
        // CD-ROM and 0010h DVD-ROM (read-only profiles for finalized
        // discs of unknown origin); the rest are the writable media.
        let mut profile_data = Vec::new();
        for profile in [
            0x0008u16, 0x0009, 0x000A, 0x0010, 0x0011, 0x0014, 0x001A, 0x001B,
        ] {
            profile_data.extend_from_slice(&profile.to_be_bytes());
            let current = media_type.map(|m| m.profile_code()) == Some(profile);
            profile_data.push(u8::from(current));
            profile_data.push(0);
        }

        let mut random_readable = vec![0u8; 8];
        random_readable[0..4].copy_from_slice(&(SECTOR_SIZE as u32).to_be_bytes());
        random_readable[4..6].copy_from_slice(&1u16.to_be_bytes()); // blocking factor

        vec![
            Feature::new(0x0000, 0, true, profile_data),
            // Core: physical interface standard 1 (SCSI family), no
            // INQ2/DBE bits claimed.
            Feature::new(0x0001, 2, true, vec![0, 0, 0, 1, 0, 0, 0, 0]),
            // Morphing: no operational-change events claimed.
            Feature::new(0x0002, 0, true, vec![0, 0, 0, 0]),
            // Removable Medium byte 4: loading mechanism 1 (tray) in
            // bits 7-5, Eject bit 3, Lock bit 0; byte 5 reserved.
            Feature::new(0x0003, 0, true, vec![0x29, 0, 0, 0]),
            // Write Protect: the current bit means the host may
            // change the persistent write-protect state, which this
            // drive does not support — never current, whatever disc
            // is loaded. No software/persistent switches claimed.
            Feature::new(0x0004, 0, false, vec![0, 0, 0, 0]),
            Feature::media(0x0010, 0, info.is_some(), random_readable),
            // MultiRead (001Dh) and CD Read (001Eh) are deliberately
            // NOT advertised: both normatively require READ CD, which
            // is Phase 6. DVD Read's required READ DISC STRUCTURE
            // format 00h is implemented.
            Feature::media(0x001F, 0, family == Some(MediaFamily::Dvd), vec![0; 4]),
            // Incremental Streaming Writable, version 1, additional
            // length 4: bytes 4-5 data block types supported (01 00
            // encodes type 8, Mode 1 2048), byte 6 BUF bit set
            // (buffer-underrun protection is inherent), byte 7
            // reserved. Current only while blank/writing media can
            // accept writes.
            Feature::media(0x0021, 1, writable, vec![0x01, 0x00, 0x40, 0]),
            // DVD+RW / DVD+R: byte 4 bit 0 is the Write bit, set while
            // the loaded disc of that type is still writable.
            Feature::media(
                0x002A,
                0,
                media_type == Some(MediaType::DvdPlusRw),
                vec![u8::from(writable), 0, 0, 0],
            ),
            Feature::media(
                0x002B,
                0,
                media_type == Some(MediaType::DvdPlusR),
                vec![u8::from(writable), 0, 0, 0],
            ),
            // CD Track at Once: TAO write type is accepted and
            // honoured as sequential track writing, so the feature is
            // advertised for CD media; payload bits (subcode etc.)
            // unclaimed.
            Feature::media(
                0x002D,
                0,
                family == Some(MediaFamily::Cd) && writable,
                vec![0, 0, 0, 0],
            ),
            // DVD-R/-RW Write, version 1: byte 4 bit 1 marks DVD-RW
            // support, bit 2 test write (not claimed), bit 6 BUF.
            // Note the DVD-RW bit normatively pairs with BLANK
            // support, which is Phase 6 — documented gap.
            Feature::media(
                0x002F,
                1,
                matches!(media_type, Some(MediaType::DvdR) | Some(MediaType::DvdRw)),
                vec![
                    0x40 | (u8::from(media_type == Some(MediaType::DvdRw)) << 1),
                    0,
                    0,
                    0,
                ],
            ),
            // Real Time Streaming, version 3: only the SCS bit
            // (SET STREAMING) is claimed; SW/WSPD would oblige
            // GET PERFORMANCE types 1/3, which are rejected.
            Feature::new(0x0107, 3, true, vec![0x08, 0, 0, 0]),
        ]
    }

    fn get_event_status(&mut self, cdb: &[u8]) -> Response {
        let view = Cdb::new(cdb);
        // Polled bit: asynchronous notification is not supported.
        if cdb[1] & 0x01 == 0 {
            return self.check(Sense::INVALID_FIELD_IN_CDB);
        }
        let class_bitmap = cdb[4];
        let allocation = view.be16(7).unwrap_or(0) as usize;
        // Supported notification classes: media class (4) only.
        let mut data = vec![0u8; 4];
        data[3] = 0x10;
        if class_bitmap & 0x10 != 0 {
            // Media event descriptor, consumed once: event code 0 (no
            // change), 2 (new media), or 3 (media removal); media
            // status bit 1 = present, bit 0 = tray open (an ejected
            // disc is sitting in the slot); slots are always 0.
            data[2] = 4; // notification class, NEA clear
                         // Only consume the pending event if the allocation length
                         // actually lets the descriptor reach the host.
            let event = if allocation >= 8 {
                self.media_event.take().unwrap_or(0)
            } else {
                self.media_event.unwrap_or(0)
            };
            let mut media_status = 0u8;
            if self.drive.is_some() {
                media_status |= 0x02;
            }
            if self.ejected.is_some() {
                media_status |= 0x01;
            }
            data.extend_from_slice(&[event, media_status, 0, 0]);
        } else {
            data[2] = 0x80; // NEA: no event available for requested classes
        }
        let length = (data.len() - 2) as u16;
        data[0..2].copy_from_slice(&length.to_be_bytes());
        self.good_data(data, allocation)
    }
}

/// One GET CONFIGURATION feature descriptor.
struct Feature {
    code: u16,
    version: u8,
    /// Persistent bit: true only for permanent drive capabilities.
    /// Media-dependent features must report 0 on removable media.
    persistent: bool,
    current: bool,
    data: Vec<u8>,
}

impl Feature {
    fn new(code: u16, version: u8, current: bool, data: Vec<u8>) -> Self {
        Feature {
            code,
            version,
            persistent: true,
            current,
            data,
        }
    }

    /// A media-dependent feature: persistent bit clear, current
    /// follows the loaded disc.
    fn media(code: u16, version: u8, current: bool, data: Vec<u8>) -> Self {
        Feature {
            code,
            version,
            persistent: false,
            current,
            data,
        }
    }

    fn write_to(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.code.to_be_bytes());
        // Byte 2: version in bits 7-2, persistent bit 1, current bit 0.
        out.push((self.version << 2) | (u8::from(self.persistent) << 1) | u8::from(self.current));
        out.push(self.data.len() as u8);
        out.extend_from_slice(&self.data);
    }
}

/// Copy `text` into `field`, space-padding (and truncating) to fill it,
/// as INQUIRY identification fields require.
fn put_padded(field: &mut [u8], text: &str) {
    for slot in field.iter_mut() {
        *slot = b' ';
    }
    let bytes = text.as_bytes();
    let count = bytes.len().min(field.len());
    field[..count].copy_from_slice(&bytes[..count]);
}

impl MmcDrive {
    /// One mode page's current bytes, or `None` for an unknown page.
    /// Page lengths: `01h`/`1Ah` carry `0Ah` payload bytes, `05h`
    /// `32h`, `2Ah` `1Ch` (length byte excludes the 2 header bytes).
    fn mode_page(&self, page_code: u8) -> Option<Vec<u8>> {
        match page_code {
            0x01 => {
                // Read/write error recovery: no AWRE/ARRE/TB/RC bits,
                // read and write retry counts 10, recovery time limit
                // 0 (drive default). Plausible constants; nothing in
                // the backend retries.
                let mut page = vec![0u8; 12];
                page[0] = 0x01;
                page[1] = 0x0A;
                page[3] = 10; // read retry count
                page[8] = 10; // write retry count
                Some(page)
            }
            0x05 => Some(self.write_parameters.page.clone()),
            0x1A => {
                // Power condition: all timers zero (no idle/standby
                // spin-down in a virtual drive).
                let mut page = vec![0u8; 12];
                page[0] = 0x1A;
                page[1] = 0x0A;
                Some(page)
            }
            0x2A => {
                // CD/DVD capabilities and mechanical status. Bit
                // positions follow the MMC page layout as recalled;
                // rarely-read bits are simplified and the values are
                // honest about the media families supported.
                let mut page = vec![0u8; 30];
                page[0] = 0x2A;
                page[1] = 0x1C;
                // Byte 2 read capabilities (MMC-3 Table 361): bit 4
                // DVD-R Read, bit 3 DVD-ROM Read, bit 1 CD-RW Read,
                // bit 0 CD-R Read. Method 2 and DVD-RAM not claimed.
                page[2] = 0x1B;
                // Byte 3 write capabilities: bit 4 DVD-R Write, bit 1
                // CD-R/RW Write, bit 0 CD-R Write. Test Write and
                // DVD-RAM Write not claimed; the legacy page has no
                // DVD+R/+RW bits.
                page[3] = 0x13;
                // Byte 4: BUF bit 7 (buffer-underrun protection,
                // matching the write-parameters BUFE default).
                page[4] = 0x80;
                // Byte 6: loading mechanism 1 (tray) in bits 7-5,
                // Eject bit 3, Lock State bit 1 mirrors the removal
                // lock, Lock bit 0 (locking supported).
                page[6] = 0x20 | 0x08 | (u8::from(self.prevent_removal) << 1) | 0x01;
                // Byte 7: no SDP (changer disc-present) claim; this
                // is a single tray, presence comes from GESN/TUR.
                page[7] = 0x00;
                let max_read = DVD_MAX_KBPS as u16;
                let max_write = DVD_MAX_KBPS as u16;
                page[8..10].copy_from_slice(&max_read.to_be_bytes());
                page[10..12].copy_from_slice(&256u16.to_be_bytes()); // volume levels
                page[12..14].copy_from_slice(&((BUFFER_BYTES / 1024) as u16).to_be_bytes());
                page[14..16].copy_from_slice(&(self.effective_read_kbps() as u16).to_be_bytes());
                page[18..20].copy_from_slice(&max_write.to_be_bytes());
                page[20..22].copy_from_slice(&(self.effective_write_kbps() as u16).to_be_bytes());
                Some(page)
            }
            _ => None,
        }
    }

    fn mode_sense(&mut self, cdb: &[u8], ten_byte: bool) -> Response {
        let view = Cdb::new(cdb);
        let page_control = cdb[2] >> 6;
        let page_code = cdb[2] & 0x3F;
        // Subpage byte (CDB byte 3): only subpage 0 exists for these
        // pages. Ignore the byte rather than rejecting clients that
        // leave garbage in a field many treat as reserved; a nonzero
        // subpage request gets the subpage-0 page (documented
        // leniency, Phase 5 may revisit).
        let disable_block_descriptors = cdb[1] & 0x08 != 0;
        let allocation = if ten_byte {
            view.be16(7).unwrap_or(0) as usize
        } else {
            cdb[4] as usize
        };
        let page_codes: &[u8] = match page_code {
            0x3F => &[0x01, 0x05, 0x1A, 0x2A],
            0x01 | 0x05 | 0x1A | 0x2A => &[page_code],
            _ => return self.check(Sense::INVALID_FIELD_IN_CDB),
        };
        let info = self.info();
        let write_protected = info
            .map(|i| i.finalized || i.read_only_image)
            .unwrap_or(false);
        let device_specific = if write_protected { 0x80 } else { 0x00 };

        let mut body = Vec::new();
        if !disable_block_descriptors {
            // Density code 0, number of blocks (capacity, or 0 with no
            // media; clamped to the 24-bit field), block length 2048.
            let blocks = info
                .map(|i| i.capacity_sectors.min(0x00FF_FFFF) as u32)
                .unwrap_or(0);
            body.push(0);
            body.extend_from_slice(&blocks.to_be_bytes()[1..4]);
            body.push(0);
            body.extend_from_slice(&(SECTOR_SIZE as u32).to_be_bytes()[1..4]);
        }
        for &code in page_codes {
            let mut page = self.mode_page(code).expect("known page code");
            if page_control == 1 {
                // Changeable-values mask: page 05h write parameters
                // are changeable (bytes 2, 3, 4, 8 — write type,
                // multi-session/track mode, data block type, session
                // format); the other pages are read-only here. (PC 2
                // default and PC 3 saved both return current values;
                // there is no separate saved set, documented
                // simplification.)
                for byte in page.iter_mut().skip(2) {
                    *byte = 0;
                }
                if code == 0x05 {
                    for index in [2, 3, 4, 8] {
                        page[index] = 0xFF;
                    }
                }
            }
            body.extend_from_slice(&page);
        }

        // Headers: medium type 0, device-specific WP bit as above.
        let block_descriptor_len = if disable_block_descriptors { 0 } else { 8 };
        let mut data = Vec::new();
        if ten_byte {
            let total = 8 + body.len();
            data.extend_from_slice(&((total - 2) as u16).to_be_bytes());
            data.push(0); // medium type
            data.push(device_specific);
            data.push(0); // reserved
            data.push(0); // reserved
            data.extend_from_slice(&(block_descriptor_len as u16).to_be_bytes());
        } else {
            let total = 4 + body.len();
            data.push((total - 1).min(255) as u8);
            data.push(0); // medium type
            data.push(device_specific);
            data.push(block_descriptor_len as u8);
        }
        data.extend_from_slice(&body);
        self.good_data(data, allocation)
    }

    fn mode_select(&mut self, cdb: &[u8], data_out: &[u8], ten_byte: bool) -> Response {
        let view = Cdb::new(cdb);
        // PF bit: parameter format must be page format.
        if cdb[1] & 0x10 == 0 {
            return self.check(Sense::INVALID_FIELD_IN_CDB);
        }
        let parameter_length = if ten_byte {
            view.be16(7).unwrap_or(0) as usize
        } else {
            cdb[4] as usize
        };
        if parameter_length == 0 {
            return Response::good_empty();
        }
        if data_out.len() < parameter_length {
            return self.check(Sense::INVALID_FIELD_IN_PARAMETER_LIST);
        }
        let params = &data_out[..parameter_length];
        // Header + block descriptor walk. The block descriptor is
        // accepted and ignored (capacity/block size are not host-set).
        let (header_len, block_descriptor_len) = if ten_byte {
            if params.len() < 8 {
                return self.check(Sense::INVALID_FIELD_IN_PARAMETER_LIST);
            }
            (8usize, u16::from_be_bytes([params[6], params[7]]) as usize)
        } else {
            if params.len() < 4 {
                return self.check(Sense::INVALID_FIELD_IN_PARAMETER_LIST);
            }
            (4usize, params[3] as usize)
        };
        if block_descriptor_len % 8 != 0 || header_len + block_descriptor_len > params.len() {
            return self.check(Sense::INVALID_FIELD_IN_PARAMETER_LIST);
        }
        let mut offset = header_len + block_descriptor_len;
        // Validate everything before applying anything, so a rejected
        // MODE SELECT leaves the stored parameters untouched.
        let mut new_write_parameters: Option<Vec<u8>> = None;
        while offset < params.len() {
            if params.len() - offset < 2 {
                return self.check(Sense::INVALID_FIELD_IN_PARAMETER_LIST);
            }
            let page_code = params[offset] & 0x3F;
            let page_len = params[offset + 1] as usize;
            let total = 2 + page_len;
            if offset + total > params.len() {
                return self.check(Sense::INVALID_FIELD_IN_PARAMETER_LIST);
            }
            let page = &params[offset..offset + total];
            match page_code {
                0x05 => {
                    if total != 52 {
                        return self.check(Sense::INVALID_FIELD_IN_PARAMETER_LIST);
                    }
                    let candidate = WriteParameters {
                        page: page.to_vec(),
                    };
                    let write_type = candidate.write_type();
                    let multi_session = candidate.multi_session();
                    let track_mode = candidate.track_mode();
                    let session_format = page[8];
                    // Write types 0 (packet/incremental), 1 (TAO), and
                    // 2 (SAO — honoured as sequential single-track
                    // writing; DVD-R DAO flows select it) are the
                    // strategies this drive models; multi-session 0
                    // (no next session) and 3 (next session allowed —
                    // accepted, though appending is Phase 6 and will
                    // sequence-error at WRITE time); track mode 4/5
                    // (data); session format 0 only; data block type
                    // must be 8 (Mode 1, 2048-byte user data) — raw
                    // sector types are not silently reinterpreted.
                    if !matches!(write_type, 0 | 1 | 2)
                        || !matches!(multi_session, 0 | 3)
                        || !matches!(track_mode, 4 | 5)
                        || session_format != 0
                        || page[4] != 8
                    {
                        return self.check(Sense::INVALID_PARAMETER_VALUE);
                    }
                    let mut stored = page.to_vec();
                    stored[0] = 0x80 | 0x05;
                    new_write_parameters = Some(stored);
                }
                // Page 2Ah is capabilities/mechanical status: MMC
                // says it shall not be set via MODE SELECT.
                0x2A => return self.check(Sense::INVALID_FIELD_IN_PARAMETER_LIST),
                0x01 | 0x1A => {
                    // Read-only pages in practice: accept only an exact
                    // echo of current values (payload bytes; the PS bit
                    // in byte 0 is ignored).
                    let current = self.mode_page(page_code).expect("known page");
                    if page.len() != current.len() || page[2..] != current[2..] {
                        return self.check(Sense::INVALID_FIELD_IN_PARAMETER_LIST);
                    }
                }
                _ => return self.check(Sense::INVALID_FIELD_IN_PARAMETER_LIST),
            }
            offset += total;
        }
        if let Some(page) = new_write_parameters {
            self.write_parameters.page = page;
        }
        Response::good_empty()
    }

    fn read_capacity(&mut self) -> Response {
        let info = match self.require_media() {
            Ok(info) => info,
            Err(response) => return response,
        };
        // Blank/writing media report the full capacity; appendable and
        // finalized discs report the written extent (a disc finalized
        // blank, written 0, falls back to capacity). PMI bit ignored.
        let extent = match info.state {
            DiscState::Appendable | DiscState::Finalized if info.written_sectors > 0 => {
                info.written_sectors
            }
            _ => info.capacity_sectors,
        };
        let last_lba = extent.saturating_sub(1).min(u32::MAX as u64) as u32;
        let mut data = Vec::with_capacity(8);
        data.extend_from_slice(&last_lba.to_be_bytes());
        data.extend_from_slice(&(SECTOR_SIZE as u32).to_be_bytes());
        Response::good(data)
    }

    fn read_format_capacities(&mut self, cdb: &[u8]) -> Response {
        let allocation = Cdb::new(cdb).be16(7).unwrap_or(0) as usize;
        // One capacity descriptor. Type 01b unformatted (blank/writing),
        // 10b formatted (appendable/finalized), 11b no media — the
        // no-media case is GOOD, which is how clients probe an empty
        // tray. Block count is the media capacity.
        let (blocks, descriptor_type) = match self.info() {
            None => (0u64, 0x03u8),
            Some(info) => {
                let kind = match info.state {
                    DiscState::Blank | DiscState::Writing => 0x01,
                    _ => 0x02,
                };
                (info.capacity_sectors, kind)
            }
        };
        let mut data = vec![0u8; 4];
        data[3] = 8; // capacity descriptor bytes following the header
        data.extend_from_slice(&(blocks.min(u32::MAX as u64) as u32).to_be_bytes());
        data.push(descriptor_type);
        data.extend_from_slice(&(SECTOR_SIZE as u32).to_be_bytes()[1..4]);
        self.good_data(data, allocation)
    }

    fn read_disc_information(&mut self, cdb: &[u8]) -> Response {
        let info = match self.require_media() {
            Ok(info) => info,
            Err(response) => return response,
        };
        if cdb[1] & 0x07 != 0 {
            // Only the standard disc-information data type exists here.
            return self.check(Sense::INVALID_FIELD_IN_CDB);
        }
        let allocation = Cdb::new(cdb).be16(7).unwrap_or(0) as usize;
        // Disc status (bits 1-0): 0 empty, 1 incomplete, 2 complete.
        // Last-session state (bits 3-2): 0 empty, 1 incomplete,
        // 3 complete. Erasable is bit 4. Session/track counts follow
        // the single-session model; an appendable disc reports a second
        // (empty) session whose first/last track is the invisible
        // track 2, and finalizing from appendable still reports one
        // session (the appended session never materialised — Phase 6).
        let (status, last_session, sessions, first_track_last, last_track_last) = match info.state {
            DiscState::Blank => (0, 0, 1, 1, 1),
            DiscState::Writing => (1, 1, 1, 1, 1),
            DiscState::Appendable => (1, 0, 2, 2, 2),
            DiscState::Finalized => (2, 3, 1, 1, 1),
            _ => (0, 0, 1, 1, 1),
        };
        let mut data = vec![0u8; 34];
        data[0..2].copy_from_slice(&32u16.to_be_bytes());
        data[2] = status
            | (last_session << 2)
            | if info.media_type.properties().erasable {
                0x10
            } else {
                0
            };
        data[3] = 1; // first track number on disc
        data[4] = sessions;
        data[5] = first_track_last;
        data[6] = last_track_last;
        // Byte 7: DID_V/DBC_V/URU/Dbit/background-format status —
        // all zero (no disc ID, no bar code, no background format).
        // Byte 8 is the disc type; bytes 9..12 are the MSB halves of
        // the session/track counts (zero at this scale); bytes
        // 12..16 disc identification (zero, DID_V clear).
        data[8] = match info.media_type.family() {
            MediaFamily::Cd => 0x00,
            MediaFamily::Dvd => 0xFF,
        };
        // Last-session lead-in start time at bytes 16..20 and last
        // possible lead-out start time at 20..24 (MMC-3 Table 162).
        // These are CD MSF fields; for DVD media they are zero in
        // MMC-3 (later MMC uses LBA form for +R — Phase 5 to verify
        // against clients). A complete disc reports FFh in both.
        if info.state == DiscState::Finalized {
            data[16..24].copy_from_slice(&[0xFF; 8]);
        } else if info.media_type.family() == MediaFamily::Cd {
            let lead_in = match info.state {
                DiscState::Appendable => msf_bytes(info.written_sectors),
                _ => msf_bytes(0),
            };
            data[16..20].copy_from_slice(&lead_in);
            data[20..24].copy_from_slice(&msf_bytes(info.capacity_sectors));
        }
        // Bytes 24..32 bar code (zero, DBC_V clear); byte 32
        // reserved; byte 33 number of OPC table entries (0).
        self.good_data(data, allocation)
    }

    fn read_track_information(&mut self, cdb: &[u8]) -> Response {
        let info = match self.require_media() {
            Ok(info) => info,
            Err(response) => return response,
        };
        let view = Cdb::new(cdb);
        let address_type = cdb[1] & 0x03;
        let address = view.be32(2).unwrap_or(0) as u64;
        let allocation = view.be16(7).unwrap_or(0) as usize;
        let track = match resolve_track(&info, address_type, address) {
            Ok(track) => track,
            Err(sense) => return self.check(sense),
        };
        let mut data = vec![0u8; 48];
        data[0..2].copy_from_slice(&46u16.to_be_bytes());
        data[2] = track.number;
        data[3] = track.session;
        // Byte 5: track mode 4 (data); copy/damage bits zero.
        data[5] = 4;
        // Byte 6: blank bit 6 when the track is blank, data mode 1
        // (Mode 1) in the low nibble; packet/FP/RT bits zero.
        data[6] = if track.blank { 0x40 | 1 } else { 1 };
        // Byte 7: LRA_V bit 1, NWA_V bit 0.
        data[7] = u8::from(track.next_writable.is_some())
            | (u8::from(track.last_recorded.is_some()) << 1);
        put_be32(&mut data, 8, track.start);
        put_be32(&mut data, 12, track.next_writable.unwrap_or(0));
        put_be32(&mut data, 16, track.free_blocks);
        put_be32(&mut data, 20, 0); // packet size: fixed packets unused
        put_be32(&mut data, 24, track.size);
        put_be32(&mut data, 28, track.last_recorded.unwrap_or(0));
        // Bytes 32/33 track/session MSB halves (zero at this scale).
        self.good_data(data, allocation)
    }

    fn read_toc(&mut self, cdb: &[u8]) -> Response {
        let info = match self.require_media() {
            Ok(info) => info,
            Err(response) => return response,
        };
        let msf = cdb[1] & 0x02 != 0;
        let format = cdb[2] & 0x0F;
        let starting_track = cdb[6];
        let allocation = Cdb::new(cdb).be16(7).unwrap_or(0) as usize;
        let address = |lba: u64| -> [u8; 4] {
            if msf {
                msf_bytes(lba)
            } else {
                (lba.min(u32::MAX as u64) as u32).to_be_bytes()
            }
        };
        // Descriptor: reserved, ADR/control 14h (ADR 1, data track),
        // track number, reserved, address.
        let descriptor = |track: u8, lba: u64| -> [u8; 8] {
            let mut out = [0u8; 8];
            out[1] = 0x14;
            out[2] = track;
            out[4..8].copy_from_slice(&address(lba));
            out
        };
        let mut data = Vec::new();
        match format {
            0 => {
                // TOC: track 1 at LBA 0, lead-out (AAh) at capacity
                // while blank, else at the written extent.
                let lead_out = if info.state == DiscState::Blank {
                    info.capacity_sectors
                } else {
                    info.written_sectors
                };
                data.extend_from_slice(&[0, 0, 1, 1]); // length placeholder, first, last
                match starting_track {
                    0 | 1 => {
                        data.extend_from_slice(&descriptor(1, 0));
                        data.extend_from_slice(&descriptor(0xAA, lead_out));
                    }
                    0xAA => data.extend_from_slice(&descriptor(0xAA, lead_out)),
                    _ => return self.check(Sense::INVALID_FIELD_IN_CDB),
                }
            }
            1 => {
                // Session information: first/last session numbers and
                // one descriptor for the first track of the last
                // session with its lead-in address.
                let (first_session, last_session, track, lead_in) =
                    if info.state == DiscState::Appendable {
                        (1, 2, 2, info.written_sectors)
                    } else {
                        (1, 1, 1, 0)
                    };
                data.extend_from_slice(&[0, 0, first_session, last_session]);
                data.extend_from_slice(&descriptor(track, lead_in));
            }
            // Formats 2 (full TOC), 3 (PMA), 4 (ATIP) are not
            // implemented; documented gap, Phase 6 territory.
            _ => return self.check(Sense::INVALID_FIELD_IN_CDB),
        }
        let length = (data.len() - 2) as u16;
        data[0..2].copy_from_slice(&length.to_be_bytes());
        self.good_data(data, allocation)
    }

    fn read_disc_structure(&mut self, cdb: &[u8]) -> Response {
        let info = match self.require_media() {
            Ok(info) => info,
            Err(response) => return response,
        };
        let allocation = Cdb::new(cdb).be16(8).unwrap_or(0) as usize;
        // Media type byte 0 = DVD; format 00h = physical format
        // information. CD media and every other format/type are
        // rejected: there is no ATIP-style structure to report.
        if cdb[1] != 0 || cdb[7] != 0 || info.media_type.family() != MediaFamily::Dvd {
            return self.check(Sense::INVALID_FIELD_IN_CDB);
        }
        let book_type = match info.media_type {
            MediaType::DvdR => 0x2,
            MediaType::DvdRw => 0x3,
            MediaType::DvdPlusR => 0xA,
            MediaType::DvdPlusRw => 0xD,
            _ => unreachable!("DVD family checked above"),
        };
        // Header (data length counts bytes after itself) + 2048 bytes
        // of physical format information. Field values beyond book
        // type and the data-area addresses are plausible constants,
        // unverified against real DVD media: part version 1, disc
        // size 0 (120 mm) with max-rate nibble Fh (not specified),
        // one layer, layer type 02h (recordable), density byte 0,
        // data area starting at the standard 30000h.
        let mut data = vec![0u8; 4 + 2048];
        data[0..2].copy_from_slice(&2050u16.to_be_bytes());
        let physical = &mut data[4..];
        physical[0] = (book_type << 4) | 1;
        physical[1] = 0x0F;
        physical[2] = 0x02;
        physical[3] = 0x00;
        let data_start: u32 = 0x0003_0000;
        let data_end = data_start + (info.capacity_sectors.min(u32::MAX as u64) as u32) - 1;
        physical[4..8].copy_from_slice(&data_start.to_be_bytes());
        physical[8..12].copy_from_slice(&data_end.to_be_bytes());
        physical[12..16].copy_from_slice(&data_end.to_be_bytes()); // layer 0 end
        self.good_data(data, allocation)
    }
}

/// A resolved READ TRACK INFORMATION view of one track.
struct TrackView {
    number: u8,
    session: u8,
    blank: bool,
    start: u64,
    next_writable: Option<u64>,
    free_blocks: u64,
    size: u64,
    last_recorded: Option<u64>,
}

/// Resolve a READ TRACK INFORMATION address to a track view.
///
/// Address types: 0 = LBA, 1 = track number, 2 = session number. Track
/// 1 is the data track; track FFh is the invisible (next writable)
/// track, which on an appendable disc is also addressable as track 2.
/// The invisible track does not exist on a finalized disc. An LBA
/// beyond capacity is LBA OUT OF RANGE; a nonexistent track/session is
/// INVALID FIELD IN CDB.
fn resolve_track(info: &DiscInfo, address_type: u8, address: u64) -> Result<TrackView, Sense> {
    let appendable = info.state == DiscState::Appendable;
    let finalized = info.state == DiscState::Finalized;
    let data_track = TrackView {
        number: 1,
        session: 1,
        blank: info.written_sectors == 0,
        start: info.track_start,
        next_writable: info.next_writable_address,
        free_blocks: match info.state {
            DiscState::Blank | DiscState::Writing => info
                .reserved_sectors
                .map(|reserved| reserved.saturating_sub(info.written_sectors))
                .unwrap_or(info.free_sectors),
            _ => 0,
        },
        size: match info.state {
            DiscState::Blank => info.capacity_sectors,
            DiscState::Writing => info.reserved_sectors.unwrap_or(info.capacity_sectors),
            _ => info.written_sectors,
        },
        last_recorded: info.written_sectors.checked_sub(1),
    };
    // The invisible next track: blank, starting at the next writable
    // address (or the written extent when appendable), sized to the
    // free space. Its reported number is FFh when addressed as FFh and
    // 2 when addressed as the appendable disc's second track.
    let invisible = |number: u8| -> Option<TrackView> {
        if finalized {
            return None;
        }
        let start = if appendable {
            info.written_sectors
        } else {
            info.next_writable_address.unwrap_or(info.written_sectors)
        };
        Some(TrackView {
            number,
            session: if appendable { 2 } else { 1 },
            // The invisible track of a disc being written is the
            // track under the laser, not a blank track.
            blank: appendable || info.written_sectors == 0,
            start,
            next_writable: Some(start),
            free_blocks: info.free_sectors,
            size: info.free_sectors,
            last_recorded: None,
        })
    };
    match address_type {
        0 => {
            if address > info.capacity_sectors {
                return Err(Sense::LBA_OUT_OF_RANGE);
            }
            if appendable && address >= info.written_sectors {
                return invisible(2).ok_or(Sense::INVALID_FIELD_IN_CDB);
            }
            if finalized && address >= info.written_sectors && info.written_sectors > 0 {
                return Err(Sense::INVALID_FIELD_IN_CDB);
            }
            Ok(data_track)
        }
        1 => match address {
            1 => Ok(data_track),
            2 if appendable => invisible(2).ok_or(Sense::INVALID_FIELD_IN_CDB),
            0xFF => {
                // On a blank disc the invisible track is track 1
                // itself; report it with the FFh number.
                if info.state == DiscState::Blank {
                    let mut track = data_track;
                    track.number = 0xFF;
                    Ok(track)
                } else {
                    invisible(0xFF).ok_or(Sense::INVALID_FIELD_IN_CDB)
                }
            }
            _ => Err(Sense::INVALID_FIELD_IN_CDB),
        },
        2 => match address {
            1 => Ok(data_track),
            2 if appendable => invisible(2).ok_or(Sense::INVALID_FIELD_IN_CDB),
            _ => Err(Sense::INVALID_FIELD_IN_CDB),
        },
        _ => Err(Sense::INVALID_FIELD_IN_CDB),
    }
}

/// Write a 64-bit LBA/count into a 4-byte big-endian field, clamped.
fn put_be32(data: &mut [u8], offset: usize, value: u64) {
    let clamped = value.min(u32::MAX as u64) as u32;
    data[offset..offset + 4].copy_from_slice(&clamped.to_be_bytes());
}

/// LBA to MSF address bytes `[0, minutes, seconds, frames]`, with the
/// standard 150-frame (2-second) lead-in offset.
fn msf_bytes(lba: u64) -> [u8; 4] {
    let frames = lba.saturating_add(150);
    let minutes = frames / (60 * 75);
    let seconds = (frames / 75) % 60;
    let frame = frames % 75;
    [0, minutes.min(255) as u8, seconds as u8, frame as u8]
}

/// Map a backend error to sense data. The emulator pre-checks the
/// conditions clients branch on (state, range, reservation), so this
/// covers I/O failures and anything the pre-checks could not see:
/// medium errors are `03/11/00` (UNRECOVERED READ ERROR) as a generic
/// medium failure, write-side I/O is the caller's to refine.
fn sense_for_drive_error(err: &DriveError) -> Sense {
    match err {
        DriveError::OutOfBounds { .. } | DriveError::InvalidReservation { .. } => {
            Sense::LBA_OUT_OF_RANGE
        }
        DriveError::InvalidState { .. }
        | DriveError::OverwriteAttempt { .. }
        | DriveError::TrackAlreadyReserved => Sense::COMMAND_SEQUENCE_ERROR,
        DriveError::InvalidDataLength(_) => Sense::INVALID_FIELD_IN_PARAMETER_LIST,
        DriveError::TransferTooLarge { .. } => Sense::INVALID_FIELD_IN_CDB,
        DriveError::WriteOnceMedia => Sense::WRITE_PROTECTED,
        DriveError::Io(_)
        | DriveError::CorruptMetadata(_)
        | DriveError::AlreadyExists(_)
        | DriveError::NotFound(_) => Sense::new(0x03, 0x11, 0x00),
    }
}

impl MmcDrive {
    fn reserve_track(&mut self, cdb: &[u8]) -> Response {
        let info = match self.require_media() {
            Ok(info) => info,
            Err(response) => return response,
        };
        let size = Cdb::new(cdb).be32(2).unwrap_or(0) as u64;
        if size == 0 {
            return self.check(Sense::INVALID_FIELD_IN_CDB);
        }
        if info.reserved_sectors.is_some() {
            return self.check(Sense::COMMAND_SEQUENCE_ERROR);
        }
        if !matches!(info.state, DiscState::Blank | DiscState::Writing) || info.track_closed {
            return self.check(Sense::COMMAND_SEQUENCE_ERROR);
        }
        if info.written_sectors > 0 {
            // Reservation is the total track size and must precede
            // writing; reserving mid-track would brick the disc.
            return self.check(Sense::COMMAND_SEQUENCE_ERROR);
        }
        if size > info.free_sectors {
            return self.check(Sense::LBA_OUT_OF_RANGE);
        }
        match self
            .drive
            .as_mut()
            .expect("media checked")
            .reserve_track(size)
        {
            Ok(()) => Response::good_empty(),
            Err(err) => self.check(sense_for_drive_error(&err)),
        }
    }

    fn write(&mut self, cdb: &[u8], data_out: &[u8], twelve_byte: bool) -> Response {
        let info = match self.require_media() {
            Ok(info) => info,
            Err(response) => return response,
        };
        let view = Cdb::new(cdb);
        let lba = view.be32(2).unwrap_or(0) as u64;
        let blocks = if twelve_byte {
            view.be32(6).unwrap_or(0) as u64
        } else {
            view.be16(7).unwrap_or(0) as u64
        };
        if blocks == 0 {
            // Zero-length write is a no-op success on any loaded disc,
            // provided no payload was sent with it.
            return if data_out.is_empty() {
                Response::good_empty()
            } else {
                self.check(Sense::INVALID_FIELD_IN_PARAMETER_LIST)
            };
        }
        // State checks first, in the order clients branch on: finalized
        // or read-only media is WRITE PROTECTED; appendable (next
        // session is Phase 6) and track-closed are sequence errors.
        if info.finalized || info.read_only_image {
            return self.check(Sense::WRITE_PROTECTED);
        }
        if info.state == DiscState::Appendable || info.track_closed {
            return self.check(Sense::COMMAND_SEQUENCE_ERROR);
        }
        if blocks > MAX_TRANSFER_SECTORS {
            return self.check(Sense::INVALID_FIELD_IN_CDB);
        }
        if data_out.len() as u64 != blocks.saturating_mul(SECTOR_SIZE) {
            return self.check(Sense::INVALID_FIELD_IN_PARAMETER_LIST);
        }
        // Sequential writing only: the LBA must be exactly the next
        // writable address. Random-access overwrite (formatted
        // rewritable media) is Phase 6.
        let next_writable = info.next_writable_address.unwrap_or(info.written_sectors);
        if lba != next_writable {
            return self.check(Sense::INVALID_ADDRESS_FOR_WRITE);
        }
        // No partial writes: the whole transfer must fit the capacity
        // and, when a track was reserved, the reserved track size
        // (interpreted as the total track size; clients reserve before
        // writing).
        let end = lba.saturating_add(blocks);
        if end > info.capacity_sectors
            || info
                .reserved_sectors
                .map(|reserved| end > reserved)
                .unwrap_or(false)
        {
            return self.check(Sense::LBA_OUT_OF_RANGE);
        }
        match self
            .drive
            .as_mut()
            .expect("media checked")
            .write_sectors(lba, data_out)
        {
            Ok(()) => Response::good_empty(),
            Err(err) => self.check(sense_for_drive_error(&err)),
        }
    }

    fn read(&mut self, cdb: &[u8], twelve_byte: bool) -> Response {
        let info = match self.require_media() {
            Ok(info) => info,
            Err(response) => return response,
        };
        let view = Cdb::new(cdb);
        let lba = view.be32(2).unwrap_or(0) as u64;
        let blocks = if twelve_byte {
            view.be32(6).unwrap_or(0) as u64
        } else {
            view.be16(7).unwrap_or(0) as u64
        };
        if blocks == 0 {
            return Response::good_empty();
        }
        if blocks > MAX_TRANSFER_SECTORS {
            return self.check(Sense::INVALID_FIELD_IN_CDB);
        }
        // Readable extent is the written extent; a read-only image is
        // written to its full capacity by construction. Unwritten
        // sectors are not readable through MMC even though the backend
        // could zero-fill them.
        let extent = if info.read_only_image {
            info.capacity_sectors
        } else {
            info.written_sectors
        };
        if lba.saturating_add(blocks) > extent {
            return self.check(Sense::LBA_OUT_OF_RANGE);
        }
        match self
            .drive
            .as_mut()
            .expect("media checked")
            .read_sectors(lba, blocks)
        {
            Ok(data) => Response::good(data),
            Err(err) => self.check(sense_for_drive_error(&err)),
        }
    }

    fn verify(&mut self, cdb: &[u8], data_out: &[u8]) -> Response {
        let info = match self.require_media() {
            Ok(info) => info,
            Err(response) => return response,
        };
        let view = Cdb::new(cdb);
        let lba = view.be32(2).unwrap_or(0) as u64;
        let blocks = view.be16(7).unwrap_or(0) as u64;
        let byte_check = cdb[1] & 0x02 != 0;
        if blocks == 0 {
            return Response::good_empty();
        }
        if blocks > MAX_TRANSFER_SECTORS {
            return self.check(Sense::INVALID_FIELD_IN_CDB);
        }
        if lba.saturating_add(blocks) > info.written_sectors {
            return self.check(Sense::LBA_OUT_OF_RANGE);
        }
        if !byte_check {
            // Range verified readable; no data comparison requested.
            return Response::good_empty();
        }
        if data_out.len() as u64 != blocks.saturating_mul(SECTOR_SIZE) {
            return self.check(Sense::INVALID_FIELD_IN_PARAMETER_LIST);
        }
        match self
            .drive
            .as_mut()
            .expect("media checked")
            .read_sectors(lba, blocks)
        {
            Ok(data) => {
                if data == data_out {
                    Response::good_empty()
                } else {
                    // 0E/1D/00 MISCOMPARE DURING VERIFY OPERATION.
                    self.check(Sense::MISCOMPARE)
                }
            }
            Err(err) => self.check(sense_for_drive_error(&err)),
        }
    }

    fn seek(&mut self, cdb: &[u8]) -> Response {
        let info = match self.require_media() {
            Ok(info) => info,
            Err(response) => return response,
        };
        let lba = Cdb::new(cdb).be32(2).unwrap_or(0) as u64;
        if lba >= info.capacity_sectors {
            return self.check(Sense::LBA_OUT_OF_RANGE);
        }
        Response::good_empty()
    }

    fn synchronize_cache(&mut self) -> Response {
        if let Err(response) = self.require_media() {
            return response;
        }
        // IMMED bit ignored: the flush is synchronous, so completion
        // means the sectors and metadata are durable in the image.
        match self.drive.as_mut().expect("media checked").sync() {
            Ok(()) => Response::good_empty(),
            Err(err) => self.check(sense_for_drive_error(&err)),
        }
    }

    fn send_opc(&mut self) -> Response {
        // Optimum power calibration is meaningless for a virtual drive;
        // accept and ignore the parameter list so clients proceed.
        if let Err(response) = self.require_media() {
            return response;
        }
        Response::good_empty()
    }

    fn close_track_session(&mut self, cdb: &[u8]) -> Response {
        let info = match self.require_media() {
            Ok(info) => info,
            Err(response) => return response,
        };
        // Function field: 0 close track, 1 close session, 2/3/6
        // finalize disc (close session + lead-out variants collapse to
        // finalize in the single-session model), 5 close border
        // (DVD+R multisession; treated as close session), 4/7 invalid.
        // Closing anything on a finalized disc, closing a blank track
        // or session, and re-closing are COMMAND SEQUENCE ERRORs —
        // deliberately not idempotent successes, so client state bugs
        // surface. Finalizing a blank disc is allowed.
        let function = cdb[2] & 0x07;
        let drive = self.drive.as_mut().expect("media checked");
        let result = match function {
            0 => {
                if info.state == DiscState::Writing && !info.track_closed {
                    drive.close_track()
                } else {
                    return self.check(Sense::COMMAND_SEQUENCE_ERROR);
                }
            }
            1 | 5 => {
                if info.state == DiscState::Writing {
                    drive.close_session()
                } else {
                    return self.check(Sense::COMMAND_SEQUENCE_ERROR);
                }
            }
            2 | 3 | 6 => {
                if matches!(
                    info.state,
                    DiscState::Blank | DiscState::Writing | DiscState::Appendable
                ) {
                    drive.finalize()
                } else {
                    return self.check(Sense::COMMAND_SEQUENCE_ERROR);
                }
            }
            _ => return self.check(Sense::INVALID_FIELD_IN_CDB),
        };
        match result {
            Ok(()) => Response::good_empty(),
            Err(err) => self.check(sense_for_drive_error(&err)),
        }
    }

    fn prevent_allow_removal(&mut self, cdb: &[u8]) -> Response {
        // Prevent field values: 0 allow; 1 prevent; 2/3 prevent with
        // persistence across resets on real drives, simplified to
        // plain prevent here. Succeeds with no media loaded.
        self.prevent_removal = cdb[4] & 0x03 != 0;
        Response::good_empty()
    }

    fn start_stop_unit(&mut self, cdb: &[u8]) -> Response {
        let load_eject = cdb[4] & 0x02 != 0;
        let start = cdb[4] & 0x01 != 0;
        // Power-condition bits (byte 4 high nibble) are accepted as a
        // no-op: a virtual drive has no spin state. Plain start/stop
        // without LoEj is likewise a no-op success.
        if !load_eject {
            return Response::good_empty();
        }
        if start {
            // Load: re-insert the ejected disc if there is one and the
            // drive is empty; otherwise already loaded / nothing to
            // load is still GOOD, as on a tray drive.
            if self.drive.is_none() {
                if let Some(drive) = self.ejected.take() {
                    self.drive = Some(drive);
                    self.note_media_change(2);
                }
            }
            Response::good_empty()
        } else {
            // Eject: prevented removal is the one failure; ejecting an
            // empty drive is GOOD.
            if self.drive.is_none() {
                return Response::good_empty();
            }
            if self.prevent_removal {
                return self.check(Sense::MEDIUM_REMOVAL_PREVENTED);
            }
            match self.eject_loaded() {
                Ok(()) => Response::good_empty(),
                Err(err) => self.check(sense_for_drive_error(&err)),
            }
        }
    }

    fn read_buffer_capacity(&mut self, cdb: &[u8]) -> Response {
        let allocation = Cdb::new(cdb).be16(7).unwrap_or(0) as usize;
        // Length 10, reserved, buffer length, blank length (the whole
        // buffer is always available; nothing is ever buffered).
        let mut data = vec![0u8; 12];
        data[0..2].copy_from_slice(&10u16.to_be_bytes());
        data[4..8].copy_from_slice(&BUFFER_BYTES.to_be_bytes());
        data[8..12].copy_from_slice(&BUFFER_BYTES.to_be_bytes());
        self.good_data(data, allocation)
    }

    fn get_performance(&mut self, cdb: &[u8]) -> Response {
        let view = Cdb::new(cdb);
        if cdb[1] & 0x1F != 0 {
            // Only performance type 0 (write speed descriptors).
            return self.check(Sense::INVALID_FIELD_IN_CDB);
        }
        let starting_lba = view.be32(2).unwrap_or(0) as u64;
        let max_descriptors = view.be16(8).unwrap_or(0);
        let allocation = view.be16(10).unwrap_or(0) as usize;
        // One descriptor at the effective write speed, flat from the
        // starting LBA to the end of the disc (written extent once
        // appendable/finalized, else capacity; CD defaults with no
        // media). A starting LBA past the end still returns the
        // descriptor as asked.
        let end_lba = match self.info() {
            None => NO_MEDIA_END_LBA,
            Some(info) => {
                let extent = match info.state {
                    DiscState::Appendable | DiscState::Finalized if info.written_sectors > 0 => {
                        info.written_sectors
                    }
                    _ => info.capacity_sectors,
                };
                extent.saturating_sub(1)
            }
        };
        let speed = self.effective_write_kbps();
        let mut data = vec![0u8; 8];
        if max_descriptors > 0 {
            let mut descriptor = [0u8; 16];
            put_be32(&mut descriptor, 0, starting_lba);
            descriptor[4..8].copy_from_slice(&speed.to_be_bytes());
            put_be32(&mut descriptor, 8, end_lba);
            descriptor[12..16].copy_from_slice(&speed.to_be_bytes());
            data.extend_from_slice(&descriptor);
        }
        let length = (data.len() - 4) as u32;
        data[0..4].copy_from_slice(&length.to_be_bytes());
        self.good_data(data, allocation)
    }

    fn set_cd_speed(&mut self, cdb: &[u8]) -> Response {
        let view = Cdb::new(cdb);
        // FFFFh means maximum; 0 leaves that speed unchanged. Values
        // are stored as sent and clamped to the loaded family's
        // ceiling when reported, so setting a DVD speed before
        // inserting DVD media works. Succeeds without media.
        let read = view.be16(2).unwrap_or(0);
        let write = view.be16(4).unwrap_or(0);
        if read != 0 {
            self.read_speed_kbps = Some(if read == 0xFFFF {
                DVD_MAX_KBPS
            } else {
                read as u32
            });
        }
        if write != 0 {
            self.write_speed_kbps = Some(if write == 0xFFFF {
                DVD_MAX_KBPS
            } else {
                write as u32
            });
        }
        Response::good_empty()
    }

    fn set_streaming(&mut self, cdb: &[u8], data_out: &[u8]) -> Response {
        let parameter_length = Cdb::new(cdb).be16(9).unwrap_or(0) as usize;
        if parameter_length < 28 || data_out.len() < 28 {
            return self.check(Sense::INVALID_FIELD_IN_PARAMETER_LIST);
        }
        // Streaming parameter list: read size/time at bytes 12..20,
        // write size/time at 20..28. Size is in kilobytes and time
        // in milliseconds (MMC-3 §5.36), so kB/s = size*1000/time.
        // Derive and store each speed when both halves are non-zero;
        // clamping happens when reported.
        let be32 = |offset: usize| {
            u32::from_be_bytes([
                data_out[offset],
                data_out[offset + 1],
                data_out[offset + 2],
                data_out[offset + 3],
            ])
        };
        let (read_size, read_time) = (be32(12), be32(16));
        let (write_size, write_time) = (be32(20), be32(24));
        if read_size > 0 && read_time > 0 {
            self.read_speed_kbps =
                Some(((read_size as u64 * 1000) / read_time as u64).max(1) as u32);
        }
        if write_size > 0 && write_time > 0 {
            self.write_speed_kbps =
                Some(((write_size as u64 * 1000) / write_time as u64).max(1) as u32);
        }
        Response::good_empty()
    }
}

impl CommandHandler for MmcDrive {
    fn execute(&mut self, cdb: &[u8], data_out: &[u8]) -> Response {
        MmcDrive::execute(self, cdb, data_out)
    }
}

/// One human-readable trace line for a command/response pair, for
/// opt-in CDB logging (Phase 5 bug reports attach these):
/// `WRITE (10) [2A 00 00 ...] data_out=32768 -> GOOD` or
/// `TEST UNIT READY [00 ...] data_out=0 -> CHECK CONDITION sense 02/3A/00`.
pub fn trace_line(cdb: &[u8], data_out_len: usize, response: &Response) -> String {
    let name = cdb
        .first()
        .map(|&op| opcode_name(op))
        .unwrap_or("EMPTY CDB");
    let hex = cdb
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(" ");
    let outcome = match response.status {
        Status::Good => "GOOD".to_string(),
        Status::CheckCondition => match response.sense {
            Some(sense) => format!(
                "CHECK CONDITION sense {:02X}/{:02X}/{:02X}",
                sense.key, sense.asc, sense.ascq
            ),
            None => "CHECK CONDITION".to_string(),
        },
    };
    format!("{name} [{hex}] data_out={data_out_len} -> {outcome}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "virtualburn-mmc-unit-{}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn blank_cd() -> MediaDefinition {
        MediaDefinition::custom(MediaType::CdR, 1000).unwrap()
    }

    #[test]
    fn trace_line_formats_good_and_check() {
        let write_cdb = [0x2A, 0, 0, 0, 0, 0, 0, 0, 16, 0];
        assert_eq!(
            trace_line(&write_cdb, 32768, &Response::good_empty()),
            "WRITE (10) [2A 00 00 00 00 00 00 00 10 00] data_out=32768 -> GOOD"
        );
        let tur_cdb = [0x00; 6];
        assert_eq!(
            trace_line(&tur_cdb, 0, &Response::check(Sense::MEDIUM_NOT_PRESENT)),
            "TEST UNIT READY [00 00 00 00 00 00] data_out=0 -> CHECK CONDITION sense 02/3A/00"
        );
        assert_eq!(
            trace_line(&[], 0, &Response::check(Sense::INVALID_FIELD_IN_CDB)),
            "EMPTY CDB [] data_out=0 -> CHECK CONDITION sense 05/24/00"
        );
    }

    #[test]
    fn snapshot_and_lifecycle_errors() {
        let dir = TempDir::new();
        let backing = dir.0.join("disc.vb");
        let mut drive = MmcDrive::new();
        let snapshot = drive.snapshot();
        assert!(!snapshot.media_present);
        assert!(!snapshot.ejected_media_present);
        assert_eq!(snapshot.state, None);
        assert!(!snapshot.prevent_removal);

        assert!(matches!(drive.eject(), Err(MmcError::NoMedia)));
        assert!(matches!(drive.load(), Err(MmcError::NoMedia)));

        drive.insert_blank(&backing, blank_cd()).unwrap();
        let snapshot = drive.snapshot();
        assert!(snapshot.media_present);
        assert_eq!(snapshot.state, Some(DiscState::Blank));
        assert_eq!(snapshot.media_type, Some(MediaType::CdR));
        assert_eq!(snapshot.capacity_sectors, Some(1000));
        assert_eq!(snapshot.written_sectors, Some(0));

        // Second insert while loaded is refused and creates no file.
        let other = dir.0.join("other.vb");
        assert!(matches!(
            drive.insert_blank(&other, blank_cd()),
            Err(MmcError::MediaAlreadyPresent)
        ));
        assert!(!other.exists());
        assert!(matches!(drive.load(), Err(MmcError::MediaAlreadyPresent)));

        // Prevent-removal blocks the API eject too.
        let prevent = [0x1E, 0, 0, 0, 1, 0];
        // Drain the insert unit attention first (INQUIRY is exempt and
        // does not consume it; TUR does).
        assert!(!drive.execute(&[0x00; 6], &[]).is_good());
        assert!(drive.execute(&prevent, &[]).is_good());
        assert!(drive.snapshot().prevent_removal);
        assert!(matches!(drive.eject(), Err(MmcError::RemovalPrevented)));

        let allow = [0x1E, 0, 0, 0, 0, 0];
        assert!(drive.execute(&allow, &[]).is_good());
        drive.eject().unwrap();
        let snapshot = drive.snapshot();
        assert!(!snapshot.media_present);
        assert!(snapshot.ejected_media_present);
        assert_eq!(snapshot.state, None);

        drive.load().unwrap();
        assert!(drive.snapshot().media_present);
        assert!(!drive.snapshot().ejected_media_present);
    }

    #[test]
    fn insert_existing_missing_file_is_drive_error() {
        let dir = TempDir::new();
        let mut drive = MmcDrive::new();
        let result = drive.insert_existing(&dir.0.join("missing.vb"));
        assert!(matches!(result, Err(MmcError::Drive(_))));
        assert!(!drive.snapshot().media_present);
    }

    #[test]
    fn write_parameters_defaults() {
        let params = WriteParameters::default();
        assert_eq!(params.write_type(), 1);
        assert_eq!(params.multi_session(), 0);
        assert_eq!(params.track_mode(), 4);
        assert_eq!(params.page.len(), 52);
        assert_eq!(params.page[3], 4);
        assert_eq!(params.page[4], 8);
    }
}
