//! ISO 9660 + Joliet disc image writer for VirtualBurn Phase 1.
//!
//! This crate turns a list of files/directories into a mountable `.iso`
//! image with two directory trees:
//!
//! * a strict ISO 9660 primary volume descriptor with 8.3-mangled names, and
//! * a Joliet supplementary volume descriptor (UCS-2BE names up to 64 code
//!   units, escape sequence `%/E`) so long and non-ASCII names survive on
//!   Windows and other Joliet-aware systems.
//!
//! Layout (2048-byte sectors): 0-15 zero system area, 16 primary volume
//! descriptor, 17 Joliet supplementary volume descriptor, 18 volume
//! descriptor terminator, then ISO/Joliet path tables (little- and
//! big-endian each), then ISO directory extents, Joliet directory extents,
//! then file data extents, each sector-aligned.
//!
//! Deferred, deliberately not faked:
//!
//! * **UDF** — not written at all. A future phase may add a UDF bridge;
//!   until then images are ISO 9660 + Joliet only.
//! * **Multi-extent files** — a single file larger than `u32::MAX` bytes
//!   (4 GiB - 1) is rejected with [`IsoError::FileTooLarge`], because ISO
//!   9660 directory records store data length in 32 bits.
//! * Rock Ridge, multi-session, boot images (El Torito), and audio tracks.
//!
//! [`estimate`] and [`create_iso`] share one planning function, so the
//! numbers an estimate reports are exactly what creation writes.
//! `estimate` returns `Ok` with `fits: false` when the image exceeds the
//! media capacity (so a UI can draw a capacity meter); `create_iso`
//! refuses with [`IsoError::CapacityExceeded`] in that case.

use std::collections::HashSet;
use std::fmt;
use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use virtualburn_core::{MediaDefinition, SECTOR_SIZE};

const SECTOR: usize = SECTOR_SIZE as usize;
/// Streaming copy chunk size; file data is never held whole in RAM.
const COPY_CHUNK: usize = 64 * 1024;
/// Fixed date used for directories and as a fallback when a source file
/// has no usable modification time: 2024-01-01 00:00:00 UTC.
const FALLBACK_DATE: DateTime = DateTime {
    year: 2024,
    month: 1,
    day: 1,
    hour: 0,
    minute: 0,
    second: 0,
};

/// One item to place on the disc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IsoEntry {
    /// A file copied from `source_path` to `disc_path` inside the image.
    File {
        source_path: PathBuf,
        disc_path: String,
    },
    /// An explicit directory at `disc_path`. Parent directories of any
    /// entry are created implicitly; explicit directory entries merge with
    /// implicit parents, which is how empty directories are preserved.
    Directory { disc_path: String },
}

impl IsoEntry {
    pub fn file(source_path: impl Into<PathBuf>, disc_path: impl Into<String>) -> Self {
        IsoEntry::File {
            source_path: source_path.into(),
            disc_path: disc_path.into(),
        }
    }

    pub fn directory(disc_path: impl Into<String>) -> Self {
        IsoEntry::Directory {
            disc_path: disc_path.into(),
        }
    }

    pub fn disc_path(&self) -> &str {
        match self {
            IsoEntry::File { disc_path, .. } => disc_path,
            IsoEntry::Directory { disc_path } => disc_path,
        }
    }
}

/// Options controlling image creation.
#[derive(Debug, Clone)]
pub struct IsoOptions {
    /// Volume label. Sanitized per tree: uppercased d-characters truncated
    /// to 32 bytes in the primary descriptor, UCS-2BE truncated to 16
    /// characters in the Joliet descriptor. Must be non-empty.
    pub volume_label: String,
    /// Target media; its capacity is enforced by [`create_iso`].
    pub media: MediaDefinition,
}

/// Size accounting for a planned (or written) image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IsoEstimate {
    /// Total image size in sectors.
    pub total_sectors: u64,
    /// Total image size in bytes (`total_sectors * 2048`).
    pub total_bytes: u64,
    /// Sum of source file sizes in bytes.
    pub file_bytes: u64,
    /// Sectors not holding file data: system area, volume descriptors,
    /// path tables, directory extents, and per-file sector padding.
    /// (`total_sectors` minus the sectors allocated to file extents;
    /// empty files allocate one zero sector so their extent always points
    /// inside the image.)
    pub overhead_sectors: u64,
    /// Target media capacity in sectors.
    pub capacity_sectors: u64,
    /// Target media capacity in bytes.
    pub capacity_bytes: u64,
    /// Whether the image fits on the target media.
    pub fits: bool,
    /// Bytes by which the image exceeds capacity (0 when it fits).
    pub over_by_bytes: u64,
}

/// Progress report passed to the `create_iso` callback.
///
/// Counts are real: bytes/sectors actually written to the output file so
/// far (including filesystem overhead sectors), reaching exactly
/// `total_bytes`/`total_sectors` in the final call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsoProgress {
    pub bytes_written: u64,
    pub total_bytes: u64,
    pub sectors_written: u64,
    pub total_sectors: u64,
    /// Disc path of the file currently being copied, if any.
    pub current_file: Option<String>,
}

/// Errors produced by the ISO engine.
#[derive(Debug)]
pub enum IsoError {
    /// Underlying I/O failure.
    Io(io::Error),
    /// The planned image does not fit on the target media.
    CapacityExceeded {
        needed_sectors: u64,
        capacity_sectors: u64,
    },
    /// A single file exceeds the ISO 9660 32-bit data-length limit.
    FileTooLarge { path: PathBuf, size: u64 },
    /// A disc path is absolute, contains `..`/empty components, etc.
    InvalidDiscPath(String),
    /// Two entries claim the same disc path, or a file/dir conflict.
    DuplicatePath(String),
    /// A source file does not exist (or is not a regular file).
    SourceNotFound(PathBuf),
    /// No entries were supplied.
    EmptyEntries,
    /// The volume label is empty after trimming.
    InvalidVolumeLabel(String),
    /// A source file changed size while it was being copied.
    SourceChanged { path: PathBuf },
    /// The output path would overwrite one of the source files.
    OutputOverwritesSource(PathBuf),
    /// More directories than the 16-bit path-table parent index can hold.
    TooManyDirectories { count: usize },
}

impl fmt::Display for IsoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IsoError::Io(err) => write!(f, "I/O error: {err}"),
            IsoError::CapacityExceeded {
                needed_sectors,
                capacity_sectors,
            } => write!(
                f,
                "image needs {needed_sectors} sectors but media capacity is {capacity_sectors} sectors"
            ),
            IsoError::FileTooLarge { path, size } => write!(
                f,
                "file '{}' is {size} bytes, exceeding the ISO 9660 single-extent limit of {} bytes",
                path.display(),
                u32::MAX
            ),
            IsoError::InvalidDiscPath(msg) => write!(f, "invalid disc path: {msg}"),
            IsoError::DuplicatePath(path) => {
                write!(f, "duplicate or conflicting disc path: '{path}'")
            }
            IsoError::SourceNotFound(path) => {
                write!(f, "source file not found: '{}'", path.display())
            }
            IsoError::EmptyEntries => write!(f, "no entries supplied for the disc image"),
            IsoError::InvalidVolumeLabel(msg) => write!(f, "invalid volume label: {msg}"),
            IsoError::SourceChanged { path } => write!(
                f,
                "source file changed size while copying: '{}'",
                path.display()
            ),
            IsoError::OutputOverwritesSource(path) => write!(
                f,
                "output path '{}' is also a source file",
                path.display()
            ),
            IsoError::TooManyDirectories { count } => write!(
                f,
                "too many directories ({count}): ISO 9660 path tables hold at most {}",
                u16::MAX
            ),
        }
    }
}

impl std::error::Error for IsoError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            IsoError::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for IsoError {
    fn from(err: io::Error) -> Self {
        IsoError::Io(err)
    }
}

/// Plan an image and report its size without writing anything.
///
/// Returns `Ok` even when the image exceeds the media capacity; check
/// [`IsoEstimate::fits`] / [`IsoEstimate::over_by_bytes`]. Other problems
/// (missing sources, duplicate paths, oversized files, ...) are errors.
pub fn estimate(entries: &[IsoEntry], options: &IsoOptions) -> Result<IsoEstimate, IsoError> {
    Ok(plan(entries, options)?.estimate)
}

