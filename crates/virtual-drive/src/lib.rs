//! Sector-level virtual disc backend for VirtualBurn.
//!
//! Phase 1 provides the storage seam that later phases build on: a
//! backing file sized to the media capacity (sparse where the filesystem
//! creates holes automatically; on Windows/NTFS that needs
//! `FSCTL_SET_SPARSE`, which is not set yet, so a blank DVD backing file
//! may occupy its full capacity there), 2048-byte sector read/write
//! with bounds and state checks, and a JSON metadata sidecar
//! (`<backing>.vbmeta.json`) recording media type, capacity, disc state,
//! and the written high-water mark.
//!
//! Phase 3 adds the backend surface the MMC emulator drives: a
//! [`DiscInfo`] snapshot (track/session state, next writable address,
//! free space), track reservation, CLOSE TRACK / CLOSE SESSION
//! equivalents ([`VirtualDrive::close_track`],
//! [`VirtualDrive::close_session`], the latter leaving the disc
//! `Appendable`), write-once overwrite protection, and
//! [`VirtualDrive::open_image`] for mounting an existing image file as
//! finalized read-only media with no sidecar.
//!
//! This is **not** a virtual drive yet: nothing here registers a device
//! with Windows or speaks SCSI/MMC. The MMC command layer (READ(10),
//! WRITE(10), SYNCHRONIZE CACHE, CLOSE TRACK/SESSION, START STOP UNIT
//! for eject, ...) drives this backend, which is why the API is
//! deliberately sector-shaped. In particular, *sequential* write
//! enforcement (writes must land at the next writable address, in
//! order) is the emulator's job, not the backend's: the backend accepts
//! any in-bounds write that does not overwrite already-written sectors
//! on write-once media, so gaps and out-of-order writes below the
//! high-water mark are policed one layer up.
//!
//! Durability: writes go to the backing file immediately and metadata
//! (state, high-water mark, track/session flags) is persisted after
//! every [`VirtualDrive::write_sectors`] as well as on
//! [`VirtualDrive::sync`], [`VirtualDrive::finalize`],
//! [`VirtualDrive::eject`], [`VirtualDrive::insert`],
//! [`VirtualDrive::erase`], [`VirtualDrive::reserve_track`],
//! [`VirtualDrive::close_track`], and [`VirtualDrive::close_session`].
//! A disc left in `Writing` (burn aborted, process dropped without a
//! sync) therefore reopens in `Writing` with its written high-water
//! mark intact and the burn resumable; it is never silently
//! finalized, and a fresh burn cannot silently overwrite it. Sector
//! data itself is only guaranteed durable after `sync` (fsync); the
//! sidecar temp file is fsynced before its atomic rename. If an operation returns an error part-way
//! (e.g. a failed sync during finalize), the in-memory state may
//! diverge from the sidecar; reopen the drive with
//! [`VirtualDrive::open`] to resynchronize. A backing file has a single
//! owner: opening the same disc twice concurrently is not supported.

use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use virtualburn_core::{
    CoreError, DiscSession, DiscState, MediaDefinition, MediaType, SECTOR_SIZE,
};

/// Metadata format version written to the sidecar. Version 2 adds
/// `track_closed`, `reserved_sectors`, and `appendable` (plus the
/// `"appendable"` state string); version 1 sidecars are still read,
/// with those fields defaulting to `false`/`None`/`false`.
const METADATA_VERSION: u32 = 2;

/// Largest single read/write transfer, in sectors (64 MiB). Chunk
/// larger transfers; this bounds allocation from untrusted lengths.
pub const MAX_TRANSFER_SECTORS: u64 = 32_768;
/// Suffix appended to the backing path to form the sidecar path.
const SIDECAR_SUFFIX: &str = ".vbmeta.json";

/// Errors produced by the virtual-drive backend.
#[derive(Debug)]
pub enum DriveError {
    /// Underlying I/O failure.
    Io(io::Error),
    /// The operation is not legal in the disc's current state.
    InvalidState {
        state: DiscState,
        action: &'static str,
    },
    /// A sector range falls outside the media capacity.
    OutOfBounds {
        lba: u64,
        sectors: u64,
        capacity_sectors: u64,
    },
    /// Write data length is not a non-zero multiple of the sector size.
    InvalidDataLength(usize),
    /// A write tried to overwrite already-written sectors on write-once
    /// media. `written_sectors` is the written high-water mark the
    /// write range `[lba, lba + sectors)` intersected.
    OverwriteAttempt {
        lba: u64,
        sectors: u64,
        written_sectors: u64,
    },
    /// `reserve_track` was called when a track reservation already
    /// exists (VirtualBurn models a single track per disc).
    TrackAlreadyReserved,
    /// A track reservation size is zero or larger than the free space.
    InvalidReservation { sectors: u64, free_sectors: u64 },
    /// A single read/write transfer exceeds [`MAX_TRANSFER_SECTORS`];
    /// chunk it. Guards against hostile lengths forcing huge
    /// allocations.
    TransferTooLarge { sectors: u64, max_sectors: u64 },
    /// Erase was attempted on write-once media.
    WriteOnceMedia,
    /// The metadata sidecar is missing fields, unparseable, or disagrees
    /// with the backing file.
    CorruptMetadata(String),
    /// `create` was asked to overwrite an existing backing file/sidecar.
    AlreadyExists(PathBuf),
    /// `open` was asked for a backing file/sidecar that does not exist.
    NotFound(PathBuf),
}

impl fmt::Display for DriveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DriveError::Io(err) => write!(f, "I/O error: {err}"),
            DriveError::InvalidState { state, action } => {
                write!(f, "cannot {action} while disc is {state}")
            }
            DriveError::OutOfBounds {
                lba,
                sectors,
                capacity_sectors,
            } => write!(
                f,
                "sector range {lba}..{} is outside media capacity of {capacity_sectors} sectors",
                lba.saturating_add(*sectors)
            ),
            DriveError::InvalidDataLength(len) => write!(
                f,
                "write data length {len} is not a non-zero multiple of the {SECTOR_SIZE}-byte sector size"
            ),
            DriveError::OverwriteAttempt {
                lba,
                sectors,
                written_sectors,
            } => write!(
                f,
                "write of {sectors} sector(s) at LBA {lba} would overwrite already-written sectors (written up to sector {written_sectors}) on write-once media"
            ),
            DriveError::TrackAlreadyReserved => {
                write!(f, "a track reservation already exists for this disc")
            }
            DriveError::InvalidReservation {
                sectors,
                free_sectors,
            } => write!(
                f,
                "cannot reserve a track of {sectors} sector(s) with {free_sectors} free sector(s)"
            ),
            DriveError::TransferTooLarge {
                sectors,
                max_sectors,
            } => write!(
                f,
                "transfer of {sectors} sector(s) exceeds the {max_sectors}-sector per-transfer limit; chunk it"
            ),
            DriveError::WriteOnceMedia => write!(f, "write-once media cannot be erased"),
            DriveError::CorruptMetadata(msg) => write!(f, "corrupt disc metadata: {msg}"),
            DriveError::AlreadyExists(path) => {
                write!(f, "backing file already exists: '{}'", path.display())
            }
            DriveError::NotFound(path) => {
                write!(f, "backing file not found: '{}'", path.display())
            }
        }
    }
}

