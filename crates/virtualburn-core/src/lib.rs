//! VirtualBurn core types.
//!
//! Scope: media definitions, capacity presets, MMC profile codes and media
//! properties (Phase 3), and the disc session state machine shared by the
//! ISO engine, the sector-level virtual-drive backend, the CLI, the MMC
//! emulator, and (later) the desktop app.
//!
//! Nothing in this crate talks to Windows or SCSI directly; it only carries
//! the shared vocabulary (including the MMC profile codes the emulator
//! reports) that those layers agree on. UDF is likewise deferred; images
//! are ISO 9660 + Joliet only. This crate has zero external dependencies.

use std::fmt;

/// Logical sector size for all supported media, in bytes.
///
/// CD-ROM Mode 1 and DVD user data are both addressed in 2048-byte sectors,
/// which is also the ISO 9660 logical block size VirtualBurn writes.
pub const SECTOR_SIZE: u64 = 2048;

/// Largest custom capacity accepted for CD media, in sectors.
///
/// 400,000 sectors (~781 MiB) sits comfortably above the largest common
/// blank (99-minute / ~870 MB overburn media is ~445,500 sectors at the
/// theoretical limit, but such media is rare and unreliable); the bound
/// exists to catch unit mistakes (bytes passed as sectors), not to model
/// every exotic blank. Presets cover the standard sizes.
pub const MAX_CD_SECTORS: u64 = 400_000;

/// Largest custom capacity accepted for DVD media, in sectors.
///
/// 2,400,000 sectors (~4.57 GiB) is above every single-layer preset
/// (DVD-R SL is 2,298,496) while still catching unit mistakes. Dual-layer
/// media (~4.17M sectors) is out of scope for Phase 1.
pub const MAX_DVD_SECTORS: u64 = 2_400_000;

/// Errors produced by the core crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreError {
    /// A disc-session action was attempted from a state that forbids it.
    InvalidTransition {
        /// State the session was in.
        from: DiscState,
        /// Action that was attempted, e.g. `"begin_write"`.
        action: &'static str,
    },
    /// Erase was attempted on write-once media.
    WriteOnceMedia,
    /// A capacity preset does not belong to the media type's family.
    CapacityMismatch(String),
    /// A custom capacity is zero or outside sane family bounds.
    InvalidCapacity(String),
    /// A media id string did not match any known media type.
    UnknownMedia(String),
    /// A preset id string did not match any known preset.
    UnknownPreset(String),
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CoreError::InvalidTransition { from, action } => {
                write!(f, "cannot {action} while disc is {from}")
            }
            CoreError::WriteOnceMedia => {
                write!(f, "write-once media cannot be erased")
            }
            CoreError::CapacityMismatch(msg)
            | CoreError::InvalidCapacity(msg)
            | CoreError::UnknownMedia(msg)
            | CoreError::UnknownPreset(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for CoreError {}

/// Media family: compact disc or DVD.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaFamily {
    Cd,
    Dvd,
}

impl fmt::Display for MediaFamily {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MediaFamily::Cd => write!(f, "CD"),
            MediaFamily::Dvd => write!(f, "DVD"),
        }
    }
}

/// A kind of blank optical media VirtualBurn can model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaType {
    CdR,
    CdRw,
    DvdR,
    DvdPlusR,
    DvdRw,
    DvdPlusRw,
}