/// Write an ISO image atomically: data goes to a temporary file in the
/// destination directory, is flushed and synced, then renamed over
/// `output`. On any failure the temporary file is deleted and a
/// pre-existing `output` is left untouched.
///
/// Fails with [`IsoError::CapacityExceeded`] (writing nothing) when the
/// image does not fit on `options.media`.
pub fn create_iso(
    entries: &[IsoEntry],
    options: &IsoOptions,
    output: &Path,
    progress: &mut dyn FnMut(IsoProgress),
) -> Result<IsoEstimate, IsoError> {
    let plan = plan(entries, options)?;
    if !plan.estimate.fits {
        return Err(IsoError::CapacityExceeded {
            needed_sectors: plan.estimate.total_sectors,
            capacity_sectors: plan.estimate.capacity_sectors,
        });
    }
    reject_output_overwriting_source(&plan, output)?;
    if output.is_dir() {
        return Err(IsoError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("output path '{}' is a directory", output.display()),
        )));
    }
    let parent = match output.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    if !parent.is_dir() {
        return Err(IsoError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("output directory '{}' does not exist", parent.display()),
        )));
    }

    let (temp_path, temp_file) = create_temp_file(&parent, output)?;
    let result = write_image(&plan, temp_file, progress);
    match result {
        Ok(()) => {
            // std::fs::rename replaces an existing destination file on
            // both Unix and Windows (MoveFileExW with
            // MOVEFILE_REPLACE_EXISTING), so no pre-delete is needed; the
            // old output survives until the new image is complete.
            match std::fs::rename(&temp_path, output) {
                Ok(()) => Ok(plan.estimate),
                Err(err) => {
                    let _ = std::fs::remove_file(&temp_path);
                    Err(IsoError::Io(err))
                }
            }
        }
        Err(err) => {
            let _ = std::fs::remove_file(&temp_path);
            Err(err)
        }
    }
}

fn create_temp_file(parent: &Path, output: &Path) -> Result<(PathBuf, File), IsoError> {
    let base = output
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "virtualburn".to_string());
    let pid = std::process::id();
    for attempt in 0..100u32 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let candidate = parent.join(format!(".{base}.virtualburn-tmp-{pid}-{nanos}-{attempt}"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(IsoError::Io(err)),
        }
    }
    Err(IsoError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create a unique temporary file next to the output",
    )))
}

fn reject_output_overwriting_source(plan: &Plan, output: &Path) -> Result<(), IsoError> {
    // Canonicalize the output itself when it exists (resolves symlinks and
    // the on-disk casing); otherwise canonicalize its parent.
    let output_abs = std::fs::canonicalize(output).unwrap_or_else(|_| absolute_normalized(output));
    for node in &plan.nodes {
        if let Some(source) = &node.source_path {
            let source_abs =
                std::fs::canonicalize(source).unwrap_or_else(|_| absolute_normalized(source));
            if paths_refer_to_same_file(&source_abs, &output_abs) {
                return Err(IsoError::OutputOverwritesSource(output.to_path_buf()));
            }
        }
    }
    Ok(())
}

/// Path equality that also folds case on case-insensitive filesystems
/// (Windows, default macOS), where `A.TXT` and `a.txt` are the same file.
fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(any(windows, target_os = "macos"))]
    {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        false
    }
}

/// Absolute path with `.`/`..` resolved lexically (no filesystem access),
/// canonicalizing the parent directory when it exists so symlinked
/// directories still compare equal.
fn absolute_normalized(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    if let (Some(parent), Some(name)) = (absolute.parent(), absolute.file_name()) {
        if let Ok(canonical_parent) = std::fs::canonicalize(parent) {
            return canonical_parent.join(name);
        }
    }
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

// ---------------------------------------------------------------------------
// Dates
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct DateTime {
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
}

/// Convert a `SystemTime` to a UTC civil date/time. Times before the Unix
/// epoch (or unrepresentable) fall back to [`FALLBACK_DATE`]; the year is
/// clamped to 1900..=2155, the range ISO 9660 directory records can hold.
fn datetime_from_system_time(time: SystemTime) -> DateTime {
    let secs = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs() as i64,
        Err(_) => return FALLBACK_DATE,
    };
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    DateTime {
        year: year.clamp(1900, 2155),
        month,
        day,
        hour: (secs_of_day / 3600) as u32,
        minute: ((secs_of_day % 3600) / 60) as u32,
        second: (secs_of_day % 60) as u32,
    }
}

/// Days since 1970-01-01 -> (year, month, day), Howard Hinnant's algorithm.
fn civil_from_days(days_since_epoch: i64) -> (i32, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    let year = if month <= 2 { y + 1 } else { y };
    (year as i32, month, day)
}

impl DateTime {
    /// 7-byte directory-record date (UTC, timezone offset byte 0).
    fn to_dir_record_bytes(self) -> [u8; 7] {
        [
            (self.year - 1900) as u8,
            self.month as u8,
            self.day as u8,
            self.hour as u8,
            self.minute as u8,
            self.second as u8,
            0, // offset from GMT in 15-minute intervals
        ]
    }

    /// 17-byte volume-descriptor date: ASCII `YYYYMMDDHHMMSScc` + tz byte.
    fn to_volume_descriptor_bytes(self) -> [u8; 17] {
        let text = format!(
            "{:04}{:02}{:02}{:02}{:02}{:02}00",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        );
        let mut bytes = [0u8; 17];
        bytes[..16].copy_from_slice(text.as_bytes());
        bytes[16] = 0; // GMT offset
        bytes
    }
}

// ---------------------------------------------------------------------------
// Name mangling
// ---------------------------------------------------------------------------

/// Split a file name into (base, extension). A leading dot (hidden file)
/// does not start an extension; the extension is the part after the last
/// remaining dot, if any.
fn split_extension(name: &str) -> (&str, &str) {
    let trimmed = name.strip_prefix('.').unwrap_or(name);
    match trimmed.rfind('.') {
        Some(index) => {
            let base_end = name.len() - trimmed.len() + index;
            (&name[..base_end], &name[base_end + 1..])
        }
        None => (name, ""),
    }
}

fn sanitize_iso_component(text: &str, max_len: usize) -> String {
    text.chars()
        .map(|c| {
            let upper = c.to_ascii_uppercase();
            if upper.is_ascii_alphanumeric() || upper == '_' {
                upper
            } else {
                '_'
            }
        })
        .take(max_len)
        .collect()
}

/// ISO 9660 8.3 identifier stem (without `;1`) for a name: directories get
/// up to 8 chars and no extension split; files get base <= 8, ext <= 3.
fn iso_stem(name: &str, is_dir: bool) -> String {
    if is_dir {
        let stem = sanitize_iso_component(name, 8);
        if stem.is_empty() {
            "_".to_string()
        } else {
            stem
        }
    } else {
        let (base, ext) = split_extension(name);
        // For a hidden file like ".gitignore" the base is empty after the
        // split rules above only if name is exactly ".ext"-shaped with no
        // other dot; split_extension returns the whole name as base then,
        // so strip a leading dot before sanitizing.
        let base = base.strip_prefix('.').unwrap_or(base);
        let mut base = sanitize_iso_component(base, 8);
        if base.is_empty() {
            base = "_".to_string();
        }
        let ext = sanitize_iso_component(ext, 3);
        if ext.is_empty() {
            format!("{base}.")
        } else {
            format!("{base}.{ext}")
        }
    }
}

/// Insert a `_N` collision suffix into an ISO stem, truncating the base so
/// the 8.3 limits still hold.
fn iso_stem_with_suffix(stem: &str, is_dir: bool, n: u32) -> String {
    let suffix = format!("_{n}");
    if is_dir {
        let keep = 8usize.saturating_sub(suffix.len());
        format!("{}{suffix}", &stem[..keep.min(stem.len())])
    } else {
        let (base, ext) = match stem.split_once('.') {
            Some((base, ext)) => (base, ext),
            None => (stem, ""),
        };
        let keep = 8usize.saturating_sub(suffix.len());
        format!("{}{suffix}.{ext}", &base[..keep.min(base.len())])
    }
}

/// Full ISO file identifier including version, e.g. `README.TXT;1`.
/// Directories have no version suffix.
fn iso_identifier(stem: &str, is_dir: bool) -> String {
    if is_dir {
        stem.to_string()
    } else {
        format!("{stem};1")
    }
}