impl std::error::Error for DriveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DriveError::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for DriveError {
    fn from(err: io::Error) -> Self {
        DriveError::Io(err)
    }
}

impl From<CoreError> for DriveError {
    fn from(err: CoreError) -> Self {
        match err {
            CoreError::WriteOnceMedia => DriveError::WriteOnceMedia,
            CoreError::InvalidTransition { from, action } => DriveError::InvalidState {
                state: from,
                action,
            },
            other => DriveError::CorruptMetadata(other.to_string()),
        }
    }
}

/// On-disk sidecar format. Field names are stable; bump
/// [`METADATA_VERSION`] before changing them incompatibly.
#[derive(Debug, Serialize, Deserialize)]
struct Metadata {
    version: u32,
    media_id: String,
    capacity_sectors: u64,
    state: String,
    finalized: bool,
    written_high_water_sectors: u64,
    /// Version 2. Whether the (single) track has been closed.
    #[serde(default)]
    track_closed: bool,
    /// Version 2. Reserved track size in sectors, if reserved.
    #[serde(default)]
    reserved_sectors: Option<u64>,
    /// Version 2. Whether the disc is appendable (session closed, disc
    /// open). The `"appendable"` state string already says this while
    /// the disc is inserted; the flag is what lets an appendable disc
    /// that was ejected (state `"ejected"`) come back appendable
    /// instead of merely track-closed-and-writing on re-insert/open.
    #[serde(default)]
    appendable: bool,
}

fn state_to_str(state: DiscState) -> &'static str {
    match state {
        DiscState::NoMedia => "no-media",
        DiscState::Blank => "blank",
        DiscState::Writing => "writing",
        DiscState::Appendable => "appendable",
        DiscState::Finalized => "finalized",
        DiscState::Ejected => "ejected",
    }
}

fn state_from_str(text: &str) -> Option<DiscState> {
    match text {
        "no-media" => Some(DiscState::NoMedia),
        "blank" => Some(DiscState::Blank),
        "writing" => Some(DiscState::Writing),
        "appendable" => Some(DiscState::Appendable),
        "finalized" => Some(DiscState::Finalized),
        "ejected" => Some(DiscState::Ejected),
        _ => None,
    }
}

/// Sidecar path for a backing file: the backing path with
/// `.vbmeta.json` appended to the full file name
/// (e.g. `disc.vb` -> `disc.vb.vbmeta.json`).
pub fn sidecar_path(backing_path: &Path) -> PathBuf {
    let mut os = backing_path.as_os_str().to_os_string();
    os.push(SIDECAR_SUFFIX);
    PathBuf::from(os)
}

/// A snapshot of everything the MMC emulator needs to answer disc/track
/// information queries, from [`VirtualDrive::disc_info`].
///
/// VirtualBurn models a single track starting at LBA 0, so `track_start`
/// is always 0 and `track_size` is the written high-water mark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscInfo {
    pub state: DiscState,
    pub media_type: MediaType,
    pub capacity_sectors: u64,
    /// Written high-water mark: one past the highest sector written.
    pub written_sectors: u64,
    /// `capacity_sectors - written_sectors` (saturating).
    pub free_sectors: u64,
    pub track_start: u64,
    pub track_size: u64,
    /// `Some(written_sectors)` while `Blank`/`Writing` with the track
    /// still open; `None` once the track/session/disc is closed or the
    /// disc is ejected.
    pub next_writable_address: Option<u64>,
    pub reserved_sectors: Option<u64>,
    pub track_closed: bool,
    /// True exactly when the state is `Appendable` or `Finalized`.
    pub session_closed: bool,
    pub finalized: bool,
    /// True for an existing image mounted via
    /// [`VirtualDrive::open_image`]: finalized, read-only, no sidecar.
    pub read_only_image: bool,
}

/// A virtual disc: sparse backing file + metadata sidecar + state machine.
#[derive(Debug)]
pub struct VirtualDrive {
    backing_path: PathBuf,
    file: File,
    media: MediaDefinition,
    session: DiscSession,
    /// Whether the disc has been finalized (survives eject/insert, unlike
    /// the session state; cleared by erase).
    finalized: bool,
    /// Whether the session was closed leaving the disc appendable
    /// (survives eject/insert; cleared by finalize and erase).
    appendable: bool,
    /// Whether the (single) track has been closed.
    track_closed: bool,
    /// Reserved track size in sectors, if `reserve_track` was called.
    reserved_sectors: Option<u64>,
    /// True for `open_image` discs: no sidecar is ever read or written,
    /// and write/erase/finalize are rejected.
    read_only_image: bool,
    /// One past the highest sector ever written since the last erase.
    written_high_water_sectors: u64,
}