impl MediaType {
    /// All media types, in display order.
    pub fn all() -> &'static [MediaType] {
        &[
            MediaType::CdR,
            MediaType::CdRw,
            MediaType::DvdR,
            MediaType::DvdPlusR,
            MediaType::DvdRw,
            MediaType::DvdPlusRw,
        ]
    }

    /// Stable machine-readable id, e.g. `"dvd+r"`.
    pub fn id(self) -> &'static str {
        match self {
            MediaType::CdR => "cd-r",
            MediaType::CdRw => "cd-rw",
            MediaType::DvdR => "dvd-r",
            MediaType::DvdPlusR => "dvd+r",
            MediaType::DvdRw => "dvd-rw",
            MediaType::DvdPlusRw => "dvd+rw",
        }
    }

    /// Human-readable label, e.g. `"DVD+R"`.
    pub fn label(self) -> &'static str {
        match self {
            MediaType::CdR => "CD-R",
            MediaType::CdRw => "CD-RW",
            MediaType::DvdR => "DVD-R",
            MediaType::DvdPlusR => "DVD+R",
            MediaType::DvdRw => "DVD-RW",
            MediaType::DvdPlusRw => "DVD+RW",
        }
    }

    /// Parse a media id produced by [`MediaType::id`]. Case-insensitive;
    /// surrounding whitespace is ignored.
    pub fn from_id(id: &str) -> Option<MediaType> {
        let normalized = id.trim().to_ascii_lowercase();
        MediaType::all()
            .iter()
            .copied()
            .find(|media| media.id() == normalized)
    }

    /// True for rewritable media (CD-RW, DVD-RW, DVD+RW) that can be erased.
    pub fn is_rewritable(self) -> bool {
        matches!(
            self,
            MediaType::CdRw | MediaType::DvdRw | MediaType::DvdPlusRw
        )
    }

    /// True for write-once media (CD-R, DVD-R, DVD+R).
    pub fn is_write_once(self) -> bool {
        !self.is_rewritable()
    }

    /// MMC profile code for this media type, as reported by GET
    /// CONFIGURATION / READ DISC INFORMATION style responses.
    ///
    /// Note the easily swapped pair: DVD+RW is `0x001A` and DVD+R is
    /// `0x001B`. DVD-RW uses `0x0014`, the sequential-recording profile
    /// (as opposed to the restricted-overwrite profile `0x0013`), matching
    /// VirtualBurn's sequential single-track model.
    pub fn profile_code(self) -> u16 {
        match self {
            MediaType::CdR => 0x0009,
            MediaType::CdRw => 0x000A,
            MediaType::DvdR => 0x0011,
            MediaType::DvdRw => 0x0014,
            MediaType::DvdPlusRw => 0x001A,
            MediaType::DvdPlusR => 0x001B,
        }
    }

    /// MMC-flavoured properties of this media type; see [`MediaProperties`].
    pub fn properties(self) -> MediaProperties {
        MediaProperties {
            profile_code: self.profile_code(),
            erasable: self.is_rewritable(),
            // DVD+RW is the odd one out: real drives require it to be
            // formatted (background formatting / FORMAT UNIT) before use,
            // because it is a random-access rewritable format rather than
            // a sequential-write one. Every other supported type can be
            // written sequentially from blank in VirtualBurn's model, so
            // no format step is required for them.
            format_required: matches!(self, MediaType::DvdPlusRw),
        }
    }

    /// Which family this media belongs to.
    pub fn family(self) -> MediaFamily {
        match self {
            MediaType::CdR | MediaType::CdRw => MediaFamily::Cd,
            MediaType::DvdR | MediaType::DvdPlusR | MediaType::DvdRw | MediaType::DvdPlusRw => {
                MediaFamily::Dvd
            }
        }
    }

    /// Capacity presets that apply to this media type.
    pub fn presets(self) -> &'static [CapacityPreset] {
        match self {
            MediaType::CdR | MediaType::CdRw => &CD_PRESETS,
            // DVD-R and DVD-RW share the "minus" single-layer capacity;
            // DVD+R and DVD+RW share the slightly smaller "plus" capacity.
            MediaType::DvdR | MediaType::DvdRw => &DVD_MINUS_PRESETS,
            MediaType::DvdPlusR | MediaType::DvdPlusRw => &DVD_PLUS_PRESETS,
        }
    }

    /// The preset a UI should select by default for this media type:
    /// 700 MB for CD, the single-layer preset for DVD.
    pub fn default_preset(self) -> &'static CapacityPreset {
        match self.family() {
            MediaFamily::Cd => &CD_PRESETS[1],
            MediaFamily::Dvd => &self.presets()[0],
        }
    }
}

impl fmt::Display for MediaType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.label())
    }
}