/// Sanitize a name for Joliet: replace characters that cannot be stored or
/// are illegal on Windows (`/ \ : ; * ?`, control characters, non-BMP) with
/// `_`, trim trailing dots/spaces, and truncate to 64 code units while
/// preserving the file extension.
fn joliet_name(name: &str, is_dir: bool) -> String {
    let sanitized: String = name
        .chars()
        .map(|c| {
            if (c as u32) > 0xFFFF
                || c.is_control()
                || matches!(c, '/' | '\\' | ':' | ';' | '*' | '?')
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    let sanitized = sanitized.trim_end_matches(['.', ' ']).to_string();
    let sanitized = if sanitized.is_empty() {
        "_".to_string()
    } else {
        sanitized
    };
    truncate_joliet(&sanitized, is_dir, 64)
}

/// Truncate to `max_units` UTF-16 code units (all characters here are BMP
/// after sanitization, so chars == code units), preserving the extension
/// for files when it fits.
fn truncate_joliet(name: &str, is_dir: bool, max_units: usize) -> String {
    if name.chars().count() <= max_units {
        return name.to_string();
    }
    if !is_dir {
        let (base, ext) = split_extension(name);
        let ext_units = ext.chars().count();
        if !ext.is_empty() && ext_units + 1 < max_units {
            let keep = max_units - ext_units - 1;
            let truncated_base: String = base.chars().take(keep).collect();
            return format!("{truncated_base}.{ext}");
        }
    }
    name.chars().take(max_units).collect()
}

/// Joliet name with a `_N` collision suffix before the extension, still
/// within 64 code units.
fn joliet_name_with_suffix(name: &str, is_dir: bool, n: u32) -> String {
    let suffix = format!("_{n}");
    if !is_dir {
        let (base, ext) = split_extension(name);
        if !ext.is_empty() {
            let max_base = 64usize.saturating_sub(suffix.len() + ext.chars().count() + 1);
            let truncated_base: String = base.chars().take(max_base).collect();
            return format!("{truncated_base}{suffix}.{ext}");
        }
    }
    let max_base = 64usize.saturating_sub(suffix.len());
    let truncated: String = name.chars().take(max_base).collect();
    format!("{truncated}{suffix}")
}

/// Encode a string as UCS-2BE (UTF-16 big-endian). Characters outside the
/// BMP must already have been replaced; any that slip through become `_`.
fn ucs2be(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len() * 2);
    for c in text.chars() {
        let unit = if (c as u32) > 0xFFFF {
            '_' as u16
        } else {
            c as u16
        };
        bytes.extend_from_slice(&unit.to_be_bytes());
    }
    bytes
}

// ---------------------------------------------------------------------------
// Disc tree and planning
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct Node {
    /// Original final path component ("" for the root).
    name: String,
    /// Normalized disc path, `/`-joined ("" for the root).
    disc_path: String,
    is_dir: bool,
    /// True if a Directory entry named this node explicitly.
    explicit_dir: bool,
    source_path: Option<PathBuf>,
    size: u64,
    date: DateTime,
    parent: Option<usize>,
    children: Vec<usize>,
    /// ISO 9660 identifier (with `;1` for files); "" for the root.
    iso_name: String,
    /// Joliet name; "" for the root.
    joliet_name: String,
    /// File data extent (both trees), or ISO directory extent.
    extent: u32,
    /// Joliet directory extent (directories only).
    joliet_extent: u32,
    /// ISO directory data length in bytes, sector-rounded (dirs only).
    iso_dir_size: u64,
    /// Joliet directory data length in bytes, sector-rounded (dirs only).
    joliet_dir_size: u64,
    /// 1-based path-table index in each tree (dirs only).
    iso_pt_index: u16,
    joliet_pt_index: u16,
}

impl Node {
    fn new_dir(name: String, disc_path: String, parent: Option<usize>) -> Self {
        Node {
            name,
            disc_path,
            is_dir: true,
            explicit_dir: false,
            source_path: None,
            size: 0,
            date: FALLBACK_DATE,
            parent,
            children: Vec::new(),
            iso_name: String::new(),
            joliet_name: String::new(),
            extent: 0,
            joliet_extent: 0,
            iso_dir_size: 0,
            joliet_dir_size: 0,
            iso_pt_index: 0,
            joliet_pt_index: 0,
        }
    }
}

#[derive(Debug)]
struct Plan {
    nodes: Vec<Node>,
    estimate: IsoEstimate,
    volume_label: String,
    /// Sector locations of the four path tables.
    iso_pt_le: u32,
    iso_pt_be: u32,
    joliet_pt_le: u32,
    joliet_pt_be: u32,
    iso_pt_size: u64,
    joliet_pt_size: u64,
    /// Directory node indices in path-table (breadth-first) order per tree.
    iso_dirs_bfs: Vec<usize>,
    joliet_dirs_bfs: Vec<usize>,
    /// File node indices in extent order (sorted by disc path).
    files_in_order: Vec<usize>,
    /// Date stamped into the volume descriptors (latest file mtime, or the
    /// fallback date when there are no files).
    volume_date: DateTime,
}

/// Validate and split a disc path into components. Backslashes count as
/// separators. Absolute paths, `..`, `.` and empty components are rejected.
fn parse_disc_path(disc_path: &str) -> Result<Vec<String>, IsoError> {
    if disc_path.trim().is_empty() {
        return Err(IsoError::InvalidDiscPath(
            "disc path must not be empty".to_string(),
        ));
    }
    let normalized = disc_path.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(IsoError::InvalidDiscPath(format!(
            "'{disc_path}' is absolute; disc paths are relative to the disc root"
        )));
    }
    // Windows drive-relative/absolute forms like "C:foo" or "C:/foo".
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return Err(IsoError::InvalidDiscPath(format!(
            "'{disc_path}' looks like a Windows drive path; disc paths are relative to the disc root"
        )));
    }
    let mut components = Vec::new();
    for component in normalized.split('/') {
        match component {
            "" => {
                return Err(IsoError::InvalidDiscPath(format!(
                    "'{disc_path}' contains an empty path component"
                )))
            }
            "." | ".." => {
                return Err(IsoError::InvalidDiscPath(format!(
                    "'{disc_path}' contains a '{component}' component"
                )))
            }
            _ => components.push(component.to_string()),
        }
    }
    Ok(components)
}

fn plan(entries: &[IsoEntry], options: &IsoOptions) -> Result<Plan, IsoError> {
    if entries.is_empty() {
        return Err(IsoError::EmptyEntries);
    }
    let volume_label = options.volume_label.trim().to_string();
    if volume_label.is_empty() {
        return Err(IsoError::InvalidVolumeLabel(
            "volume label must not be empty".to_string(),
        ));
    }

    // Build the tree in an arena; node 0 is the root directory.
    let mut nodes: Vec<Node> = vec![Node::new_dir(String::new(), String::new(), None)];
    let mut file_disc_paths: HashSet<String> = HashSet::new();
    let mut volume_date = FALLBACK_DATE;
    for entry in entries {
        let components = parse_disc_path(entry.disc_path())?;
        match entry {
            IsoEntry::Directory { .. } => {
                let index = ensure_directory(&mut nodes, &components)?;
                if nodes[index].explicit_dir {
                    return Err(IsoError::DuplicatePath(entry.disc_path().to_string()));
                }
                nodes[index].explicit_dir = true;
            }
            IsoEntry::File { source_path, .. } => {
                let metadata = match std::fs::metadata(source_path) {
                    Ok(metadata) if metadata.is_file() => metadata,
                    _ => return Err(IsoError::SourceNotFound(source_path.clone())),
                };
                let size = metadata.len();
                if size > u32::MAX as u64 {
                    return Err(IsoError::FileTooLarge {
                        path: source_path.clone(),
                        size,
                    });
                }
                let date = metadata
                    .modified()
                    .map(datetime_from_system_time)
                    .unwrap_or(FALLBACK_DATE);
                if date > volume_date {
                    volume_date = date;
                }
                let disc_path = components.join("/");
                if !file_disc_paths.insert(disc_path.clone()) {
                    return Err(IsoError::DuplicatePath(entry.disc_path().to_string()));
                }
                let parent = ensure_directory(&mut nodes, &components[..components.len() - 1])?;
                let name = components.last().expect("non-empty components").clone();
                // A same-named directory (explicit or implicit) conflicts.
                if nodes[parent]
                    .children
                    .iter()
                    .any(|&child| nodes[child].is_dir && nodes[child].name == name)
                {
                    return Err(IsoError::DuplicatePath(entry.disc_path().to_string()));
                }
                nodes.push(Node {
                    name,
                    disc_path,
                    is_dir: false,
                    explicit_dir: false,
                    source_path: Some(source_path.clone()),
                    size,
                    date,
                    parent: Some(parent),
                    children: Vec::new(),
                    iso_name: String::new(),
                    joliet_name: String::new(),
                    extent: 0,
                    joliet_extent: 0,
                    iso_dir_size: 0,
                    joliet_dir_size: 0,
                    iso_pt_index: 0,
                    joliet_pt_index: 0,
                });
                let index = nodes.len() - 1;
                nodes[parent].children.push(index);
            }
        }
    }
    nodes[0].date = volume_date;

    assign_names(&mut nodes);
    compute_dir_sizes(&mut nodes);

    // Path tables and extents.
    let iso_dirs_bfs = dirs_breadth_first(&nodes, Tree::Iso);
    let joliet_dirs_bfs = dirs_breadth_first(&nodes, Tree::Joliet);
    // Path-table parent indices are 16-bit; reject rather than wrap.
    if iso_dirs_bfs.len() > u16::MAX as usize {
        return Err(IsoError::TooManyDirectories {
            count: iso_dirs_bfs.len(),
        });
    }
    for (position, &index) in iso_dirs_bfs.iter().enumerate() {
        nodes[index].iso_pt_index = (position + 1) as u16;
    }
    for (position, &index) in joliet_dirs_bfs.iter().enumerate() {
        nodes[index].joliet_pt_index = (position + 1) as u16;
    }
    let iso_pt_size = path_table_size(&nodes, &iso_dirs_bfs, Tree::Iso);
    let joliet_pt_size = path_table_size(&nodes, &joliet_dirs_bfs, Tree::Joliet);

    // Layout: 0-15 system area, 16 PVD, 17 SVD, 18 terminator, then the
    // four path tables, ISO dir extents, Joliet dir extents, file extents.
    let mut cursor: u64 = 19;
    let iso_pt_le = cursor as u32;
    cursor += sectors_for(iso_pt_size);
    let iso_pt_be = cursor as u32;
    cursor += sectors_for(iso_pt_size);
    let joliet_pt_le = cursor as u32;
    cursor += sectors_for(joliet_pt_size);
    let joliet_pt_be = cursor as u32;
    cursor += sectors_for(joliet_pt_size);

    for &index in &iso_dirs_bfs {
        nodes[index].extent = cursor as u32;
        cursor += nodes[index].iso_dir_size / SECTOR_SIZE;
    }
    for &index in &joliet_dirs_bfs {
        nodes[index].joliet_extent = cursor as u32;
        cursor += nodes[index].joliet_dir_size / SECTOR_SIZE;
    }

    let mut files_in_order: Vec<usize> = (0..nodes.len())
        .filter(|&index| !nodes[index].is_dir)
        .collect();
    files_in_order.sort_by(|&a, &b| nodes[a].disc_path.cmp(&nodes[b].disc_path));
    let mut file_bytes: u64 = 0;
    let mut file_sectors: u64 = 0;
    for &index in &files_in_order {
        nodes[index].extent = cursor as u32;
        // Empty files still allocate one zero sector so the extent always
        // points inside the image.
        let allocated = sectors_for(nodes[index].size).max(1);
        cursor += allocated;
        file_sectors += allocated;
        file_bytes += nodes[index].size;
    }

    let total_sectors = cursor;
    let capacity_sectors = options.media.capacity_sectors();
    let fits = total_sectors <= capacity_sectors;
    let estimate = IsoEstimate {
        total_sectors,
        total_bytes: total_sectors * SECTOR_SIZE,
        file_bytes,
        overhead_sectors: total_sectors - file_sectors,
        capacity_sectors,
        capacity_bytes: options.media.capacity_bytes(),
        fits,
        over_by_bytes: if fits {
            0
        } else {
            (total_sectors - capacity_sectors) * SECTOR_SIZE
        },
    };

    Ok(Plan {
        nodes,
        estimate,
        volume_label,
        iso_pt_le,
        iso_pt_be,
        joliet_pt_le,
        joliet_pt_be,
        iso_pt_size,
        joliet_pt_size,
        iso_dirs_bfs,
        joliet_dirs_bfs,
        files_in_order,
        volume_date,
    })
}