impl VirtualDrive {
    /// Create a new blank disc: a backing file of exactly
    /// `media.capacity_bytes()` plus its metadata sidecar, state `Blank`.
    ///
    /// Fails with [`DriveError::AlreadyExists`] if the backing file or
    /// sidecar already exists, so an existing disc is never clobbered.
    pub fn create(backing_path: &Path, media: MediaDefinition) -> Result<Self, DriveError> {
        let sidecar = sidecar_path(backing_path);
        if backing_path.exists() {
            return Err(DriveError::AlreadyExists(backing_path.to_path_buf()));
        }
        if sidecar.exists() {
            return Err(DriveError::AlreadyExists(sidecar));
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(backing_path)?;
        // set_len extends with holes on filesystems that do so
        // automatically (most Unix filesystems); NTFS needs
        // FSCTL_SET_SPARSE for that, not yet set (see crate docs).
        if let Err(err) = file.set_len(media.capacity_bytes()) {
            let _ = std::fs::remove_file(backing_path);
            return Err(DriveError::Io(err));
        }
        let mut session = DiscSession::new();
        session.insert(media).expect("fresh session accepts media");
        let drive = VirtualDrive {
            backing_path: backing_path.to_path_buf(),
            file,
            media,
            session,
            finalized: false,
            appendable: false,
            track_closed: false,
            reserved_sectors: None,
            read_only_image: false,
            written_high_water_sectors: 0,
        };
        if let Err(err) = drive.persist_metadata() {
            let _ = std::fs::remove_file(backing_path);
            return Err(err);
        }
        Ok(drive)
    }

    /// Open an existing disc from its backing file and metadata sidecar,
    /// restoring media, state, and the written high-water mark.
    pub fn open(backing_path: &Path) -> Result<Self, DriveError> {
        let sidecar = sidecar_path(backing_path);
        if !backing_path.exists() {
            return Err(DriveError::NotFound(backing_path.to_path_buf()));
        }
        if !sidecar.exists() {
            return Err(DriveError::NotFound(sidecar));
        }
        let text = std::fs::read_to_string(&sidecar)?;
        let metadata: Metadata = serde_json::from_str(&text).map_err(|err| {
            DriveError::CorruptMetadata(format!("'{}': {err}", sidecar.display()))
        })?;
        if !(1..=METADATA_VERSION).contains(&metadata.version) {
            return Err(DriveError::CorruptMetadata(format!(
                "unsupported metadata version {} (expected 1 or {METADATA_VERSION})",
                metadata.version
            )));
        }
        let media_type = MediaType::from_id(&metadata.media_id).ok_or_else(|| {
            DriveError::CorruptMetadata(format!("unknown media id '{}'", metadata.media_id))
        })?;
        let media = MediaDefinition::custom(media_type, metadata.capacity_sectors)
            .map_err(|err| DriveError::CorruptMetadata(err.to_string()))?;
        let state = state_from_str(&metadata.state).ok_or_else(|| {
            DriveError::CorruptMetadata(format!("unknown disc state '{}'", metadata.state))
        })?;
        if state == DiscState::NoMedia {
            return Err(DriveError::CorruptMetadata(
                "sidecar describes a slot with no media".to_string(),
            ));
        }
        // The finalized flag must agree with the state (either value is
        // legitimate while ejected, since insert() restores from it);
        // otherwise write protection could be bypassed by eject+insert.
        let finalized_consistent = match state {
            DiscState::Finalized => metadata.finalized,
            DiscState::Blank | DiscState::Writing | DiscState::Appendable => !metadata.finalized,
            DiscState::Ejected => true,
            DiscState::NoMedia => unreachable!("rejected above"),
        };
        if !finalized_consistent {
            return Err(DriveError::CorruptMetadata(format!(
                "sidecar state '{}' disagrees with finalized={}",
                metadata.state, metadata.finalized
            )));
        }
        // The appendable flag only makes sense for an inserted appendable
        // disc or an ejected one that was appendable when ejected; a
        // finalized disc is no longer appendable.
        let appendable = metadata.appendable || state == DiscState::Appendable;
        if appendable && !matches!(state, DiscState::Appendable | DiscState::Ejected) {
            return Err(DriveError::CorruptMetadata(format!(
                "sidecar state '{}' disagrees with appendable=true",
                metadata.state
            )));
        }
        if appendable && metadata.finalized {
            return Err(DriveError::CorruptMetadata(
                "sidecar describes a disc that is both appendable and finalized".to_string(),
            ));
        }
        // A closed track is only meaningful once writing has begun
        // (Writing/Appendable/Finalized, or Ejected from one of those).
        if metadata.track_closed && state == DiscState::Blank {
            return Err(DriveError::CorruptMetadata(
                "sidecar describes a blank disc with a closed track".to_string(),
            ));
        }
        if let Some(reserved) = metadata.reserved_sectors {
            if reserved == 0 || reserved > metadata.capacity_sectors {
                return Err(DriveError::CorruptMetadata(format!(
                    "reserved track size {reserved} is outside capacity {}",
                    metadata.capacity_sectors
                )));
            }
        }
        if metadata.written_high_water_sectors > metadata.capacity_sectors {
            return Err(DriveError::CorruptMetadata(format!(
                "written high-water mark {} exceeds capacity {}",
                metadata.written_high_water_sectors, metadata.capacity_sectors
            )));
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(backing_path)?;
        let backing_len = file.metadata()?.len();
        if backing_len != media.capacity_bytes() {
            return Err(DriveError::CorruptMetadata(format!(
                "backing file is {backing_len} bytes but metadata capacity is {} bytes",
                media.capacity_bytes()
            )));
        }
        // Rebuild the session in the persisted state by replaying the
        // transitions that lead there. A disc left in Writing (aborted
        // burn) replays to Writing, never silently finalized.
        let mut session = DiscSession::new();
        session.insert(media).expect("fresh session accepts media");
        match state {
            DiscState::Blank => {}
            DiscState::Writing => session.begin_write().expect("blank -> writing"),
            DiscState::Appendable => {
                session.begin_write().expect("blank -> writing");
                session.close_session().expect("writing -> appendable");
            }
            DiscState::Finalized => session.finalize().expect("blank -> finalized"),
            DiscState::Ejected => {
                if metadata.finalized {
                    session.finalize().expect("blank -> finalized");
                } else if appendable {
                    session.begin_write().expect("blank -> writing");
                    session.close_session().expect("writing -> appendable");
                } else if metadata.written_high_water_sectors > 0 {
                    session.begin_write().expect("blank -> writing");
                }
                session.eject().expect("inserted -> ejected");
            }
            DiscState::NoMedia => unreachable!("rejected above"),
        }
        // Finalizing or closing the session closes the track by
        // definition, so normalize the flag for discs whose sidecar
        // predates it (v1) or understates it.
        let track_closed = metadata.track_closed
            || matches!(state, DiscState::Appendable | DiscState::Finalized)
            || (state == DiscState::Ejected && (metadata.finalized || appendable));
        Ok(VirtualDrive {
            backing_path: backing_path.to_path_buf(),
            file,
            media,
            session,
            finalized: metadata.finalized,
            appendable,
            track_closed,
            reserved_sectors: metadata.reserved_sectors,
            read_only_image: false,
            written_high_water_sectors: metadata.written_high_water_sectors,
        })
    }

    /// Mount an existing image file (e.g. an ISO) as finalized read-only
    /// media of the given type.
    ///
    /// Capacity is `ceil(file_len / 2048)` sectors and the whole image
    /// counts as written; a final partial sector reads back zero-padded.
    /// No metadata sidecar is read or written — the user's image
    /// directory is never polluted — so state lives only in memory:
    /// eject/insert cycles work, but nothing persists across dropping
    /// the drive. Writes, erase, and finalize are rejected. An empty
    /// file is [`DriveError::CorruptMetadata`] (a zero-sector disc is
    /// meaningless), as is an image too large for the media family
    /// (see `MediaDefinition::custom` bounds); a missing file is
    /// [`DriveError::NotFound`].
    pub fn open_image(path: &Path, media_type: MediaType) -> Result<Self, DriveError> {
        if !path.exists() {
            return Err(DriveError::NotFound(path.to_path_buf()));
        }
        // Read-only at the OS level too, so the image cannot be modified
        // even by a bug in this crate.
        let file = std::fs::OpenOptions::new().read(true).open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(DriveError::CorruptMetadata(format!(
                "'{}' is not a regular file",
                path.display()
            )));
        }
        let file_len = metadata.len();
        if file_len == 0 {
            return Err(DriveError::CorruptMetadata(format!(
                "image file '{}' is empty",
                path.display()
            )));
        }
        let capacity_sectors = file_len.div_ceil(SECTOR_SIZE);
        let media = MediaDefinition::custom(media_type, capacity_sectors)
            .map_err(|err| DriveError::CorruptMetadata(err.to_string()))?;
        let mut session = DiscSession::new();
        session.insert(media).expect("fresh session accepts media");
        session.finalize().expect("blank -> finalized");
        Ok(VirtualDrive {
            backing_path: path.to_path_buf(),
            file,
            media,
            session,
            finalized: true,
            appendable: false,
            track_closed: true,
            reserved_sectors: None,
            read_only_image: true,
            written_high_water_sectors: capacity_sectors,
        })
    }

    pub fn backing_path(&self) -> &Path {
        &self.backing_path
    }

    pub fn media(&self) -> &MediaDefinition {
        &self.media
    }

    pub fn state(&self) -> DiscState {
        self.session.state()
    }

    pub fn capacity_sectors(&self) -> u64 {
        self.media.capacity_sectors()
    }

    /// One past the highest sector written since creation/last erase.
    pub fn written_high_water_sectors(&self) -> u64 {
        self.written_high_water_sectors
    }

    /// Free sectors: capacity minus the written high-water mark.
    pub fn free_sectors(&self) -> u64 {
        self.capacity_sectors()
            .saturating_sub(self.written_high_water_sectors)
    }

    /// Next writable address: the written high-water mark while `Blank`
    /// or `Writing` with the track still open, otherwise `None`.
    pub fn next_writable_address(&self) -> Option<u64> {
        match self.state() {
            DiscState::Blank | DiscState::Writing if !self.track_closed => {
                Some(self.written_high_water_sectors)
            }
            _ => None,
        }
    }

    /// Reserved track size in sectors, if a track has been reserved.
    pub fn reserved_sectors(&self) -> Option<u64> {
        self.reserved_sectors
    }

    /// Whether the (single) track has been closed.
    pub fn track_closed(&self) -> bool {
        self.track_closed
    }

    /// Whether this is an existing image mounted read-only via
    /// [`VirtualDrive::open_image`].
    pub fn is_read_only_image(&self) -> bool {
        self.read_only_image
    }

    /// Snapshot of disc/track state for the MMC emulator; see
    /// [`DiscInfo`] for field semantics.
    pub fn disc_info(&self) -> DiscInfo {
        let state = self.state();
        DiscInfo {
            state,
            media_type: self.media.media_type(),
            capacity_sectors: self.capacity_sectors(),
            written_sectors: self.written_high_water_sectors,
            free_sectors: self.free_sectors(),
            track_start: 0,
            track_size: self.written_high_water_sectors,
            next_writable_address: self.next_writable_address(),
            reserved_sectors: self.reserved_sectors,
            track_closed: self.track_closed,
            session_closed: matches!(state, DiscState::Appendable | DiscState::Finalized),
            finalized: self.finalized,
            read_only_image: self.read_only_image,
        }
    }

    fn check_bounds(&self, lba: u64, sectors: u64) -> Result<(), DriveError> {
        let end = lba.checked_add(sectors);
        if end.is_none() || end.unwrap() > self.capacity_sectors() {
            return Err(DriveError::OutOfBounds {
                lba,
                sectors,
                capacity_sectors: self.capacity_sectors(),
            });
        }
        Ok(())
    }

    /// Write whole sectors starting at `lba`. `data.len()` must be a
    /// non-zero multiple of 2048. Only legal while `Blank` or `Writing`
    /// with the track still open; the first write moves the disc to
    /// `Writing`. Appendable (multisession is Phase 6), finalized,
    /// ejected, no-media, track-closed, and read-only-image discs
    /// reject writes.
    ///
    /// On write-once media, a write whose range intersects the
    /// already-written range `[0, written_high_water)` is rejected with
    /// [`DriveError::OverwriteAttempt`]; rewritable media may overwrite.
    /// Sequential enforcement (writes landing exactly at the next
    /// writable address) is the MMC emulator's job, not the backend's.
    pub fn write_sectors(&mut self, lba: u64, data: &[u8]) -> Result<(), DriveError> {
        if data.is_empty() || data.len() as u64 % SECTOR_SIZE != 0 {
            return Err(DriveError::InvalidDataLength(data.len()));
        }
        if self.read_only_image || self.track_closed {
            return Err(DriveError::InvalidState {
                state: self.state(),
                action: "write sectors",
            });
        }
        match self.state() {
            DiscState::Blank | DiscState::Writing => {}
            state => {
                return Err(DriveError::InvalidState {
                    state,
                    action: "write sectors",
                })
            }
        }
        let sectors = data.len() as u64 / SECTOR_SIZE;
        self.check_bounds(lba, sectors)?;
        if self.media.media_type().is_write_once() && lba < self.written_high_water_sectors {
            return Err(DriveError::OverwriteAttempt {
                lba,
                sectors,
                written_sectors: self.written_high_water_sectors,
            });
        }
        if sectors > MAX_TRANSFER_SECTORS {
            return Err(DriveError::TransferTooLarge {
                sectors,
                max_sectors: MAX_TRANSFER_SECTORS,
            });
        }
        self.file.seek(SeekFrom::Start(lba * SECTOR_SIZE))?;
        self.file.write_all(data)?;
        self.session.begin_write()?;
        self.written_high_water_sectors = self.written_high_water_sectors.max(lba + sectors);
        // Persist state + high-water mark after every write so an
        // aborted burn (process death, no sync) reopens inspectable
        // and resumable instead of looking blank. The sidecar is
        // small; burns arrive in chunks.
        self.persist_metadata()
    }

    /// Read `count` whole sectors starting at `lba`. Unwritten sectors
    /// read back as zeros, as does the padding of a read-only image's
    /// final partial sector. Reading an ejected disc is an error.
    pub fn read_sectors(&mut self, lba: u64, count: u64) -> Result<Vec<u8>, DriveError> {
        match self.state() {
            DiscState::Blank
            | DiscState::Writing
            | DiscState::Appendable
            | DiscState::Finalized => {}
            state => {
                return Err(DriveError::InvalidState {
                    state,
                    action: "read sectors",
                })
            }
        }
        if count > MAX_TRANSFER_SECTORS {
            return Err(DriveError::TransferTooLarge {
                sectors: count,
                max_sectors: MAX_TRANSFER_SECTORS,
            });
        }
        self.check_bounds(lba, count)?;
        let mut buffer = vec![0u8; (count * SECTOR_SIZE) as usize];
        if count > 0 {
            self.file.seek(SeekFrom::Start(lba * SECTOR_SIZE))?;
            if self.read_only_image {
                // The image may end mid-sector; read what exists and
                // leave the rest of the buffer as zero padding.
                let mut filled = 0;
                while filled < buffer.len() {
                    match self.file.read(&mut buffer[filled..])? {
                        0 => break,
                        read => filled += read,
                    }
                }
            } else {
                self.file.read_exact(&mut buffer)?;
            }
        }
        Ok(buffer)
    }

    /// Reserve the (single) track at a fixed size, MMC RESERVE TRACK
    /// style. Legal while `Blank` or `Writing` with the track still
    /// open and no existing reservation; `sectors` must be non-zero and
    /// no larger than the free space. Persists metadata. The
    /// reservation is bookkeeping for the emulator (reported via
    /// [`DiscInfo::reserved_sectors`]); it is kept until erase.
    pub fn reserve_track(&mut self, sectors: u64) -> Result<(), DriveError> {
        match self.state() {
            DiscState::Blank | DiscState::Writing if !self.track_closed => {}
            state => {
                return Err(DriveError::InvalidState {
                    state,
                    action: "reserve track",
                })
            }
        }
        if self.reserved_sectors.is_some() {
            return Err(DriveError::TrackAlreadyReserved);
        }
        if self.written_high_water_sectors > 0 {
            // The reservation is the total track size; reserving after
            // writing has begun would brick the disc.
            return Err(DriveError::InvalidState {
                state: self.state(),
                action: "reserve track after writing has begun",
            });
        }
        let free_sectors = self.free_sectors();
        if sectors == 0 || sectors > free_sectors {
            return Err(DriveError::InvalidReservation {
                sectors,
                free_sectors,
            });
        }
        self.reserved_sectors = Some(sectors);
        if let Err(err) = self.persist_metadata() {
            self.reserved_sectors = None;
            return Err(err);
        }
        Ok(())
    }

    /// Close the (single) track, MMC CLOSE TRACK style: the disc stays
    /// in `Writing` (the session is still open) but no further writes
    /// are accepted. Only legal from `Writing` with the track still
    /// open; closing twice is an error. Syncs and persists metadata.
    pub fn close_track(&mut self) -> Result<(), DriveError> {
        if self.state() != DiscState::Writing || self.track_closed {
            return Err(DriveError::InvalidState {
                state: self.state(),
                action: "close track",
            });
        }
        self.track_closed = true;
        self.sync()
    }

    /// Close the session without finalizing the disc, MMC CLOSE
    /// SESSION style: `Writing -> Appendable`, implying the track is
    /// closed. Syncs and persists metadata.
    pub fn close_session(&mut self) -> Result<(), DriveError> {
        self.session.close_session()?;
        self.track_closed = true;
        self.appendable = true;
        self.sync()
    }

    /// Flush and sync the backing file, then persist metadata. For a
    /// read-only image this only flushes: nothing was written and no
    /// sidecar is ever persisted next to the user's image.
    pub fn sync(&mut self) -> Result<(), DriveError> {
        self.file.flush()?;
        if self.read_only_image {
            return Ok(());
        }
        self.file.sync_all()?;
        self.persist_metadata()
    }

    /// Finalize the disc (write-protect it) from `Blank`, `Writing`, or
    /// `Appendable`. Implies the track and session are closed. Syncs
    /// data and persists metadata. Read-only images reject finalize.
    pub fn finalize(&mut self) -> Result<(), DriveError> {
        if self.read_only_image {
            return Err(DriveError::InvalidState {
                state: self.state(),
                action: "finalize",
            });
        }
        self.session.finalize()?;
        self.finalized = true;
        self.appendable = false;
        self.track_closed = true;
        self.sync()
    }

    /// Eject the disc. Syncs data and persists metadata; reads and writes
    /// are rejected until [`VirtualDrive::insert`] is called.
    pub fn eject(&mut self) -> Result<(), DriveError> {
        self.session.eject()?;
        self.sync()
    }

    /// Re-insert an ejected disc, returning to `Finalized` if it was
    /// finalized, `Appendable` if its session was closed, `Writing` if
    /// partially written, otherwise `Blank`. Track-closed and reserved
    /// state are preserved across the eject/insert cycle.
    pub fn insert(&mut self) -> Result<(), DriveError> {
        if self.state() != DiscState::Ejected {
            return Err(DriveError::InvalidState {
                state: self.state(),
                action: "insert media",
            });
        }
        // The core session models insert as "fresh blank disc", so rebuild
        // it and replay to the state this disc actually returns to.
        let mut session = DiscSession::new();
        session
            .insert(self.media)
            .expect("fresh session accepts media");
        if self.finalized {
            session.finalize().expect("blank -> finalized");
        } else if self.appendable {
            session.begin_write().expect("blank -> writing");
            session.close_session().expect("writing -> appendable");
        } else if self.written_high_water_sectors > 0 {
            session.begin_write().expect("blank -> writing");
        }
        self.session = session;
        self.persist_metadata()
    }

    /// Erase a rewritable disc back to blank: the backing file is
    /// re-sparsified (truncated and re-extended) so old data is gone and
    /// disk space is returned. Write-once media errors.
    pub fn erase(&mut self) -> Result<(), DriveError> {
        if self.read_only_image {
            return Err(DriveError::InvalidState {
                state: self.state(),
                action: "erase",
            });
        }
        // Session validates state and rewritability first.
        self.session.erase()?;
        self.file.set_len(0)?;
        self.file.set_len(self.media.capacity_bytes())?;
        self.file.seek(SeekFrom::Start(0))?;
        self.finalized = false;
        self.appendable = false;
        self.track_closed = false;
        self.reserved_sectors = None;
        self.written_high_water_sectors = 0;
        self.sync()
    }

    fn persist_metadata(&self) -> Result<(), DriveError> {
        // Read-only images never get a sidecar: do not pollute the
        // directory holding the user's image file.
        if self.read_only_image {
            return Ok(());
        }
        let metadata = Metadata {
            version: METADATA_VERSION,
            media_id: self.media.media_type().id().to_string(),
            capacity_sectors: self.media.capacity_sectors(),
            state: state_to_str(self.state()).to_string(),
            finalized: self.finalized,
            written_high_water_sectors: self.written_high_water_sectors,
            track_closed: self.track_closed,
            reserved_sectors: self.reserved_sectors,
            appendable: self.appendable,
        };
        let text = serde_json::to_string_pretty(&metadata)
            .map_err(|err| DriveError::CorruptMetadata(err.to_string()))?;
        // Write to a temp file in the same directory, then rename, so a
        // crash never leaves a half-written sidecar.
        let sidecar = sidecar_path(&self.backing_path);
        let mut temp_os = sidecar.as_os_str().to_os_string();
        temp_os.push(format!(".tmp-{}", std::process::id()));
        let temp_path = PathBuf::from(temp_os);
        {
            let mut temp = std::fs::File::create(&temp_path)?;
            temp.write_all(text.as_bytes())?;
            temp.sync_all()?;
        }
        // std::fs::rename replaces an existing file on Windows too
        // (MoveFileExW + MOVEFILE_REPLACE_EXISTING); no pre-delete, so a
        // crash never leaves a backing file without its sidecar.
        match std::fs::rename(&temp_path, &sidecar) {
            Ok(()) => {
                // Fsync the directory so the rename itself is durable
                // (Unix; on Windows the rename is the best available).
                #[cfg(unix)]
                if let Some(parent) = sidecar.parent() {
                    if let Ok(dir) = std::fs::File::open(parent) {
                        let _ = dir.sync_all();
                    }
                }
                Ok(())
            }
            Err(err) => {
                let _ = std::fs::remove_file(&temp_path);
                Err(DriveError::Io(err))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "virtualburn-drive-test-{}-{unique}",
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

    fn media(media_type: MediaType) -> MediaDefinition {
        MediaDefinition::custom(media_type, 100).unwrap()
    }

    #[test]
    fn create_write_read_roundtrip() {
        let dir = TempDir::new();
        let backing = dir.0.join("disc.vb");
        let mut drive = VirtualDrive::create(&backing, media(MediaType::CdRw)).unwrap();
        assert_eq!(drive.state(), DiscState::Blank);
        assert_eq!(drive.capacity_sectors(), 100);
        assert_eq!(
            std::fs::metadata(&backing).unwrap().len(),
            100 * SECTOR_SIZE
        );
        assert!(sidecar_path(&backing).exists());

        let payload = vec![0xABu8; 2 * SECTOR_SIZE as usize];
        drive.write_sectors(10, &payload).unwrap();
        assert_eq!(drive.state(), DiscState::Writing);
        assert_eq!(drive.written_high_water_sectors(), 12);
        assert_eq!(drive.read_sectors(10, 2).unwrap(), payload);
        // Unwritten sectors read as zeros.
        assert_eq!(
            drive.read_sectors(0, 1).unwrap(),
            vec![0u8; SECTOR_SIZE as usize]
        );
        drive.sync().unwrap();
    }

    #[test]
    fn bounds_and_length_validation() {
        let dir = TempDir::new();
        let backing = dir.0.join("disc.vb");
        let mut drive = VirtualDrive::create(&backing, media(MediaType::CdR)).unwrap();
        let one_sector = vec![1u8; SECTOR_SIZE as usize];

        assert!(matches!(
            drive.write_sectors(100, &one_sector),
            Err(DriveError::OutOfBounds { .. })
        ));
        assert!(matches!(
            drive.write_sectors(99, &vec![1u8; 2 * SECTOR_SIZE as usize]),
            Err(DriveError::OutOfBounds { .. })
        ));
        assert!(matches!(
            drive.read_sectors(99, 2),
            Err(DriveError::OutOfBounds { .. })
        ));
        assert!(matches!(
            drive.read_sectors(u64::MAX, 1),
            Err(DriveError::OutOfBounds { .. })
        ));
        // Last sector exactly fits.
        drive.write_sectors(99, &one_sector).unwrap();
        assert_eq!(drive.read_sectors(99, 1).unwrap(), one_sector);

        assert!(matches!(
            drive.write_sectors(0, &[1u8; 100]),
            Err(DriveError::InvalidDataLength(100))
        ));
        assert!(matches!(
            drive.write_sectors(0, &[]),
            Err(DriveError::InvalidDataLength(0))
        ));
    }

    #[test]
    fn finalized_disc_rejects_writes_but_reads() {
        let dir = TempDir::new();
        let backing = dir.0.join("disc.vb");
        let mut drive = VirtualDrive::create(&backing, media(MediaType::DvdR)).unwrap();
        let payload = vec![9u8; SECTOR_SIZE as usize];
        drive.write_sectors(0, &payload).unwrap();
        drive.finalize().unwrap();
        assert_eq!(drive.state(), DiscState::Finalized);
        assert!(matches!(
            drive.write_sectors(1, &payload),
            Err(DriveError::InvalidState { .. })
        ));
        assert_eq!(drive.read_sectors(0, 1).unwrap(), payload);
        // Double finalize is invalid too.
        assert!(drive.finalize().is_err());
    }

    #[test]
    fn erase_rewritable_vs_write_once() {
        let dir = TempDir::new();

        let backing = dir.0.join("rw.vb");
        let mut drive = VirtualDrive::create(&backing, media(MediaType::DvdPlusRw)).unwrap();
        drive
            .write_sectors(0, &vec![5u8; SECTOR_SIZE as usize])
            .unwrap();
        drive.finalize().unwrap();
        drive.erase().unwrap();
        assert_eq!(drive.state(), DiscState::Blank);
        assert_eq!(drive.written_high_water_sectors(), 0);
        assert_eq!(
            drive.read_sectors(0, 1).unwrap(),
            vec![0u8; SECTOR_SIZE as usize]
        );
        // Writable again after erase.
        drive
            .write_sectors(0, &vec![6u8; SECTOR_SIZE as usize])
            .unwrap();

        let backing = dir.0.join("once.vb");
        let mut drive = VirtualDrive::create(&backing, media(MediaType::DvdR)).unwrap();
        drive
            .write_sectors(0, &vec![5u8; SECTOR_SIZE as usize])
            .unwrap();
        assert!(matches!(drive.erase(), Err(DriveError::WriteOnceMedia)));
        drive.finalize().unwrap();
        assert!(matches!(drive.erase(), Err(DriveError::WriteOnceMedia)));
        assert_eq!(drive.state(), DiscState::Finalized);
    }

    #[test]
    fn metadata_persists_across_open() {
        let dir = TempDir::new();
        let backing = dir.0.join("disc.vb");
        {
            let mut drive = VirtualDrive::create(&backing, media(MediaType::CdRw)).unwrap();
            drive
                .write_sectors(3, &vec![3u8; SECTOR_SIZE as usize])
                .unwrap();
            drive.sync().unwrap();
        }
        {
            let mut drive = VirtualDrive::open(&backing).unwrap();
            assert_eq!(drive.state(), DiscState::Writing);
            assert_eq!(drive.media().media_type(), MediaType::CdRw);
            assert_eq!(drive.capacity_sectors(), 100);
            assert_eq!(drive.written_high_water_sectors(), 4);
            assert_eq!(
                drive.read_sectors(3, 1).unwrap(),
                vec![3u8; SECTOR_SIZE as usize]
            );
            drive.finalize().unwrap();
            drive.eject().unwrap();
        }
        {
            let mut drive = VirtualDrive::open(&backing).unwrap();
            assert_eq!(drive.state(), DiscState::Ejected);
            // Ejected: no reads or writes until re-inserted.
            assert!(drive.read_sectors(0, 1).is_err());
            assert!(drive
                .write_sectors(0, &vec![1u8; SECTOR_SIZE as usize])
                .is_err());
            drive.insert().unwrap();
            // It was finalized before eject, so it comes back finalized.
            assert_eq!(drive.state(), DiscState::Finalized);
            assert_eq!(
                drive.read_sectors(3, 1).unwrap(),
                vec![3u8; SECTOR_SIZE as usize]
            );
        }
    }

    #[test]
    fn create_refuses_to_clobber_and_open_requires_sidecar() {
        let dir = TempDir::new();
        let backing = dir.0.join("disc.vb");
        let _drive = VirtualDrive::create(&backing, media(MediaType::CdR)).unwrap();
        assert!(matches!(
            VirtualDrive::create(&backing, media(MediaType::CdR)),
            Err(DriveError::AlreadyExists(_))
        ));
        assert!(matches!(
            VirtualDrive::open(&dir.0.join("missing.vb")),
            Err(DriveError::NotFound(_))
        ));
        // Backing without sidecar.
        let orphan = dir.0.join("orphan.vb");
        std::fs::write(&orphan, vec![0u8; 2048]).unwrap();
        assert!(matches!(
            VirtualDrive::open(&orphan),
            Err(DriveError::NotFound(_))
        ));
        // Corrupt sidecar JSON.
        let corrupt = dir.0.join("corrupt.vb");
        std::fs::write(&corrupt, vec![0u8; 2048]).unwrap();
        std::fs::write(sidecar_path(&corrupt), "not json").unwrap();
        assert!(matches!(
            VirtualDrive::open(&corrupt),
            Err(DriveError::CorruptMetadata(_))
        ));
    }

    #[test]
    fn reserve_close_track_close_session_and_appendable_persist() {
        let dir = TempDir::new();
        let backing = dir.0.join("disc.vb");
        let payload = vec![7u8; SECTOR_SIZE as usize];
        {
            let mut drive = VirtualDrive::create(&backing, media(MediaType::CdR)).unwrap();
            let info = drive.disc_info();
            assert_eq!(info.state, DiscState::Blank);
            assert_eq!(info.media_type, MediaType::CdR);
            assert_eq!(info.capacity_sectors, 100);
            assert_eq!(info.written_sectors, 0);
            assert_eq!(info.free_sectors, 100);
            assert_eq!(info.track_start, 0);
            assert_eq!(info.track_size, 0);
            assert_eq!(info.next_writable_address, Some(0));
            assert_eq!(info.reserved_sectors, None);
            assert!(!info.track_closed);
            assert!(!info.session_closed);
            assert!(!info.finalized);
            assert!(!info.read_only_image);

            // Nothing to close on a blank disc.
            assert!(matches!(
                drive.close_track(),
                Err(DriveError::InvalidState { .. })
            ));
            assert!(matches!(
                drive.close_session(),
                Err(DriveError::InvalidState { .. })
            ));

            // Reservation size must be 1..=free, and only once.
            assert!(matches!(
                drive.reserve_track(0),
                Err(DriveError::InvalidReservation {
                    sectors: 0,
                    free_sectors: 100
                })
            ));
            assert!(matches!(
                drive.reserve_track(101),
                Err(DriveError::InvalidReservation { .. })
            ));
            drive.reserve_track(40).unwrap();
            assert_eq!(drive.reserved_sectors(), Some(40));
            assert!(matches!(
                drive.reserve_track(1),
                Err(DriveError::TrackAlreadyReserved)
            ));

            drive.write_sectors(0, &payload).unwrap();
            drive.write_sectors(1, &payload).unwrap();
            let info = drive.disc_info();
            assert_eq!(info.state, DiscState::Writing);
            assert_eq!(info.written_sectors, 2);
            assert_eq!(info.free_sectors, 98);
            assert_eq!(info.track_size, 2);
            assert_eq!(info.next_writable_address, Some(2));
            assert_eq!(drive.free_sectors(), 98);
            assert_eq!(drive.next_writable_address(), Some(2));

            drive.close_track().unwrap();
            assert_eq!(drive.state(), DiscState::Writing);
            assert!(drive.track_closed());
            assert_eq!(drive.next_writable_address(), None);
            // Track closed: no more writes, no second close, no reserve.
            assert!(matches!(
                drive.write_sectors(2, &payload),
                Err(DriveError::InvalidState { .. })
            ));
            assert!(matches!(
                drive.close_track(),
                Err(DriveError::InvalidState { .. })
            ));
        }
        {
            // Reservation and track-closed survive reopening.
            let mut drive = VirtualDrive::open(&backing).unwrap();
            assert_eq!(drive.state(), DiscState::Writing);
            assert!(drive.track_closed());
            assert_eq!(drive.reserved_sectors(), Some(40));
            assert_eq!(drive.disc_info().written_sectors, 2);
            assert_eq!(drive.next_writable_address(), None);

            drive.close_session().unwrap();
            let info = drive.disc_info();
            assert_eq!(info.state, DiscState::Appendable);
            assert!(info.track_closed);
            assert!(info.session_closed);
            assert!(!info.finalized);
            assert_eq!(info.next_writable_address, None);
            // Appendable rejects writing (multisession is Phase 6) but reads.
            assert!(matches!(
                drive.write_sectors(2, &payload),
                Err(DriveError::InvalidState { .. })
            ));
            assert_eq!(drive.read_sectors(0, 1).unwrap(), payload);
            assert!(drive.close_session().is_err());
            assert!(drive.close_track().is_err());
            assert!(drive.reserve_track(1).is_err());

            // Eject/insert returns to Appendable, not Writing.
            drive.eject().unwrap();
            drive.insert().unwrap();
            assert_eq!(drive.state(), DiscState::Appendable);
        }
        {
            // Appendable persists across open...
            let mut drive = VirtualDrive::open(&backing).unwrap();
            assert_eq!(drive.state(), DiscState::Appendable);
            assert!(drive.track_closed());
            assert_eq!(drive.reserved_sectors(), Some(40));
            assert!(!drive.disc_info().finalized);
            // ...including through an eject persisted to the sidecar.
            drive.eject().unwrap();
        }
        {
            let mut drive = VirtualDrive::open(&backing).unwrap();
            assert_eq!(drive.state(), DiscState::Ejected);
            drive.insert().unwrap();
            assert_eq!(drive.state(), DiscState::Appendable);
            // Finalize is legal from Appendable.
            drive.finalize().unwrap();
            let info = drive.disc_info();
            assert_eq!(info.state, DiscState::Finalized);
            assert!(info.session_closed);
            assert!(info.finalized);
            assert!(info.track_closed);
        }
    }

    #[test]
    fn reopen_after_abort_stays_writing_not_finalized() {
        let dir = TempDir::new();
        let backing = dir.0.join("disc.vb");
        let payload = vec![3u8; SECTOR_SIZE as usize];
        {
            let mut drive = VirtualDrive::create(&backing, media(MediaType::DvdR)).unwrap();
            for lba in 0..3 {
                drive.write_sectors(lba, &payload).unwrap();
            }
            drive.sync().unwrap();
            // Burn aborted here: dropped mid-Writing, never closed or
            // finalized.
        }
        {
            let mut drive = VirtualDrive::open(&backing).unwrap();
            let info = drive.disc_info();
            assert_eq!(info.state, DiscState::Writing);
            assert_eq!(info.written_sectors, 3);
            assert!(!info.finalized);
            assert!(!info.session_closed);
            assert!(!info.track_closed);
            assert_eq!(info.next_writable_address, Some(3));
            assert_eq!(drive.read_sectors(2, 1).unwrap(), payload);
            // The burn can resume where it left off.
            drive.write_sectors(3, &payload).unwrap();
            drive.sync().unwrap();
        }
        let drive = VirtualDrive::open(&backing).unwrap();
        assert_eq!(drive.state(), DiscState::Writing);
        assert_eq!(drive.written_high_water_sectors(), 4);
    }

    #[test]
    fn overwrite_protection_write_once_vs_rewritable() {
        let dir = TempDir::new();
        let payload = vec![1u8; SECTOR_SIZE as usize];

        let backing = dir.0.join("once.vb");
        let mut drive = VirtualDrive::create(&backing, media(MediaType::CdR)).unwrap();
        drive.write_sectors(0, &payload).unwrap();
        drive.write_sectors(1, &payload).unwrap();
        for lba in [0, 1] {
            assert!(matches!(
                drive.write_sectors(lba, &payload),
                Err(DriveError::OverwriteAttempt {
                    lba: got,
                    sectors: 1,
                    written_sectors: 2
                }) if got == lba
            ));
        }
        // A range straddling the high-water mark is also an overwrite.
        assert!(matches!(
            drive.write_sectors(1, &vec![1u8; 2 * SECTOR_SIZE as usize]),
            Err(DriveError::OverwriteAttempt { .. })
        ));
        // Appending at the high-water mark is fine. A gap write is also
        // accepted by the backend (sequential enforcement is the
        // emulator's job), but it raises the high-water mark, so the
        // skipped range counts as written from then on.
        drive.write_sectors(2, &payload).unwrap();
        drive.write_sectors(10, &payload).unwrap();
        assert_eq!(drive.written_high_water_sectors(), 11);
        assert!(matches!(
            drive.write_sectors(5, &payload),
            Err(DriveError::OverwriteAttempt {
                written_sectors: 11,
                ..
            })
        ));

        let backing = dir.0.join("rw.vb");
        let mut drive = VirtualDrive::create(&backing, media(MediaType::CdRw)).unwrap();
        drive
            .write_sectors(0, &vec![5u8; SECTOR_SIZE as usize])
            .unwrap();
        // Rewritable media may overwrite in place.
        drive
            .write_sectors(0, &vec![6u8; SECTOR_SIZE as usize])
            .unwrap();
        assert_eq!(drive.written_high_water_sectors(), 1);
        assert_eq!(
            drive.read_sectors(0, 1).unwrap(),
            vec![6u8; SECTOR_SIZE as usize]
        );
    }

    #[test]
    fn open_image_is_finalized_read_only_without_sidecar() {
        let dir = TempDir::new();
        let image = dir.0.join("image.iso");
        let mut contents = vec![0x11u8; SECTOR_SIZE as usize];
        contents.extend_from_slice(&[0x22u8; 100]);
        std::fs::write(&image, &contents).unwrap();

        // Even on rewritable media type, an image cannot be erased.
        let mut drive = VirtualDrive::open_image(&image, MediaType::CdRw).unwrap();
        let info = drive.disc_info();
        assert_eq!(info.state, DiscState::Finalized);
        assert_eq!(info.media_type, MediaType::CdRw);
        assert_eq!(info.capacity_sectors, 2);
        assert_eq!(info.written_sectors, 2);
        assert_eq!(info.free_sectors, 0);
        assert_eq!(info.track_size, 2);
        assert_eq!(info.next_writable_address, None);
        assert!(info.track_closed);
        assert!(info.session_closed);
        assert!(info.finalized);
        assert!(info.read_only_image);
        assert!(drive.is_read_only_image());
        assert!(!sidecar_path(&image).exists());

        assert_eq!(
            drive.read_sectors(0, 1).unwrap(),
            vec![0x11u8; SECTOR_SIZE as usize]
        );
        // Final partial sector reads back zero-padded.
        let mut expected = vec![0x22u8; 100];
        expected.resize(SECTOR_SIZE as usize, 0);
        assert_eq!(drive.read_sectors(1, 1).unwrap(), expected);
        assert!(matches!(
            drive.read_sectors(2, 1),
            Err(DriveError::OutOfBounds { .. })
        ));

        let payload = vec![1u8; SECTOR_SIZE as usize];
        assert!(drive.write_sectors(0, &payload).is_err());
        assert!(drive.erase().is_err());
        assert!(drive.finalize().is_err());
        assert!(drive.reserve_track(1).is_err());
        assert!(drive.close_track().is_err());
        assert!(drive.close_session().is_err());
        drive.sync().unwrap();
        assert!(!sidecar_path(&image).exists());

        // Eject/insert works in memory and still writes no sidecar.
        drive.eject().unwrap();
        assert!(drive.read_sectors(0, 1).is_err());
        drive.insert().unwrap();
        assert_eq!(drive.state(), DiscState::Finalized);
        assert_eq!(drive.read_sectors(1, 1).unwrap(), expected);
        assert!(!sidecar_path(&image).exists());
        // The image file itself is untouched.
        assert_eq!(std::fs::read(&image).unwrap(), contents);

        let empty = dir.0.join("empty.iso");
        std::fs::write(&empty, []).unwrap();
        assert!(matches!(
            VirtualDrive::open_image(&empty, MediaType::CdR),
            Err(DriveError::CorruptMetadata(_))
        ));
        assert!(matches!(
            VirtualDrive::open_image(&dir.0.join("missing.iso"), MediaType::CdR),
            Err(DriveError::NotFound(_))
        ));
    }

    #[test]
    fn v1_sidecars_still_open_with_defaults() {
        let dir = TempDir::new();

        // v1 finalized disc: track_closed normalizes to true, no
        // reservation.
        let backing = dir.0.join("finalized.vb");
        std::fs::write(&backing, vec![9u8; 100 * SECTOR_SIZE as usize]).unwrap();
        std::fs::write(
            sidecar_path(&backing),
            r#"{"version":1,"media_id":"cd-rw","capacity_sectors":100,"state":"finalized","finalized":true,"written_high_water_sectors":1}"#,
        )
        .unwrap();
        let mut drive = VirtualDrive::open(&backing).unwrap();
        assert_eq!(drive.state(), DiscState::Finalized);
        assert!(drive.track_closed());
        assert_eq!(drive.reserved_sectors(), None);
        assert_eq!(
            drive.read_sectors(0, 1).unwrap(),
            vec![9u8; SECTOR_SIZE as usize]
        );

        // v1 writing disc: defaults false/None, and the next sync
        // upgrades the sidecar to version 2.
        let backing = dir.0.join("writing.vb");
        std::fs::write(&backing, vec![0u8; 100 * SECTOR_SIZE as usize]).unwrap();
        std::fs::write(
            sidecar_path(&backing),
            r#"{"version":1,"media_id":"cd-r","capacity_sectors":100,"state":"writing","finalized":false,"written_high_water_sectors":4}"#,
        )
        .unwrap();
        let mut drive = VirtualDrive::open(&backing).unwrap();
        assert_eq!(drive.state(), DiscState::Writing);
        assert!(!drive.track_closed());
        assert_eq!(drive.reserved_sectors(), None);
        assert_eq!(drive.next_writable_address(), Some(4));
        drive.sync().unwrap();
        let text = std::fs::read_to_string(sidecar_path(&backing)).unwrap();
        assert!(text.contains("\"version\": 2"), "{text}");
        assert!(text.contains("\"track_closed\": false"), "{text}");
    }

    #[test]
    fn erase_from_appendable_resets_track_state() {
        let dir = TempDir::new();
        let backing = dir.0.join("disc.vb");
        let payload = vec![4u8; SECTOR_SIZE as usize];
        let mut drive = VirtualDrive::create(&backing, media(MediaType::DvdPlusRw)).unwrap();
        drive.reserve_track(10).unwrap();
        drive.write_sectors(0, &payload).unwrap();
        drive.close_session().unwrap();
        assert_eq!(drive.state(), DiscState::Appendable);
        drive.erase().unwrap();
        let info = drive.disc_info();
        assert_eq!(info.state, DiscState::Blank);
        assert_eq!(info.written_sectors, 0);
        assert_eq!(info.reserved_sectors, None);
        assert!(!info.track_closed);
        assert!(!info.session_closed);
        assert_eq!(info.next_writable_address, Some(0));
        // Fully writable again, including a fresh reservation.
        drive.reserve_track(5).unwrap();
        drive.write_sectors(0, &payload).unwrap();
    }
}