/// MMC-flavoured properties of a [`MediaType`], for the Phase 3 emulator
/// to report to host software.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MediaProperties {
    /// MMC profile code; see [`MediaType::profile_code`].
    pub profile_code: u16,
    /// True if the media can be erased (the rewritable types).
    pub erasable: bool,
    /// True if the media must be formatted before it can be written.
    /// Only DVD+RW: it is a random-access rewritable format that real
    /// drives background-format first, while the other supported types
    /// are written sequentially from blank with no format step.
    pub format_required: bool,
}

/// A standard blank-disc capacity.
///
/// Sector counts are user-data sectors of [`SECTOR_SIZE`] bytes:
///
/// * CD: capacity is quoted in minutes of audio; one minute is
///   60 seconds * 75 sectors/second = 4,500 sectors. A 74-minute
///   ("650 MB") blank therefore holds 74 * 4,500 = 333,000 sectors and an
///   80-minute ("700 MB") blank holds 80 * 4,500 = 360,000 sectors.
/// * DVD single layer: the standard user capacities are 2,298,496 sectors
///   for DVD-R/DVD-RW and 2,295,104 sectors for DVD+R/DVD+RW (the "plus"
///   format reserves slightly more space). These are the figures real
///   drives report for blank single-layer media.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapacityPreset {
    /// Stable machine-readable id, e.g. `"cd-700"`.
    pub id: &'static str,
    /// Human-readable label, e.g. `"CD 700 MB (80 min)"`.
    pub label: &'static str,
    /// Capacity in 2048-byte sectors.
    pub sectors: u64,
}

impl CapacityPreset {
    /// Capacity in bytes.
    pub fn bytes(&self) -> u64 {
        self.sectors * SECTOR_SIZE
    }

    /// Look up any preset by id, across all families.
    pub fn from_id(id: &str) -> Option<&'static CapacityPreset> {
        ALL_PRESETS.iter().find(|preset| preset.id == id)
    }
}

static CD_PRESETS: [CapacityPreset; 2] = [
    CapacityPreset {
        id: "cd-650",
        label: "CD 650 MB (74 min)",
        sectors: 333_000,
    },
    CapacityPreset {
        id: "cd-700",
        label: "CD 700 MB (80 min)",
        sectors: 360_000,
    },
];

static DVD_MINUS_PRESETS: [CapacityPreset; 1] = [CapacityPreset {
    id: "dvd-r-sl",
    label: "DVD-R single layer (4.7 GB)",
    sectors: 2_298_496,
}];

static DVD_PLUS_PRESETS: [CapacityPreset; 1] = [CapacityPreset {
    id: "dvd+r-sl",
    label: "DVD+R single layer (4.7 GB)",
    sectors: 2_295_104,
}];

static ALL_PRESETS: [CapacityPreset; 4] = [
    CD_PRESETS[0],
    CD_PRESETS[1],
    DVD_MINUS_PRESETS[0],
    DVD_PLUS_PRESETS[0],
];

/// Every capacity preset VirtualBurn knows, across all families.
pub fn all_presets() -> &'static [CapacityPreset] {
    &ALL_PRESETS
}

/// A concrete blank disc: a media type plus a capacity in sectors.
///
/// Fields are private so every value is built through a validating
/// constructor ([`MediaDefinition::from_preset`] or
/// [`MediaDefinition::custom`]); downstream extent arithmetic relies on
/// capacities being within the documented family bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaDefinition {
    media_type: MediaType,
    capacity_sectors: u64,
}

