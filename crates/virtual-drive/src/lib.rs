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
//! This is **not** a virtual drive yet: nothing here registers a device
//! with Windows or speaks SCSI/MMC. Phase 2+ is expected to drive this
//! backend from an MMC command layer (READ(10), WRITE(10), SYNCHRONIZE
//! CACHE, CLOSE TRACK/SESSION, START STOP UNIT for eject, ...), which is
//! why the API is deliberately sector-shaped.
//!
//! Durability: writes go to the backing file immediately, but metadata
//! (state, high-water mark) is only persisted on [`VirtualDrive::sync`],
//! [`VirtualDrive::finalize`], [`VirtualDrive::eject`],
//! [`VirtualDrive::insert`], and [`VirtualDrive::erase`]. Call `sync`
//! before dropping a drive whose state must survive. If an operation
//! returns an error part-way (e.g. a failed sync during finalize), the
//! in-memory state may diverge from the sidecar; reopen the drive with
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

/// Metadata format version written to the sidecar.
const METADATA_VERSION: u32 = 1;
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
}

fn state_to_str(state: DiscState) -> &'static str {
    match state {
        DiscState::NoMedia => "no-media",
        DiscState::Blank => "blank",
        DiscState::Writing => "writing",
        DiscState::Finalized => "finalized",
        DiscState::Ejected => "ejected",
    }
}

fn state_from_str(text: &str) -> Option<DiscState> {
    match text {
        "no-media" => Some(DiscState::NoMedia),
        "blank" => Some(DiscState::Blank),
        "writing" => Some(DiscState::Writing),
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
        if metadata.version != METADATA_VERSION {
            return Err(DriveError::CorruptMetadata(format!(
                "unsupported metadata version {} (expected {METADATA_VERSION})",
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
            DiscState::Blank | DiscState::Writing => !metadata.finalized,
            DiscState::Ejected => true,
            DiscState::NoMedia => unreachable!("rejected above"),
        };
        if !finalized_consistent {
            return Err(DriveError::CorruptMetadata(format!(
                "sidecar state '{}' disagrees with finalized={}",
                metadata.state, metadata.finalized
            )));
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
        // transitions that lead there.
        let mut session = DiscSession::new();
        session.insert(media).expect("fresh session accepts media");
        match state {
            DiscState::Blank => {}
            DiscState::Writing => session.begin_write().expect("blank -> writing"),
            DiscState::Finalized => session.finalize().expect("blank -> finalized"),
            DiscState::Ejected => {
                if metadata.finalized {
                    session.finalize().expect("blank -> finalized");
                } else if metadata.written_high_water_sectors > 0 {
                    session.begin_write().expect("blank -> writing");
                }
                session.eject().expect("inserted -> ejected");
            }
            DiscState::NoMedia => unreachable!("rejected above"),
        }
        Ok(VirtualDrive {
            backing_path: backing_path.to_path_buf(),
            file,
            media,
            session,
            finalized: metadata.finalized,
            written_high_water_sectors: metadata.written_high_water_sectors,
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
    /// non-zero multiple of 2048. Only legal while `Blank` or `Writing`;
    /// the first write moves the disc to `Writing`. Finalized, ejected,
    /// and no-media discs reject writes.
    pub fn write_sectors(&mut self, lba: u64, data: &[u8]) -> Result<(), DriveError> {
        if data.is_empty() || data.len() as u64 % SECTOR_SIZE != 0 {
            return Err(DriveError::InvalidDataLength(data.len()));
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
        self.file.seek(SeekFrom::Start(lba * SECTOR_SIZE))?;
        self.file.write_all(data)?;
        self.session.begin_write()?;
        self.written_high_water_sectors = self.written_high_water_sectors.max(lba + sectors);
        Ok(())
    }

    /// Read `count` whole sectors starting at `lba`. Unwritten sectors
    /// read back as zeros. Reading an ejected disc is an error.
    pub fn read_sectors(&mut self, lba: u64, count: u64) -> Result<Vec<u8>, DriveError> {
        match self.state() {
            DiscState::Blank | DiscState::Writing | DiscState::Finalized => {}
            state => {
                return Err(DriveError::InvalidState {
                    state,
                    action: "read sectors",
                })
            }
        }
        self.check_bounds(lba, count)?;
        let mut buffer = vec![0u8; (count * SECTOR_SIZE) as usize];
        if count > 0 {
            self.file.seek(SeekFrom::Start(lba * SECTOR_SIZE))?;
            self.file.read_exact(&mut buffer)?;
        }
        Ok(buffer)
    }

    /// Flush and sync the backing file, then persist metadata.
    pub fn sync(&mut self) -> Result<(), DriveError> {
        self.file.flush()?;
        self.file.sync_all()?;
        self.persist_metadata()
    }

    /// Finalize the disc (write-protect it) from `Blank` or `Writing`.
    /// Syncs data and persists metadata.
    pub fn finalize(&mut self) -> Result<(), DriveError> {
        self.session.finalize()?;
        self.finalized = true;
        self.sync()
    }

    /// Eject the disc. Syncs data and persists metadata; reads and writes
    /// are rejected until [`VirtualDrive::insert`] is called.
    pub fn eject(&mut self) -> Result<(), DriveError> {
        self.session.eject()?;
        self.sync()
    }

    /// Re-insert an ejected disc, returning to `Finalized` if it was
    /// finalized, `Writing` if partially written, otherwise `Blank`.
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
        // Session validates state and rewritability first.
        self.session.erase()?;
        self.file.set_len(0)?;
        self.file.set_len(self.media.capacity_bytes())?;
        self.file.seek(SeekFrom::Start(0))?;
        self.finalized = false;
        self.written_high_water_sectors = 0;
        self.sync()
    }

    fn persist_metadata(&self) -> Result<(), DriveError> {
        let metadata = Metadata {
            version: METADATA_VERSION,
            media_id: self.media.media_type().id().to_string(),
            capacity_sectors: self.media.capacity_sectors(),
            state: state_to_str(self.state()).to_string(),
            finalized: self.finalized,
            written_high_water_sectors: self.written_high_water_sectors,
        };
        let text = serde_json::to_string_pretty(&metadata)
            .map_err(|err| DriveError::CorruptMetadata(err.to_string()))?;
        // Write to a temp file in the same directory, then rename, so a
        // crash never leaves a half-written sidecar.
        let sidecar = sidecar_path(&self.backing_path);
        let mut temp_os = sidecar.as_os_str().to_os_string();
        temp_os.push(format!(".tmp-{}", std::process::id()));
        let temp_path = PathBuf::from(temp_os);
        std::fs::write(&temp_path, text)?;
        // std::fs::rename replaces an existing file on Windows too
        // (MoveFileExW + MOVEFILE_REPLACE_EXISTING); no pre-delete, so a
        // crash never leaves a backing file without its sidecar.
        match std::fs::rename(&temp_path, &sidecar) {
            Ok(()) => Ok(()),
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
}