/// Walk/create implicit parent directories for `components`, returning the
/// final directory's node index. Errors if a component is an existing file.
fn ensure_directory(nodes: &mut Vec<Node>, components: &[String]) -> Result<usize, IsoError> {
    let mut current = 0usize;
    for (depth, component) in components.iter().enumerate() {
        let existing = nodes[current]
            .children
            .iter()
            .copied()
            .find(|&child| nodes[child].name == *component);
        match existing {
            Some(child) => {
                if !nodes[child].is_dir {
                    return Err(IsoError::DuplicatePath(components[..=depth].join("/")));
                }
                current = child;
            }
            None => {
                let disc_path = components[..=depth].join("/");
                nodes.push(Node::new_dir(component.clone(), disc_path, Some(current)));
                let index = nodes.len() - 1;
                nodes[current].children.push(index);
                current = index;
            }
        }
    }
    Ok(current)
}

/// Assign ISO and Joliet identifiers to every non-root node, resolving
/// collisions within each directory with `_1`, `_2`, ... suffixes.
/// Children are processed in a deterministic order (case-insensitive name,
/// then exact name) so mangling is stable across runs.
fn assign_names(nodes: &mut Vec<Node>) {
    let dir_indices: Vec<usize> = (0..nodes.len()).filter(|&i| nodes[i].is_dir).collect();
    for dir in dir_indices {
        let mut children = nodes[dir].children.clone();
        children.sort_by(|&a, &b| {
            nodes[a]
                .name
                .to_lowercase()
                .cmp(&nodes[b].name.to_lowercase())
                .then_with(|| nodes[a].name.cmp(&nodes[b].name))
        });

        let mut used_iso_stems: HashSet<String> = HashSet::new();
        let mut used_joliet: HashSet<String> = HashSet::new();
        for child in children {
            let name = nodes[child].name.clone();
            let is_dir = nodes[child].is_dir;

            let base_stem = iso_stem(&name, is_dir);
            let mut stem = base_stem.clone();
            let mut n = 1u32;
            while used_iso_stems.contains(&stem) {
                stem = iso_stem_with_suffix(&base_stem, is_dir, n);
                n += 1;
            }
            used_iso_stems.insert(stem.clone());
            nodes[child].iso_name = iso_identifier(&stem, is_dir);

            // Joliet/Windows names compare case-insensitively.
            let base_joliet = joliet_name(&name, is_dir);
            let mut candidate = base_joliet.clone();
            let mut n = 1u32;
            while used_joliet.contains(&candidate.to_uppercase()) {
                candidate = joliet_name_with_suffix(&base_joliet, is_dir, n);
                n += 1;
            }
            used_joliet.insert(candidate.to_uppercase());
            nodes[child].joliet_name = candidate;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tree {
    Iso,
    Joliet,
}

impl Tree {
    fn identifier<'a>(&self, node: &'a Node) -> &'a str {
        match self {
            Tree::Iso => &node.iso_name,
            Tree::Joliet => &node.joliet_name,
        }
    }

    fn identifier_bytes(&self, node: &Node) -> Vec<u8> {
        match self {
            Tree::Iso => node.iso_name.as_bytes().to_vec(),
            Tree::Joliet => ucs2be(&node.joliet_name),
        }
    }

    fn dir_extent(&self, node: &Node) -> u32 {
        match self {
            Tree::Iso => node.extent,
            Tree::Joliet => node.joliet_extent,
        }
    }

    fn dir_size(&self, node: &Node) -> u64 {
        match self {
            Tree::Iso => node.iso_dir_size,
            Tree::Joliet => node.joliet_dir_size,
        }
    }
}

/// Length of a directory record for an identifier of `id_len` bytes.
/// Records are even-length: a padding byte follows even-length identifiers.
fn dir_record_len(id_len: usize) -> usize {
    33 + id_len + if id_len % 2 == 0 { 1 } else { 0 }
}

/// Sector-rounded size of a directory extent holding records of the given
/// identifier lengths (plus `.` and `..`). Records never cross a sector
/// boundary; leftover space at a sector end is zero padding.
fn directory_extent_size(id_lengths: &[usize]) -> u64 {
    let mut offset_in_sector = 0usize;
    let mut sectors = 1u64;
    // "." and ".." records, 1-byte identifiers.
    for len in std::iter::repeat(dir_record_len(1))
        .take(2)
        .chain(id_lengths.iter().map(|&id_len| dir_record_len(id_len)))
    {
        if offset_in_sector + len > SECTOR {
            sectors += 1;
            offset_in_sector = 0;
        }
        offset_in_sector += len;
    }
    sectors * SECTOR_SIZE
}

/// Children of a directory in the exact order their records are
/// serialized for `tree` (identifier, case-insensitive, then exact).
/// Directory-extent sizing MUST use this same order: sector packing is
/// order-dependent, so sizing in insertion order can under-allocate and
/// truncate records.
fn sorted_children(nodes: &[Node], dir_index: usize, tree: Tree) -> Vec<usize> {
    let mut children = nodes[dir_index].children.clone();
    children.sort_by(|&a, &b| {
        tree.identifier(&nodes[a])
            .to_uppercase()
            .cmp(&tree.identifier(&nodes[b]).to_uppercase())
            .then_with(|| tree.identifier(&nodes[a]).cmp(tree.identifier(&nodes[b])))
    });
    children
}

fn compute_dir_sizes(nodes: &mut Vec<Node>) {
    for index in 0..nodes.len() {
        if !nodes[index].is_dir {
            continue;
        }
        let iso_lengths: Vec<usize> = sorted_children(nodes, index, Tree::Iso)
            .iter()
            .map(|&child| nodes[child].iso_name.len())
            .collect();
        let joliet_lengths: Vec<usize> = sorted_children(nodes, index, Tree::Joliet)
            .iter()
            .map(|&child| nodes[child].joliet_name.chars().count() * 2)
            .collect();
        nodes[index].iso_dir_size = directory_extent_size(&iso_lengths);
        nodes[index].joliet_dir_size = directory_extent_size(&joliet_lengths);
    }
}

/// Directory node indices in breadth-first (path-table) order: root first,
/// then level by level, siblings sorted by the tree's identifier. This
/// guarantees a parent always precedes its children in the path table.
fn dirs_breadth_first(nodes: &[Node], tree: Tree) -> Vec<usize> {
    let mut order = Vec::new();
    let mut queue = std::collections::VecDeque::from([0usize]);
    while let Some(index) = queue.pop_front() {
        order.push(index);
        let mut child_dirs: Vec<usize> = nodes[index]
            .children
            .iter()
            .copied()
            .filter(|&child| nodes[child].is_dir)
            .collect();
        child_dirs.sort_by(|&a, &b| {
            tree.identifier(&nodes[a])
                .to_uppercase()
                .cmp(&tree.identifier(&nodes[b]).to_uppercase())
                .then_with(|| tree.identifier(&nodes[a]).cmp(tree.identifier(&nodes[b])))
        });
        queue.extend(child_dirs);
    }
    order
}

fn path_table_record_len(id_len: usize) -> usize {
    // len_di + ext_attr + extent(4) + parent(2) + identifier + odd pad.
    8 + id_len + if id_len % 2 == 1 { 1 } else { 0 }
}

fn path_table_size(nodes: &[Node], dirs_bfs: &[usize], tree: Tree) -> u64 {
    dirs_bfs
        .iter()
        .map(|&index| {
            let id_len = if index == 0 {
                1 // root identifier is a single 0x00 byte
            } else {
                tree.identifier_bytes(&nodes[index]).len()
            };
            path_table_record_len(id_len) as u64
        })
        .sum()
}

fn sectors_for(bytes: u64) -> u64 {
    (bytes + SECTOR_SIZE - 1) / SECTOR_SIZE
}

// ---------------------------------------------------------------------------
// Serialization
// ---------------------------------------------------------------------------

fn put_both16(out: &mut [u8], value: u16) {
    out[..2].copy_from_slice(&value.to_le_bytes());
    out[2..4].copy_from_slice(&value.to_be_bytes());
}

fn put_both32(out: &mut [u8], value: u32) {
    out[..4].copy_from_slice(&value.to_le_bytes());
    out[4..8].copy_from_slice(&value.to_be_bytes());
}

/// Build one directory record.
fn directory_record(
    extent: u32,
    data_len: u32,
    date: DateTime,
    is_dir: bool,
    identifier: &[u8],
) -> Vec<u8> {
    let len = dir_record_len(identifier.len());
    let mut record = vec![0u8; len];
    record[0] = len as u8;
    // record[1]: extended attribute length = 0.
    put_both32(&mut record[2..10], extent);
    put_both32(&mut record[10..18], data_len);
    record[18..25].copy_from_slice(&date.to_dir_record_bytes());
    record[25] = if is_dir { 2 } else { 0 }; // file flags
                                             // record[26] file unit size, record[27] interleave gap: 0.
    put_both16(&mut record[28..32], 1); // volume sequence number
    record[32] = identifier.len() as u8;
    record[33..33 + identifier.len()].copy_from_slice(identifier);
    record
}

/// Serialize a directory extent: `.`, `..`, then child records sorted by
/// the tree's identifier, zero-padded so no record crosses a sector
/// boundary and the extent is a whole number of sectors.
fn directory_extent_bytes(plan: &Plan, dir_index: usize, tree: Tree) -> Vec<u8> {
    let nodes = &plan.nodes;
    let dir = &nodes[dir_index];
    let parent_index = dir.parent.unwrap_or(dir_index);
    let parent = &nodes[parent_index];

    let mut records: Vec<Vec<u8>> = vec![
        directory_record(
            tree.dir_extent(dir),
            tree.dir_size(dir) as u32,
            dir.date,
            true,
            &[0x00],
        ),
        directory_record(
            tree.dir_extent(parent),
            tree.dir_size(parent) as u32,
            parent.date,
            true,
            &[0x01],
        ),
    ];

    for child in sorted_children(nodes, dir_index, tree) {
        let node = &nodes[child];
        let (extent, data_len) = if node.is_dir {
            (tree.dir_extent(node), tree.dir_size(node) as u32)
        } else {
            (node.extent, node.size as u32)
        };
        records.push(directory_record(
            extent,
            data_len,
            node.date,
            node.is_dir,
            &tree.identifier_bytes(node),
        ));
    }

    let mut bytes = Vec::with_capacity(tree.dir_size(dir) as usize);
    for record in records {
        let offset_in_sector = bytes.len() % SECTOR;
        if offset_in_sector + record.len() > SECTOR {
            bytes.resize(bytes.len() + (SECTOR - offset_in_sector), 0);
        }
        bytes.extend_from_slice(&record);
    }
    // Sizing uses the same record order as serialization, so this can
    // only fail on an internal bug; never silently truncate records.
    assert!(
        bytes.len() <= tree.dir_size(dir) as usize,
        "directory extent for '{}' serialized to {} bytes, planned {}",
        dir.disc_path,
        bytes.len(),
        tree.dir_size(dir)
    );
    bytes.resize(tree.dir_size(dir) as usize, 0);
    bytes
}

/// Serialize a path table (little- or big-endian) for one tree.
fn path_table_bytes(plan: &Plan, dirs_bfs: &[usize], tree: Tree, big_endian: bool) -> Vec<u8> {
    let nodes = &plan.nodes;
    let mut bytes = Vec::new();
    for &index in dirs_bfs {
        let node = &nodes[index];
        let identifier: Vec<u8> = if index == 0 {
            vec![0x00]
        } else {
            tree.identifier_bytes(node)
        };
        let parent_pt_index = match node.parent {
            None => 1, // root's parent is itself
            Some(parent) => match tree {
                Tree::Iso => nodes[parent].iso_pt_index,
                Tree::Joliet => nodes[parent].joliet_pt_index,
            },
        };
        bytes.push(identifier.len() as u8);
        bytes.push(0); // extended attribute length
        if big_endian {
            bytes.extend_from_slice(&tree.dir_extent(node).to_be_bytes());
            bytes.extend_from_slice(&parent_pt_index.to_be_bytes());
        } else {
            bytes.extend_from_slice(&tree.dir_extent(node).to_le_bytes());
            bytes.extend_from_slice(&parent_pt_index.to_le_bytes());
        }
        bytes.extend_from_slice(&identifier);
        if identifier.len() % 2 == 1 {
            bytes.push(0);
        }
    }
    bytes
}

/// PVD volume identifier: d-characters (A-Z, 0-9, _) uppercase, 32 bytes,
/// space-padded.
fn pvd_volume_id(label: &str) -> [u8; 32] {
    let mut id = [b' '; 32];
    for (slot, c) in id.iter_mut().zip(label.chars()) {
        let upper = c.to_ascii_uppercase();
        *slot = if upper.is_ascii_alphanumeric() || upper == '_' {
            upper as u8
        } else {
            b'_'
        };
    }
    id
}

/// Joliet volume identifier: UCS-2BE, at most 16 characters, space-padded.
fn joliet_volume_id(label: &str) -> [u8; 32] {
    let mut id = [0u8; 32];
    for i in 0..16 {
        id[i * 2 + 1] = b' ';
    }
    let sanitized: String = label
        .chars()
        .map(|c| {
            if (c as u32) > 0xFFFF
                || c.is_control()
                || matches!(c, '/' | '\\' | ':' | ';' | '*' | '?')
            {
                '_'
            } else {
                c
            }
        })
        .take(16)
        .collect();
    let encoded = ucs2be(&sanitized);
    id[..encoded.len()].copy_from_slice(&encoded);
    id
}

fn fill_spaces(sector: &mut [u8], range: std::ops::Range<usize>, joliet: bool) {
    if joliet {
        // UCS-2BE spaces.
        for chunk in sector[range].chunks_mut(2) {
            if chunk.len() == 2 {
                chunk[0] = 0;
                chunk[1] = b' ';
            } else {
                chunk[0] = b' ';
            }
        }
    } else {
        sector[range].fill(b' ');
    }
}

/// Build a primary (type 1) or Joliet supplementary (type 2) volume
/// descriptor sector.
fn volume_descriptor(plan: &Plan, tree: Tree) -> [u8; SECTOR] {
    let joliet = tree == Tree::Joliet;
    let mut sector = [0u8; SECTOR];
    sector[0] = if joliet { 2 } else { 1 };
    sector[1..6].copy_from_slice(b"CD001");
    sector[6] = 1; // descriptor version
                   // sector[7] unused.
    fill_spaces(&mut sector, 8..40, joliet); // system identifier
    if joliet {
        sector[40..72].copy_from_slice(&joliet_volume_id(&plan.volume_label));
    } else {
        sector[40..72].copy_from_slice(&pvd_volume_id(&plan.volume_label));
    }
    // 72..80 unused.
    put_both32(&mut sector[80..88], plan.estimate.total_sectors as u32);
    if joliet {
        // Escape sequences field: "%/E" selects UCS-2 level 3 (Joliet).
        sector[88..91].copy_from_slice(b"%/E");
    }
    // 88..120 unused in the PVD; escape sequences in the SVD.
    put_both16(&mut sector[120..124], 1); // volume set size
    put_both16(&mut sector[124..128], 1); // volume sequence number
    put_both16(&mut sector[128..132], SECTOR as u16); // logical block size
    let (pt_size, pt_le, pt_be) = match tree {
        Tree::Iso => (plan.iso_pt_size, plan.iso_pt_le, plan.iso_pt_be),
        Tree::Joliet => (plan.joliet_pt_size, plan.joliet_pt_le, plan.joliet_pt_be),
    };
    put_both32(&mut sector[132..140], pt_size as u32);
    sector[140..144].copy_from_slice(&pt_le.to_le_bytes());
    // 144..148 optional little-endian path table: none.
    sector[148..152].copy_from_slice(&pt_be.to_be_bytes());
    // 152..156 optional big-endian path table: none.
    let root = &plan.nodes[0];
    let root_record = directory_record(
        tree.dir_extent(root),
        tree.dir_size(root) as u32,
        root.date,
        true,
        &[0x00],
    );
    sector[156..156 + root_record.len()].copy_from_slice(&root_record);
    fill_spaces(&mut sector, 190..318, joliet); // volume set identifier
    fill_spaces(&mut sector, 318..446, joliet); // publisher identifier
    fill_spaces(&mut sector, 446..574, joliet); // data preparer identifier
    fill_spaces(&mut sector, 574..702, joliet); // application identifier
    fill_spaces(&mut sector, 702..739, joliet); // copyright file identifier
    fill_spaces(&mut sector, 739..776, joliet); // abstract file identifier
    fill_spaces(&mut sector, 776..813, joliet); // bibliographic file identifier
    let date = plan.volume_date.to_volume_descriptor_bytes();
    sector[813..830].copy_from_slice(&date); // creation
    sector[830..847].copy_from_slice(&date); // modification
                                             // 847..864 expiration: unspecified dates are ASCII '0' digits
                                             // (ECMA-119), with a zero timezone byte.
    sector[847..863].fill(b'0');
    sector[864..881].copy_from_slice(&date); // effective
    sector[881] = 1; // file structure version
                     // Rest reserved / application use: zeros.
    sector
}

/// Volume descriptor set terminator sector (type 255).
fn volume_descriptor_terminator() -> [u8; SECTOR] {
    let mut sector = [0u8; SECTOR];
    sector[0] = 255;
    sector[1..6].copy_from_slice(b"CD001");
    sector[6] = 1;
    sector
}

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

struct ProgressWriter<'a> {
    writer: BufWriter<File>,
    bytes_written: u64,
    total_bytes: u64,
    total_sectors: u64,
    progress: &'a mut dyn FnMut(IsoProgress),
}