impl MediaDefinition {
    /// Build from a named preset, validating that the preset belongs to the
    /// media type (e.g. a DVD preset cannot be paired with CD-R).
    pub fn from_preset(media_type: MediaType, preset_id: &str) -> Result<Self, CoreError> {
        let preset = CapacityPreset::from_id(preset_id).ok_or_else(|| {
            CoreError::UnknownPreset(format!(
                "unknown capacity preset '{preset_id}' (known presets: {})",
                ALL_PRESETS
                    .iter()
                    .map(|p| p.id)
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        })?;
        if !media_type.presets().iter().any(|p| p.id == preset.id) {
            return Err(CoreError::CapacityMismatch(format!(
                "preset '{}' ({}) does not apply to {} media",
                preset.id,
                preset.label,
                media_type.label()
            )));
        }
        Ok(MediaDefinition {
            media_type,
            capacity_sectors: preset.sectors,
        })
    }

    /// Build with a custom capacity, validating it is non-zero and within
    /// sane bounds for the media family (see [`MAX_CD_SECTORS`] and
    /// [`MAX_DVD_SECTORS`]).
    pub fn custom(media_type: MediaType, capacity_sectors: u64) -> Result<Self, CoreError> {
        if capacity_sectors == 0 {
            return Err(CoreError::InvalidCapacity(
                "capacity must be at least 1 sector".to_string(),
            ));
        }
        let max = match media_type.family() {
            MediaFamily::Cd => MAX_CD_SECTORS,
            MediaFamily::Dvd => MAX_DVD_SECTORS,
        };
        if capacity_sectors > max {
            return Err(CoreError::InvalidCapacity(format!(
                "capacity of {capacity_sectors} sectors exceeds the maximum of {max} sectors for {} media",
                media_type.family()
            )));
        }
        Ok(MediaDefinition {
            media_type,
            capacity_sectors,
        })
    }

    /// The media type of this disc.
    pub fn media_type(&self) -> MediaType {
        self.media_type
    }

    /// Capacity in 2048-byte sectors.
    pub fn capacity_sectors(&self) -> u64 {
        self.capacity_sectors
    }

    /// Capacity in bytes.
    pub fn capacity_bytes(&self) -> u64 {
        self.capacity_sectors * SECTOR_SIZE
    }

    /// True if this disc can be erased and rewritten.
    pub fn is_rewritable(&self) -> bool {
        self.media_type.is_rewritable()
    }
}

/// Lifecycle state of a disc in a (future) virtual drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiscState {
    /// No disc inserted.
    NoMedia,
    /// Blank disc inserted, nothing written yet.
    Blank,
    /// Writing has begun; the disc is not finalized.
    Writing,
    /// Session closed but disc left open (MMC "appendable"): the written
    /// session is complete and readable, the disc is not finalized, and
    /// a later session could still be appended. Multisession appending
    /// itself is Phase 6, so writing cannot resume from here yet.
    Appendable,
    /// Finalized: write-protected, readable as a finished disc.
    Finalized,
    /// Disc ejected (still known to the session until removed).
    Ejected,
}

impl fmt::Display for DiscState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            DiscState::NoMedia => "no media",
            DiscState::Blank => "blank",
            DiscState::Writing => "writing",
            DiscState::Appendable => "appendable",
            DiscState::Finalized => "finalized",
            DiscState::Ejected => "ejected",
        };
        write!(f, "{text}")
    }
}

/// State machine for one disc slot.
///
/// Legal transitions:
///
/// ```text
/// NoMedia --insert--> Blank --begin_write--> Writing --close_session--> Appendable
///    ^                  |  \                    |  \                         |  \
///    |                  |   \--finalize---------+---\--finalize--------------+   \
///    |                  |                        v    v                       v    v
///    |                  +--------------------> Finalized <-------------------------+
///    |                  |                        |
///    +-----remove---- Ejected <---------------- eject (Blank/Writing/Appendable/Finalized)
/// Blank/Writing/Appendable/Finalized --erase (rewritable only)--> Blank
/// ```
///
/// `begin_write` is only legal from `Blank`/`Writing`: an `Appendable`
/// disc rejects further writing until multisession support lands in
/// Phase 6, though it can still be finalized, ejected, or erased.
#[derive(Debug, Clone)]
pub struct DiscSession {
    media: Option<MediaDefinition>,
    state: DiscState,
}

impl Default for DiscSession {
    fn default() -> Self {
        Self::new()
    }
}

impl DiscSession {
    /// An empty drive slot.
    pub fn new() -> Self {
        DiscSession {
            media: None,
            state: DiscState::NoMedia,
        }
    }

    pub fn state(&self) -> DiscState {
        self.state
    }

    pub fn media(&self) -> Option<&MediaDefinition> {
        self.media.as_ref()
    }

    fn invalid(&self, action: &'static str) -> CoreError {
        CoreError::InvalidTransition {
            from: self.state,
            action,
        }
    }

    /// Insert a blank disc. Only legal from `NoMedia` or `Ejected`
    /// (inserting over an ejected disc replaces it).
    pub fn insert(&mut self, media: MediaDefinition) -> Result<(), CoreError> {
        match self.state {
            DiscState::NoMedia | DiscState::Ejected => {
                self.media = Some(media);
                self.state = DiscState::Blank;
                Ok(())
            }
            _ => Err(self.invalid("insert media")),
        }
    }

    /// Begin (or continue) writing. `Blank -> Writing`; calling it again
    /// while already `Writing` is a no-op success so writers can call it
    /// before every write batch. `Appendable` rejects: appending another
    /// session is multisession, which is Phase 6.
    pub fn begin_write(&mut self) -> Result<(), CoreError> {
        match self.state {
            DiscState::Blank | DiscState::Writing => {
                self.state = DiscState::Writing;
                Ok(())
            }
            _ => Err(self.invalid("begin writing")),
        }
    }

    /// Close the current session without finalizing the disc:
    /// `Writing -> Appendable`. Only legal while writing; a blank disc
    /// has no session to close.
    pub fn close_session(&mut self) -> Result<(), CoreError> {
        match self.state {
            DiscState::Writing => {
                self.state = DiscState::Appendable;
                Ok(())
            }
            _ => Err(self.invalid("close session")),
        }
    }

    /// Finalize the disc from `Blank`, `Writing`, or `Appendable`.
    /// A finalized disc is write-protected; rewritable media can still
    /// be erased afterwards.
    pub fn finalize(&mut self) -> Result<(), CoreError> {
        match self.state {
            DiscState::Blank | DiscState::Writing | DiscState::Appendable => {
                self.state = DiscState::Finalized;
                Ok(())
            }
            _ => Err(self.invalid("finalize")),
        }
    }

    /// Eject the disc from `Blank`, `Writing`, `Appendable`, or
    /// `Finalized`.
    pub fn eject(&mut self) -> Result<(), CoreError> {
        match self.state {
            DiscState::Blank
            | DiscState::Writing
            | DiscState::Appendable
            | DiscState::Finalized => {
                self.state = DiscState::Ejected;
                Ok(())
            }
            _ => Err(self.invalid("eject")),
        }
    }

    /// Erase a rewritable disc back to `Blank`, from `Blank`, `Writing`,
    /// `Appendable`, or `Finalized`. Write-once media always errors with
    /// [`CoreError::WriteOnceMedia`].
    pub fn erase(&mut self) -> Result<(), CoreError> {
        match self.state {
            DiscState::Blank
            | DiscState::Writing
            | DiscState::Appendable
            | DiscState::Finalized => {
                let media = self.media.expect("media present in non-empty states");
                if media.media_type.is_write_once() {
                    return Err(CoreError::WriteOnceMedia);
                }
                self.state = DiscState::Blank;
                Ok(())
            }
            _ => Err(self.invalid("erase")),
        }
    }

    /// Remove an ejected disc, returning the slot to `NoMedia`.
    pub fn remove(&mut self) -> Result<(), CoreError> {
        match self.state {
            DiscState::Ejected => {
                self.media = None;
                self.state = DiscState::NoMedia;
                Ok(())
            }
            _ => Err(self.invalid("remove media")),
        }
    }
}