impl<'a> ProgressWriter<'a> {
    fn report(&mut self, current_file: Option<String>) {
        (self.progress)(IsoProgress {
            bytes_written: self.bytes_written,
            total_bytes: self.total_bytes,
            sectors_written: self.bytes_written / SECTOR_SIZE,
            total_sectors: self.total_sectors,
            current_file,
        });
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), IsoError> {
        self.writer.write_all(bytes)?;
        self.bytes_written += bytes.len() as u64;
        Ok(())
    }

    fn write_zeros(&mut self, mut count: u64) -> Result<(), IsoError> {
        const ZEROS: [u8; COPY_CHUNK] = [0u8; COPY_CHUNK];
        while count > 0 {
            let chunk = count.min(COPY_CHUNK as u64) as usize;
            self.write(&ZEROS[..chunk])?;
            count -= chunk as u64;
        }
        Ok(())
    }

    /// Write `bytes`, then zero-pad to a whole number of sectors.
    fn write_sector_aligned(&mut self, bytes: &[u8]) -> Result<(), IsoError> {
        self.write(bytes)?;
        let remainder = bytes.len() as u64 % SECTOR_SIZE;
        if remainder != 0 {
            self.write_zeros(SECTOR_SIZE - remainder)?;
        }
        Ok(())
    }
}