/// Format a byte count with binary units and one decimal place,
/// e.g. `format_bytes(737_280_000) == "703.1 MiB"`.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_capacities_are_exact() {
        // CD: minutes * 60 s * 75 sectors/s.
        assert_eq!(
            CapacityPreset::from_id("cd-650").unwrap().sectors,
            74 * 60 * 75
        );
        assert_eq!(CapacityPreset::from_id("cd-650").unwrap().sectors, 333_000);
        assert_eq!(
            CapacityPreset::from_id("cd-700").unwrap().sectors,
            80 * 60 * 75
        );
        assert_eq!(CapacityPreset::from_id("cd-700").unwrap().sectors, 360_000);
        // DVD single-layer standard user capacities.
        assert_eq!(
            CapacityPreset::from_id("dvd-r-sl").unwrap().sectors,
            2_298_496
        );
        assert_eq!(
            CapacityPreset::from_id("dvd+r-sl").unwrap().sectors,
            2_295_104
        );
        assert_eq!(
            CapacityPreset::from_id("cd-700").unwrap().bytes(),
            360_000 * 2048
        );
        assert!(CapacityPreset::from_id("bluray").is_none());
    }

    #[test]
    fn media_ids_labels_and_rewritable_distinction() {
        let expected = [
            (MediaType::CdR, "cd-r", "CD-R", false),
            (MediaType::CdRw, "cd-rw", "CD-RW", true),
            (MediaType::DvdR, "dvd-r", "DVD-R", false),
            (MediaType::DvdPlusR, "dvd+r", "DVD+R", false),
            (MediaType::DvdRw, "dvd-rw", "DVD-RW", true),
            (MediaType::DvdPlusRw, "dvd+rw", "DVD+RW", true),
        ];
        assert_eq!(MediaType::all().len(), expected.len());
        for (media, id, label, rewritable) in expected {
            assert_eq!(media.id(), id);
            assert_eq!(media.label(), label);
            assert_eq!(MediaType::from_id(id), Some(media));
            assert_eq!(media.is_rewritable(), rewritable);
            assert_eq!(media.is_write_once(), !rewritable);
        }
        assert_eq!(MediaType::from_id(" DVD+R "), Some(MediaType::DvdPlusR));
        assert_eq!(MediaType::from_id("bd-r"), None);
        assert_eq!(MediaType::CdR.family(), MediaFamily::Cd);
        assert_eq!(MediaType::DvdPlusRw.family(), MediaFamily::Dvd);
    }

    #[test]
    fn presets_apply_to_the_right_media() {
        let cd_ids: Vec<&str> = MediaType::CdR.presets().iter().map(|p| p.id).collect();
        assert_eq!(cd_ids, ["cd-650", "cd-700"]);
        assert_eq!(MediaType::CdRw.presets()[0].id, "cd-650");
        assert_eq!(MediaType::DvdR.presets()[0].id, "dvd-r-sl");
        assert_eq!(MediaType::DvdRw.presets()[0].id, "dvd-r-sl");
        assert_eq!(MediaType::DvdPlusR.presets()[0].id, "dvd+r-sl");
        assert_eq!(MediaType::DvdPlusRw.presets()[0].id, "dvd+r-sl");
        assert_eq!(MediaType::CdR.default_preset().id, "cd-700");
        assert_eq!(MediaType::DvdPlusR.default_preset().id, "dvd+r-sl");
    }

    #[test]
    fn from_preset_validates_family() {
        let def = MediaDefinition::from_preset(MediaType::CdR, "cd-700").unwrap();
        assert_eq!(def.capacity_sectors, 360_000);
        assert_eq!(def.capacity_bytes(), 360_000 * SECTOR_SIZE);

        // DVD preset on CD media, CD preset on DVD media, plus/minus mixups.
        for (media, preset) in [
            (MediaType::CdR, "dvd-r-sl"),
            (MediaType::DvdR, "cd-700"),
            (MediaType::DvdPlusR, "dvd-r-sl"),
            (MediaType::DvdRw, "dvd+r-sl"),
        ] {
            assert!(
                matches!(
                    MediaDefinition::from_preset(media, preset),
                    Err(CoreError::CapacityMismatch(_))
                ),
                "{media} + {preset} should mismatch"
            );
        }
        assert!(matches!(
            MediaDefinition::from_preset(MediaType::CdR, "nope"),
            Err(CoreError::UnknownPreset(_))
        ));
    }

    #[test]
    fn custom_capacity_bounds() {
        assert!(MediaDefinition::custom(MediaType::CdR, 1).is_ok());
        assert!(MediaDefinition::custom(MediaType::CdR, MAX_CD_SECTORS).is_ok());
        assert!(matches!(
            MediaDefinition::custom(MediaType::CdR, 0),
            Err(CoreError::InvalidCapacity(_))
        ));
        assert!(matches!(
            MediaDefinition::custom(MediaType::CdR, MAX_CD_SECTORS + 1),
            Err(CoreError::InvalidCapacity(_))
        ));
        assert!(MediaDefinition::custom(MediaType::DvdR, MAX_DVD_SECTORS).is_ok());
        assert!(matches!(
            MediaDefinition::custom(MediaType::DvdR, MAX_DVD_SECTORS + 1),
            Err(CoreError::InvalidCapacity(_))
        ));
    }

    fn cd_rw() -> MediaDefinition {
        MediaDefinition::from_preset(MediaType::CdRw, "cd-700").unwrap()
    }

    #[test]
    fn session_happy_path() {
        let mut session = DiscSession::new();
        assert_eq!(session.state(), DiscState::NoMedia);
        assert!(session.media().is_none());

        session.insert(cd_rw()).unwrap();
        assert_eq!(session.state(), DiscState::Blank);
        assert_eq!(session.media().unwrap().media_type, MediaType::CdRw);

        session.begin_write().unwrap();
        assert_eq!(session.state(), DiscState::Writing);
        session.begin_write().unwrap(); // continuing to write is fine

        session.finalize().unwrap();
        assert_eq!(session.state(), DiscState::Finalized);

        session.eject().unwrap();
        assert_eq!(session.state(), DiscState::Ejected);

        session.remove().unwrap();
        assert_eq!(session.state(), DiscState::NoMedia);
        assert!(session.media().is_none());
    }

    #[test]
    fn session_insert_over_ejected_and_finalize_blank() {
        let mut session = DiscSession::new();
        session.insert(cd_rw()).unwrap();
        session.finalize().unwrap(); // finalizing a blank disc is allowed
        session.eject().unwrap();
        // Inserting a fresh disc over an ejected one replaces it.
        session
            .insert(MediaDefinition::from_preset(MediaType::CdR, "cd-650").unwrap())
            .unwrap();
        assert_eq!(session.state(), DiscState::Blank);
        assert_eq!(session.media().unwrap().capacity_sectors, 333_000);
    }

    #[test]
    fn session_invalid_transitions() {
        let mut session = DiscSession::new();
        for result in [
            session.begin_write(),
            session.finalize(),
            session.eject(),
            session.erase(),
            session.remove(),
        ] {
            assert!(matches!(result, Err(CoreError::InvalidTransition { .. })));
        }
        assert_eq!(session.state(), DiscState::NoMedia);

        session.insert(cd_rw()).unwrap();
        assert!(matches!(
            session.insert(cd_rw()),
            Err(CoreError::InvalidTransition { .. })
        ));
        assert!(matches!(
            session.remove(),
            Err(CoreError::InvalidTransition { .. })
        ));

        session.begin_write().unwrap();
        session.finalize().unwrap();
        assert!(matches!(
            session.begin_write(),
            Err(CoreError::InvalidTransition { .. })
        ));
        assert!(matches!(
            session.finalize(),
            Err(CoreError::InvalidTransition { .. })
        ));

        session.eject().unwrap();
        assert!(matches!(
            session.eject(),
            Err(CoreError::InvalidTransition { .. })
        ));
        assert!(matches!(
            session.erase(),
            Err(CoreError::InvalidTransition { .. })
        ));
    }

    #[test]
    fn erase_rules_rewritable_vs_write_once() {
        // Rewritable: erase works from Writing and Finalized.
        let mut session = DiscSession::new();
        session.insert(cd_rw()).unwrap();
        session.begin_write().unwrap();
        session.erase().unwrap();
        assert_eq!(session.state(), DiscState::Blank);
        session.begin_write().unwrap();
        session.finalize().unwrap();
        session.erase().unwrap();
        assert_eq!(session.state(), DiscState::Blank);

        // Write-once: erase always errors and leaves state untouched.
        let mut session = DiscSession::new();
        session
            .insert(MediaDefinition::from_preset(MediaType::DvdR, "dvd-r-sl").unwrap())
            .unwrap();
        assert_eq!(session.erase(), Err(CoreError::WriteOnceMedia));
        session.begin_write().unwrap();
        session.finalize().unwrap();
        assert_eq!(session.erase(), Err(CoreError::WriteOnceMedia));
        assert_eq!(session.state(), DiscState::Finalized);
    }

    #[test]
    fn profile_codes_and_properties() {
        let expected = [
            (MediaType::CdR, 0x0009, false, false),
            (MediaType::CdRw, 0x000A, true, false),
            (MediaType::DvdR, 0x0011, false, false),
            // DVD-RW sequential recording, not restricted overwrite.
            (MediaType::DvdRw, 0x0014, true, false),
            // The easily swapped pair: +RW is 001A, +R is 001B.
            (MediaType::DvdPlusRw, 0x001A, true, true),
            (MediaType::DvdPlusR, 0x001B, false, false),
        ];
        for (media, code, erasable, format_required) in expected {
            assert_eq!(media.profile_code(), code, "{media}");
            let properties = media.properties();
            assert_eq!(properties.profile_code, code, "{media}");
            assert_eq!(properties.erasable, erasable, "{media}");
            assert_eq!(properties.erasable, media.is_rewritable(), "{media}");
            assert_eq!(properties.format_required, format_required, "{media}");
        }
    }

    #[test]
    fn appendable_session_transitions() {
        assert_eq!(DiscState::Appendable.to_string(), "appendable");

        // close_session is Writing-only: Blank has no session to close.
        let mut session = DiscSession::new();
        assert!(matches!(
            session.close_session(),
            Err(CoreError::InvalidTransition { .. })
        ));
        session.insert(cd_rw()).unwrap();
        assert!(matches!(
            session.close_session(),
            Err(CoreError::InvalidTransition {
                from: DiscState::Blank,
                ..
            })
        ));
        assert_eq!(session.state(), DiscState::Blank);

        session.begin_write().unwrap();
        session.close_session().unwrap();
        assert_eq!(session.state(), DiscState::Appendable);
        // Closing again, and resuming writing (multisession, Phase 6),
        // are both rejected and leave the state untouched.
        assert!(matches!(
            session.close_session(),
            Err(CoreError::InvalidTransition { .. })
        ));
        assert!(matches!(
            session.begin_write(),
            Err(CoreError::InvalidTransition {
                from: DiscState::Appendable,
                ..
            })
        ));
        assert_eq!(session.state(), DiscState::Appendable);

        // Finalize is legal from Appendable.
        session.finalize().unwrap();
        assert_eq!(session.state(), DiscState::Finalized);

        // Eject is legal from Appendable.
        let mut session = DiscSession::new();
        session.insert(cd_rw()).unwrap();
        session.begin_write().unwrap();
        session.close_session().unwrap();
        session.eject().unwrap();
        assert_eq!(session.state(), DiscState::Ejected);

        // Erase is legal from Appendable on rewritable media, and still
        // rejected on write-once media.
        let mut session = DiscSession::new();
        session.insert(cd_rw()).unwrap();
        session.begin_write().unwrap();
        session.close_session().unwrap();
        session.erase().unwrap();
        assert_eq!(session.state(), DiscState::Blank);

        let mut session = DiscSession::new();
        session
            .insert(MediaDefinition::from_preset(MediaType::DvdR, "dvd-r-sl").unwrap())
            .unwrap();
        session.begin_write().unwrap();
        session.close_session().unwrap();
        assert_eq!(session.erase(), Err(CoreError::WriteOnceMedia));
        assert_eq!(session.state(), DiscState::Appendable);
    }

    #[test]
    fn format_bytes_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_bytes(360_000 * 2048), "703.1 MiB");
        assert_eq!(format_bytes(2_298_496 * 2048), "4.4 GiB");
    }
}