fn write_image(
    plan: &Plan,
    file: File,
    progress: &mut dyn FnMut(IsoProgress),
) -> Result<(), IsoError> {
    let mut out = ProgressWriter {
        writer: BufWriter::with_capacity(COPY_CHUNK, file),
        bytes_written: 0,
        total_bytes: plan.estimate.total_bytes,
        total_sectors: plan.estimate.total_sectors,
        progress,
    };
    out.report(None);

    // Sectors 0-15: zero system area. 16: PVD, 17: Joliet SVD, 18: terminator.
    out.write_zeros(16 * SECTOR_SIZE)?;
    out.write(&volume_descriptor(plan, Tree::Iso))?;
    out.write(&volume_descriptor(plan, Tree::Joliet))?;
    out.write(&volume_descriptor_terminator())?;
    out.report(None);

    // Path tables: ISO LE, ISO BE, Joliet LE, Joliet BE.
    out.write_sector_aligned(&path_table_bytes(
        plan,
        &plan.iso_dirs_bfs,
        Tree::Iso,
        false,
    ))?;
    out.write_sector_aligned(&path_table_bytes(plan, &plan.iso_dirs_bfs, Tree::Iso, true))?;
    out.write_sector_aligned(&path_table_bytes(
        plan,
        &plan.joliet_dirs_bfs,
        Tree::Joliet,
        false,
    ))?;
    out.write_sector_aligned(&path_table_bytes(
        plan,
        &plan.joliet_dirs_bfs,
        Tree::Joliet,
        true,
    ))?;
    out.report(None);

    // Directory extents, ISO tree then Joliet tree.
    for &index in &plan.iso_dirs_bfs {
        out.write(&directory_extent_bytes(plan, index, Tree::Iso))?;
    }
    for &index in &plan.joliet_dirs_bfs {
        out.write(&directory_extent_bytes(plan, index, Tree::Joliet))?;
    }
    out.report(None);

    // File data extents, streamed in 64 KiB chunks.
    let mut buffer = vec![0u8; COPY_CHUNK];
    for &index in &plan.files_in_order {
        let node = &plan.nodes[index];
        let source_path = node.source_path.clone().expect("file node has a source");
        out.report(Some(node.disc_path.clone()));
        let mut source = File::open(&source_path).map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                IsoError::SourceNotFound(source_path.clone())
            } else {
                IsoError::Io(err)
            }
        })?;
        // Re-check size so a file that changed since planning is caught
        // before its extent is written with the wrong length.
        let current_size = source.metadata().map(|m| m.len()).unwrap_or(node.size);
        if current_size != node.size {
            return Err(IsoError::SourceChanged { path: source_path });
        }
        let mut remaining = node.size;
        while remaining > 0 {
            let want = remaining.min(COPY_CHUNK as u64) as usize;
            let read = source.read(&mut buffer[..want])?;
            if read == 0 {
                return Err(IsoError::SourceChanged { path: source_path });
            }
            out.write(&buffer[..read])?;
            remaining -= read as u64;
            out.report(Some(node.disc_path.clone()));
        }
        // Pad to the allocated extent (empty files allocate one sector).
        let allocated = sectors_for(node.size).max(1) * SECTOR_SIZE;
        out.write_zeros(allocated - node.size)?;
        out.report(Some(node.disc_path.clone()));
    }

    debug_assert_eq!(out.bytes_written, out.total_bytes);
    out.writer.flush()?;
    out.writer.get_ref().sync_all()?;
    out.report(None);
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use virtualburn_core::MediaType;

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "virtualburn-iso-test-{}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }

        fn write_file(&self, name: &str, contents: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, contents).unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn options(capacity_sectors: u64) -> IsoOptions {
        IsoOptions {
            volume_label: "Test Disc".to_string(),
            media: MediaDefinition::custom(MediaType::CdR, capacity_sectors).unwrap(),
        }
    }

    fn cd_options() -> IsoOptions {
        IsoOptions {
            volume_label: "Test Disc".to_string(),
            media: MediaDefinition::from_preset(MediaType::CdR, "cd-700").unwrap(),
        }
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        !needle.is_empty()
            && haystack
                .windows(needle.len())
                .any(|window| window == needle)
    }

    #[test]
    fn iso_mangling_rules() {
        assert_eq!(iso_stem("readme.txt", false), "README.TXT");
        assert_eq!(iso_stem("longfilename.document", false), "LONGFILE.DOC");
        assert_eq!(iso_stem("no-extension", false), "NO_EXTEN.");
        assert_eq!(iso_stem(".gitignore", false), "GITIGNOR.");
        assert_eq!(iso_stem("my file (1).png", false), "MY_FILE_.PNG");
        assert_eq!(iso_stem("Documents", true), "DOCUMENT");
        assert_eq!(iso_stem("a.b.c", true), "A_B_C");
        assert_eq!(iso_identifier("README.TXT", false), "README.TXT;1");
        assert_eq!(iso_identifier("DOCUMENT", true), "DOCUMENT");
    }

    #[test]
    fn joliet_name_rules() {
        assert_eq!(joliet_name("Résumé final.pdf", false), "Résumé final.pdf");
        assert_eq!(joliet_name("a:b;c.txt", false), "a_b_c.txt");
        assert_eq!(joliet_name("party 🎉.txt", false), "party _.txt");
        assert_eq!(joliet_name("trailing... ", false), "trailing");
        // Truncation to 64 code units preserves the extension.
        let long = format!("{}.txt", "x".repeat(100));
        let truncated = joliet_name(&long, false);
        assert_eq!(truncated.chars().count(), 64);
        assert!(truncated.ends_with(".txt"));
        let long_dir = "d".repeat(100);
        assert_eq!(joliet_name(&long_dir, true).chars().count(), 64);
    }

    #[test]
    fn civil_date_conversion() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
        assert_eq!(civil_from_days(20_089), (2025, 1, 1));
        // Leap day.
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
    }

    #[test]
    fn disc_path_validation() {
        assert_eq!(parse_disc_path("a/b/c.txt").unwrap().len(), 3);
        assert_eq!(parse_disc_path("a\\b\\c.txt").unwrap().len(), 3);
        for bad in [
            "",
            "  ",
            "/abs.txt",
            "\\abs.txt",
            "../up.txt",
            "a/../b",
            "a//b",
            "a/./b",
            "C:/x",
            "a\\..\\b",
        ] {
            assert!(
                matches!(parse_disc_path(bad), Err(IsoError::InvalidDiscPath(_))),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn creates_structurally_valid_image() {
        let dir = TempDir::new();
        let hello = dir.write_file("hello.txt", b"hello world");
        let nested = dir.write_file("src/nested file.rs", b"fn main() {}");
        let empty = dir.write_file("empty.bin", b"");
        let entries = vec![
            IsoEntry::file(&hello, "docs/hello.txt"),
            IsoEntry::file(&nested, "docs/deep/nested file.rs"),
            IsoEntry::file(&empty, "empty.bin"),
            IsoEntry::directory("empty-dir"),
            IsoEntry::directory("docs"), // merges with the implicit parent
        ];
        let output = dir.0.join("out.iso");
        let mut progress = Vec::new();
        let estimate =
            create_iso(&entries, &cd_options(), &output, &mut |p| progress.push(p)).unwrap();

        let bytes = std::fs::read(&output).unwrap();
        assert_eq!(bytes.len() as u64, estimate.total_bytes);
        assert_eq!(estimate.total_bytes, estimate.total_sectors * 2048);
        assert_eq!(estimate.file_bytes, 11 + 12);
        assert!(estimate.fits);
        assert_eq!(estimate.over_by_bytes, 0);

        // Estimate and creation agree exactly.
        assert_eq!(estimate, super::estimate(&entries, &cd_options()).unwrap());

        // System area is zero.
        assert!(bytes[..16 * SECTOR].iter().all(|&b| b == 0));
        // Volume descriptors at sectors 16/17/18.
        let pvd = &bytes[16 * SECTOR..17 * SECTOR];
        assert_eq!(pvd[0], 1);
        assert_eq!(&pvd[1..6], b"CD001");
        assert_eq!(&pvd[40..49], b"TEST_DISC");
        // Both-endian volume space size.
        let le = u32::from_le_bytes(pvd[80..84].try_into().unwrap());
        let be = u32::from_be_bytes(pvd[84..88].try_into().unwrap());
        assert_eq!(le as u64, estimate.total_sectors);
        assert_eq!(be as u64, estimate.total_sectors);
        // Logical block size 2048, both-endian.
        assert_eq!(u16::from_le_bytes(pvd[128..130].try_into().unwrap()), 2048);
        assert_eq!(u16::from_be_bytes(pvd[130..132].try_into().unwrap()), 2048);
        // Path table size/location present and sane.
        let pt_size = u32::from_le_bytes(pvd[132..136].try_into().unwrap());
        let pt_le = u32::from_le_bytes(pvd[140..144].try_into().unwrap());
        let pt_be = u32::from_be_bytes(pvd[148..152].try_into().unwrap());
        assert!(pt_size > 0);
        assert_eq!(pt_le, 19);
        assert!(pt_be > pt_le);
        // Root directory record in the PVD.
        assert_eq!(pvd[156], 34);
        assert_eq!(pvd[156 + 25], 2); // directory flag

        let svd = &bytes[17 * SECTOR..18 * SECTOR];
        assert_eq!(svd[0], 2);
        assert_eq!(&svd[1..6], b"CD001");
        assert_eq!(&svd[88..91], b"%/E");
        // Joliet volume id is UCS-2BE "Test Disc".
        assert_eq!(&svd[40..58], &ucs2be("Test Disc")[..]);

        let terminator = &bytes[18 * SECTOR..19 * SECTOR];
        assert_eq!(terminator[0], 255);
        assert_eq!(&terminator[1..6], b"CD001");

        // Mangled ISO names and Joliet names appear in directory records.
        assert!(contains(&bytes, b"HELLO.TXT;1"));
        assert!(contains(&bytes, b"NESTED_F.RS;1"));
        assert!(contains(&bytes, b"EMPTY.BIN;1"));
        assert!(contains(&bytes, b"EMPTY_DI"));
        assert!(contains(&bytes, &ucs2be("nested file.rs")));
        assert!(contains(&bytes, &ucs2be("empty-dir")));
        // File data is present verbatim.
        assert!(contains(&bytes, b"hello world"));
        assert!(contains(&bytes, b"fn main() {}"));

        // Progress starts at 0, is monotonic, and reaches the total.
        assert_eq!(progress.first().unwrap().bytes_written, 0);
        assert!(progress
            .windows(2)
            .all(|pair| pair[1].bytes_written >= pair[0].bytes_written));
        let last = progress.last().unwrap();
        assert_eq!(last.bytes_written, estimate.total_bytes);
        assert_eq!(last.sectors_written, estimate.total_sectors);
        assert!(progress
            .iter()
            .any(|p| p.current_file.as_deref() == Some("docs/hello.txt")));
    }

    #[test]
    fn name_collisions_get_distinct_identifiers() {
        let dir = TempDir::new();
        let a = dir.write_file("a.bin", b"a");
        let b = dir.write_file("b.bin", b"b");
        let c = dir.write_file("c.bin", b"c");
        // Two long names sharing an 8-char ISO prefix, plus a Joliet
        // case-insensitive collision.
        let entries = vec![
            IsoEntry::file(&a, "longfilename-one.txt"),
            IsoEntry::file(&b, "longfilename-two.txt"),
            IsoEntry::file(&c, "LONGFILENAME-ONE.TXT"),
        ];
        let output = dir.0.join("out.iso");
        create_iso(&entries, &cd_options(), &output, &mut |_| {}).unwrap();
        let bytes = std::fs::read(&output).unwrap();
        assert!(contains(&bytes, b"LONGFILE.TXT;1"));
        assert!(contains(&bytes, b"LONGFI_1.TXT;1"));
        assert!(contains(&bytes, b"LONGFI_2.TXT;1"));
        // Joliet keeps both spellings distinct too. Collision processing
        // order is deterministic (case-insensitive, then exact), so the
        // uppercase spelling claims the plain name first.
        assert!(contains(&bytes, &ucs2be("LONGFILENAME-ONE.TXT")));
        assert!(contains(&bytes, &ucs2be("longfilename-one_1.txt")));
    }

    #[test]
    fn capacity_enforcement() {
        let dir = TempDir::new();
        let big = dir.write_file("big.bin", &vec![7u8; 100_000]);
        let entries = vec![IsoEntry::file(&big, "big.bin")];
        // 30 sectors is far too small for 100 KB plus overhead.
        let estimate = super::estimate(&entries, &options(30)).unwrap();
        assert!(!estimate.fits);
        assert!(estimate.over_by_bytes > 0);
        assert_eq!(estimate.over_by_bytes, (estimate.total_sectors - 30) * 2048);

        let output = dir.0.join("out.iso");
        let result = create_iso(&entries, &options(30), &output, &mut |_| {});
        assert!(matches!(
            result,
            Err(IsoError::CapacityExceeded {
                capacity_sectors: 30,
                ..
            })
        ));
        assert!(
            !output.exists(),
            "nothing may be written when over capacity"
        );
    }

    #[test]
    fn duplicate_and_conflicting_paths_rejected() {
        let dir = TempDir::new();
        let a = dir.write_file("a.txt", b"a");
        let opts = cd_options();
        // Exact duplicate file path.
        assert!(matches!(
            super::estimate(
                &[IsoEntry::file(&a, "x.txt"), IsoEntry::file(&a, "x.txt")],
                &opts
            ),
            Err(IsoError::DuplicatePath(_))
        ));
        // File where a directory already exists.
        assert!(matches!(
            super::estimate(
                &[IsoEntry::directory("thing"), IsoEntry::file(&a, "thing")],
                &opts
            ),
            Err(IsoError::DuplicatePath(_))
        ));
        // Directory under a file.
        assert!(matches!(
            super::estimate(
                &[
                    IsoEntry::file(&a, "thing"),
                    IsoEntry::directory("thing/sub")
                ],
                &opts
            ),
            Err(IsoError::DuplicatePath(_))
        ));
        // Explicit directory twice.
        assert!(matches!(
            super::estimate(
                &[IsoEntry::directory("thing"), IsoEntry::directory("thing")],
                &opts
            ),
            Err(IsoError::DuplicatePath(_))
        ));
        // Backslash and slash spellings of the same path collide.
        assert!(matches!(
            super::estimate(
                &[
                    IsoEntry::file(&a, "dir/x.txt"),
                    IsoEntry::file(&a, "dir\\x.txt")
                ],
                &opts
            ),
            Err(IsoError::DuplicatePath(_))
        ));
    }

    #[test]
    fn empty_entries_and_bad_label_rejected() {
        assert!(matches!(
            super::estimate(&[], &cd_options()),
            Err(IsoError::EmptyEntries)
        ));
        let dir = TempDir::new();
        let a = dir.write_file("a.txt", b"a");
        let mut opts = cd_options();
        opts.volume_label = "   ".to_string();
        assert!(matches!(
            super::estimate(&[IsoEntry::file(&a, "a.txt")], &opts),
            Err(IsoError::InvalidVolumeLabel(_))
        ));
    }

    #[test]
    fn missing_source_rejected() {
        let dir = TempDir::new();
        let missing = dir.0.join("nope.txt");
        assert!(matches!(
            super::estimate(&[IsoEntry::file(&missing, "nope.txt")], &cd_options()),
            Err(IsoError::SourceNotFound(_))
        ));
    }

    #[test]
    fn file_over_4gib_rejected_via_sparse_file() {
        let dir = TempDir::new();
        let huge = dir.0.join("huge.bin");
        let file = File::create(&huge).unwrap();
        // Sparse: metadata reports >4 GiB without writing the bytes.
        file.set_len(u32::MAX as u64 + 1).unwrap();
        drop(file);
        assert!(matches!(
            super::estimate(&[IsoEntry::file(&huge, "huge.bin")], &cd_options()),
            Err(IsoError::FileTooLarge { .. })
        ));
    }

    #[test]
    fn failed_create_leaves_no_temp_or_partial_output() {
        let dir = TempDir::new();
        let source = dir.write_file("a.txt", b"data");
        let entries = vec![IsoEntry::file(&source, "a.txt")];
        // Estimate succeeds, then the source disappears.
        super::estimate(&entries, &cd_options()).unwrap();
        std::fs::remove_file(&source).unwrap();

        let output = dir.0.join("out.iso");
        std::fs::write(&output, b"previous image").unwrap();
        let result = create_iso(&entries, &cd_options(), &output, &mut |_| {});
        assert!(matches!(result, Err(IsoError::SourceNotFound(_))));
        // Pre-existing output untouched, no temp files left behind.
        assert_eq!(std::fs::read(&output).unwrap(), b"previous image");
        let leftovers: Vec<_> = std::fs::read_dir(&dir.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains("virtualburn-tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );

        // Output in a nonexistent directory fails cleanly too.
        let source = dir.write_file("b.txt", b"data");
        let entries = vec![IsoEntry::file(&source, "b.txt")];
        let bad_output = dir.0.join("no/such/dir/out.iso");
        assert!(create_iso(&entries, &cd_options(), &bad_output, &mut |_| {}).is_err());
        assert!(!dir.0.join("no").exists());
    }

    #[test]
    fn output_must_not_overwrite_a_source() {
        let dir = TempDir::new();
        let source = dir.write_file("a.txt", b"data");
        let entries = vec![IsoEntry::file(&source, "a.txt")];
        let result = create_iso(&entries, &cd_options(), &source, &mut |_| {});
        assert!(matches!(result, Err(IsoError::OutputOverwritesSource(_))));
        assert_eq!(std::fs::read(&source).unwrap(), b"data");
    }

    #[test]
    fn empty_files_and_directories_only() {
        let dir = TempDir::new();
        let empty = dir.write_file("empty", b"");
        let entries = vec![
            IsoEntry::file(&empty, "empty"),
            IsoEntry::directory("nothing/here"),
        ];
        let output = dir.0.join("out.iso");
        let estimate = create_iso(&entries, &cd_options(), &output, &mut |_| {}).unwrap();
        assert_eq!(estimate.file_bytes, 0);
        assert_eq!(
            std::fs::metadata(&output).unwrap().len(),
            estimate.total_bytes
        );
        let bytes = std::fs::read(&output).unwrap();
        assert!(contains(&bytes, &ucs2be("nothing")));
        assert!(contains(&bytes, &ucs2be("here")));
    }

    #[test]
    fn many_files_directory_records_never_cross_sectors() {
        let dir = TempDir::new();
        let source = dir.write_file("x.txt", b"x");
        // 300 files with long Joliet names force multi-sector directories.
        let entries: Vec<IsoEntry> = (0..300)
            .map(|i| {
                IsoEntry::file(
                    &source,
                    format!("folder/a-rather-long-file-name-number-{i:03}.txt"),
                )
            })
            .collect();
        let output = dir.0.join("out.iso");
        let estimate = create_iso(&entries, &cd_options(), &output, &mut |_| {}).unwrap();
        let bytes = std::fs::read(&output).unwrap();
        assert_eq!(bytes.len() as u64, estimate.total_bytes);
        // Every directory record in the ISO root extent must parse within
        // its sector: walk the root extent from the PVD root record.
        let pvd = &bytes[16 * SECTOR..17 * SECTOR];
        let root_extent = u32::from_le_bytes(pvd[156 + 2..156 + 6].try_into().unwrap()) as usize;
        let root_size = u32::from_le_bytes(pvd[156 + 10..156 + 14].try_into().unwrap()) as usize;
        let root = &bytes[root_extent * SECTOR..root_extent * SECTOR + root_size];
        let mut offset = 0;
        let mut names = Vec::new();
        while offset < root.len() {
            let record_len = root[offset] as usize;
            if record_len == 0 {
                // Padding to the next sector boundary.
                offset = (offset / SECTOR + 1) * SECTOR;
                continue;
            }
            assert!(
                offset % SECTOR + record_len <= SECTOR,
                "record crosses a sector boundary"
            );
            let id_len = root[offset + 32] as usize;
            names.push(root[offset + 33..offset + 33 + id_len].to_vec());
            offset += record_len;
        }
        // ".", "..", and the FOLDER directory.
        assert_eq!(names.len(), 3);
        assert_eq!(names[2], b"FOLDER");
    }

    #[test]
    fn directory_sizing_uses_serialization_order() {
        // Regression test: sector packing of directory records is
        // order-dependent. These Joliet name lengths pack into 3 sectors
        // in sorted (serialization) order but only 2 in reverse
        // (insertion) order; sizing in insertion order used to truncate
        // the tail records silently.
        let dir = TempDir::new();
        let source = dir.write_file("x.txt", b"x");
        let char_lengths: Vec<usize> = [64usize; 10]
            .into_iter()
            .chain([48, 48, 64, 33])
            .chain([64usize; 11])
            .chain([12])
            .collect();
        let names: Vec<String> = char_lengths
            .iter()
            .enumerate()
            .map(|(i, &len)| format!("{i:02}{}.txt", "x".repeat(len - 6)))
            .collect();
        for name in &names {
            assert_eq!(
                name.chars().count(),
                char_lengths[names.iter().position(|n| n == name).unwrap()]
            );
        }
        // Insert in reverse order so insertion != serialization order.
        let entries: Vec<IsoEntry> = names
            .iter()
            .rev()
            .map(|name| IsoEntry::file(&source, name.clone()))
            .collect();
        let output = dir.0.join("out.iso");
        create_iso(&entries, &cd_options(), &output, &mut |_| {}).unwrap();
        let bytes = std::fs::read(&output).unwrap();
        // Walk the Joliet root directory extent from the SVD root record.
        let svd = &bytes[17 * SECTOR..18 * SECTOR];
        let root_extent = u32::from_le_bytes(svd[156 + 2..156 + 6].try_into().unwrap()) as usize;
        let root_size = u32::from_le_bytes(svd[156 + 10..156 + 14].try_into().unwrap()) as usize;
        assert_eq!(root_size, 3 * SECTOR, "sorted packing needs 3 sectors");
        let root = &bytes[root_extent * SECTOR..root_extent * SECTOR + root_size];
        let mut offset = 0;
        let mut found: Vec<String> = Vec::new();
        while offset < root.len() {
            let record_len = root[offset] as usize;
            if record_len == 0 {
                offset = (offset / SECTOR + 1) * SECTOR;
                continue;
            }
            assert!(offset % SECTOR + record_len <= SECTOR);
            let id_len = root[offset + 32] as usize;
            let id = &root[offset + 33..offset + 33 + id_len];
            if id_len > 1 {
                let units: Vec<u16> = id
                    .chunks_exact(2)
                    .map(|c| u16::from_be_bytes([c[0], c[1]]))
                    .collect();
                found.push(String::from_utf16(&units).unwrap());
            }
            offset += record_len;
        }
        assert_eq!(found.len(), names.len(), "every file record present");
        for name in &names {
            assert!(found.contains(name), "missing record for {name}");
        }
    }
}
