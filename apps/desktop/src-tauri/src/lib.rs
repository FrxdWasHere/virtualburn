//! VirtualBurn desktop shell (Tauri 2).
//!
//! Phase 1 creates ISO disc images directly via `iso-engine`. There is no
//! virtual drive or driver in this build — that arrives in Phase 4 — and
//! nothing here simulates one.
//!
//! The command surface is deliberately narrow: the frontend can only ask
//! for media options, inspect paths the user picked in a dialog, estimate
//! an ISO, and create an ISO. There is no generic filesystem or shell
//! access exposed to the webview (see `capabilities/default.json`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::Emitter;

use iso_engine::{IsoEntry, IsoEstimate, IsoOptions};
use virtualburn_core::{CapacityPreset, MediaDefinition, MediaFamily, MediaType};

/// Hard cap on entries from `inspect_paths`, so a huge folder tree cannot
/// run away in memory before the user even sees the list.
const MAX_ENTRIES: usize = 100_000;

/// ISO 9660 volume labels are at most 32 characters.
const MAX_VOLUME_LABEL_CHARS: usize = 32;

/// Only one ISO creation may run at a time (progress events and output
/// files must not interleave between concurrent creates).
static CREATE_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

// ---------------------------------------------------------------------------
// DTOs (serde, snake_case fields — mirrored in src/App.tsx)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct PresetDto {
    pub id: String,
    pub label: String,
    pub sectors: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaOptionDto {
    pub id: String,
    pub label: String,
    /// "CD" or "DVD".
    pub family: String,
    pub rewritable: bool,
    pub default_preset_id: String,
    pub presets: Vec<PresetDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntryDto {
    /// Absolute source path for files (and for folders, their real path);
    /// `None` only for synthetic directory entries if the frontend ever
    /// creates them.
    pub source_path: Option<String>,
    /// Path on the disc, `/`-separated, no leading slash.
    pub disc_path: String,
    pub size_bytes: u64,
    pub is_directory: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct EstimateDto {
    pub total_sectors: u64,
    pub total_bytes: u64,
    pub file_bytes: u64,
    pub overhead_sectors: u64,
    pub capacity_sectors: u64,
    pub capacity_bytes: u64,
    pub fits: bool,
    pub over_by_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct IsoProgressDto {
    pub bytes_written: u64,
    pub total_bytes: u64,
    pub sectors_written: u64,
    pub total_sectors: u64,
    pub current_file: Option<String>,
    pub percent: f64,
}

impl From<&CapacityPreset> for PresetDto {
    fn from(preset: &CapacityPreset) -> Self {
        Self {
            id: preset.id.to_string(),
            label: preset.label.to_string(),
            sectors: preset.sectors,
            bytes: preset.bytes(),
        }
    }
}

impl From<IsoEstimate> for EstimateDto {
    fn from(estimate: IsoEstimate) -> Self {
        Self {
            total_sectors: estimate.total_sectors,
            total_bytes: estimate.total_bytes,
            file_bytes: estimate.file_bytes,
            overhead_sectors: estimate.overhead_sectors,
            capacity_sectors: estimate.capacity_sectors,
            capacity_bytes: estimate.capacity_bytes,
            fits: estimate.fits,
            over_by_bytes: estimate.over_by_bytes,
        }
    }
}

// ---------------------------------------------------------------------------
// Shared validation / construction helpers
// ---------------------------------------------------------------------------

fn parse_media(media_type: &str) -> Result<MediaType, String> {
    MediaType::from_id(media_type).ok_or_else(|| format!("Unknown media type: {media_type:?}"))
}

fn build_media_definition(
    media_type: &str,
    preset_id: Option<&str>,
    custom_sectors: Option<u64>,
) -> Result<MediaDefinition, String> {
    let media = parse_media(media_type)?;
    match (preset_id, custom_sectors) {
        (Some(_), Some(_)) => {
            Err("Choose either a capacity preset or a custom sector count, not both.".to_string())
        }
        (Some(preset), None) => MediaDefinition::from_preset(media, preset)
            .map_err(|e| format!("Invalid capacity preset {preset:?}: {e}")),
        (None, Some(sectors)) => {
            if sectors == 0 {
                return Err("Custom sector count must be greater than zero.".to_string());
            }
            MediaDefinition::custom(media, sectors)
                .map_err(|e| format!("Invalid custom sector count {sectors}: {e}"))
        }
        (None, None) => {
            let preset = media.default_preset();
            MediaDefinition::from_preset(media, preset.id)
                .map_err(|e| format!("Invalid default capacity preset: {e}"))
        }
    }
}

fn validate_volume_label(volume_label: &str) -> Result<(), String> {
    if volume_label.trim().is_empty() {
        return Err("Volume label must not be empty.".to_string());
    }
    if volume_label.chars().count() > MAX_VOLUME_LABEL_CHARS {
        return Err(format!(
            "Volume label is too long: at most {MAX_VOLUME_LABEL_CHARS} characters."
        ));
    }
    if volume_label.chars().any(|c| c.is_control()) {
        return Err("Volume label must not contain control characters.".to_string());
    }
    Ok(())
}

fn build_options(
    media_type: &str,
    preset_id: Option<&str>,
    custom_sectors: Option<u64>,
    volume_label: &str,
) -> Result<IsoOptions, String> {
    validate_volume_label(volume_label)?;
    Ok(IsoOptions {
        volume_label: volume_label.to_string(),
        media: build_media_definition(media_type, preset_id, custom_sectors)?,
    })
}

fn build_entries(entries: &[EntryDto]) -> Result<Vec<IsoEntry>, String> {
    if entries.len() > MAX_ENTRIES {
        return Err(format!(
            "Too many items: the limit is {MAX_ENTRIES} files and folders per disc."
        ));
    }
    let mut built = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.disc_path.trim().is_empty() {
            return Err("An entry has an empty disc path.".to_string());
        }
        if entry.disc_path.len() > 4096
            || entry.source_path.as_deref().is_some_and(|p| p.len() > 4096)
        {
            return Err("An entry path is unreasonably long.".to_string());
        }
        if entry.is_directory {
            built.push(IsoEntry::directory(entry.disc_path.clone()));
        } else {
            let source = entry
                .source_path
                .as_deref()
                .ok_or_else(|| format!("File entry {:?} has no source path.", entry.disc_path))?;
            built.push(IsoEntry::file(
                PathBuf::from(source),
                entry.disc_path.clone(),
            ));
        }
    }
    Ok(built)
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// All media types with their capacity presets, straight from
/// `virtualburn-core`. The frontend hardcodes none of this.
#[tauri::command]
fn get_media_options() -> Vec<MediaOptionDto> {
    MediaType::all()
        .iter()
        .map(|media| MediaOptionDto {
            id: media.id().to_string(),
            label: media.label().to_string(),
            family: match media.family() {
                MediaFamily::Cd => "CD".to_string(),
                MediaFamily::Dvd => "DVD".to_string(),
            },
            rewritable: media.is_rewritable(),
            default_preset_id: media.default_preset().id.to_string(),
            presets: media.presets().iter().map(PresetDto::from).collect(),
        })
        .collect()
}

/// Expand user-picked paths into disc entries.
///
/// Files land at the disc root under their basename. Folders become a
/// top-level disc directory named after the folder, expanded recursively,
/// including empty subdirectories as directory entries.
///
/// Symlinks are not followed: any symlink encountered (picked directly or
/// found inside a folder) is a clear error rather than a silent skip, so
/// the user knows exactly what did not make it onto the disc and link
/// cycles can never cause runaway recursion. Total entries are capped at
/// [`MAX_ENTRIES`].
#[tauri::command]
async fn inspect_paths(paths: Vec<String>) -> Result<Vec<EntryDto>, String> {
    // Walking a large tree must not block the UI thread.
    tauri::async_runtime::spawn_blocking(move || inspect_paths_blocking(paths))
        .await
        .map_err(|e| format!("Path inspection task failed: {e}"))?
}

fn inspect_paths_blocking(paths: Vec<String>) -> Result<Vec<EntryDto>, String> {
    if paths.is_empty() {
        return Err("No paths were provided.".to_string());
    }
    if paths.len() > MAX_ENTRIES {
        return Err(format!(
            "Too many paths: the limit is {MAX_ENTRIES} per disc."
        ));
    }
    let mut entries: Vec<EntryDto> = Vec::new();
    for raw in &paths {
        let path = Path::new(raw);
        let metadata =
            fs::symlink_metadata(path).map_err(|e| format!("Cannot access {raw:?}: {e}"))?;
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "Symbolic links are not supported: {raw:?}. Add the real file or folder instead."
            ));
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .ok_or_else(|| format!("Cannot determine a disc name for {raw:?}."))?;
        if metadata.is_dir() {
            walk_directory(path, &name, &mut entries)?;
        } else if metadata.is_file() {
            push_entry(
                &mut entries,
                EntryDto {
                    source_path: Some(raw.clone()),
                    disc_path: name,
                    size_bytes: metadata.len(),
                    is_directory: false,
                },
            )?;
        } else {
            return Err(format!("Not a regular file or folder: {raw:?}"));
        }
    }
    Ok(entries)
}

fn push_entry(entries: &mut Vec<EntryDto>, entry: EntryDto) -> Result<(), String> {
    if entries.len() >= MAX_ENTRIES {
        return Err(format!(
            "Too many items: the limit is {MAX_ENTRIES} files and folders per disc."
        ));
    }
    entries.push(entry);
    Ok(())
}

fn walk_directory(
    dir: &Path,
    disc_prefix: &str,
    entries: &mut Vec<EntryDto>,
) -> Result<(), String> {
    push_entry(
        entries,
        EntryDto {
            source_path: Some(dir.to_string_lossy().into_owned()),
            disc_path: disc_prefix.to_string(),
            size_bytes: 0,
            is_directory: true,
        },
    )?;

    let read_dir =
        fs::read_dir(dir).map_err(|e| format!("Cannot read folder {:?}: {e}", dir.display()))?;
    // Sort by file name so the disc layout is deterministic.
    let mut children: Vec<PathBuf> = Vec::new();
    for child in read_dir {
        let child = child.map_err(|e| format!("Cannot read folder {:?}: {e}", dir.display()))?;
        children.push(child.path());
    }
    children.sort_by_key(|p| {
        p.file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default()
    });

    for child in children {
        let metadata = fs::symlink_metadata(&child)
            .map_err(|e| format!("Cannot access {:?}: {e}", child.display()))?;
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "Symbolic links are not supported: {:?}. Remove the link or add the real file or folder instead.",
                child.display()
            ));
        }
        let name = child
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .ok_or_else(|| format!("Cannot determine a disc name for {:?}.", child.display()))?;
        let disc_path = format!("{disc_prefix}/{name}");
        if metadata.is_dir() {
            walk_directory(&child, &disc_path, entries)?;
        } else if metadata.is_file() {
            push_entry(
                entries,
                EntryDto {
                    source_path: Some(child.to_string_lossy().into_owned()),
                    disc_path,
                    size_bytes: metadata.len(),
                    is_directory: false,
                },
            )?;
        } else {
            return Err(format!(
                "Not a regular file or folder: {:?}",
                child.display()
            ));
        }
    }
    Ok(())
}

/// Real size estimate from the ISO engine. Over-capacity is reported as
/// `fits: false` in an `Ok` result, not an error.
#[tauri::command]
async fn estimate_iso(
    entries: Vec<EntryDto>,
    media_type: String,
    preset_id: Option<String>,
    custom_sectors: Option<u64>,
    volume_label: String,
) -> Result<EstimateDto, String> {
    // Planning stats every source file; keep it off the UI thread.
    tauri::async_runtime::spawn_blocking(move || {
        let options = build_options(
            &media_type,
            preset_id.as_deref(),
            custom_sectors,
            &volume_label,
        )?;
        let iso_entries = build_entries(&entries)?;
        iso_engine::estimate(&iso_entries, &options)
            .map(EstimateDto::from)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("Estimate task failed: {e}"))?
}

/// Create the ISO image, emitting `iso-progress` events with real byte and
/// sector counts from the engine as it writes.
#[tauri::command]
async fn create_iso(
    app: tauri::AppHandle,
    entries: Vec<EntryDto>,
    media_type: String,
    preset_id: Option<String>,
    custom_sectors: Option<u64>,
    volume_label: String,
    output_path: String,
) -> Result<EstimateDto, String> {
    if entries.is_empty() {
        return Err("Add at least one file or folder before creating an ISO.".to_string());
    }
    let output = PathBuf::from(&output_path);
    let is_iso = output
        .extension()
        .map(|ext| ext.eq_ignore_ascii_case("iso"))
        .unwrap_or(false);
    if !is_iso {
        return Err("Output file must have a .iso extension.".to_string());
    }
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() && !parent.is_dir() {
            return Err(format!(
                "Output folder does not exist: {:?}",
                parent.display()
            ));
        }
    }
    // Validate media/preset/label before spawning any work.
    let options = build_options(
        &media_type,
        preset_id.as_deref(),
        custom_sectors,
        &volume_label,
    )?;
    let iso_entries = build_entries(&entries)?;
    if CREATE_IN_PROGRESS
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("An ISO is already being created.".to_string());
    }

    let result = tauri::async_runtime::spawn_blocking(move || {
        // Throttle progress events: the engine reports per 64 KiB chunk,
        // which would flood the webview on a DVD-sized image. Emit on
        // file change, >=0.1% progress, every 100 ms, and at the end.
        let mut last_emit: Option<Instant> = None;
        let mut last_percent: f64 = -1.0;
        let mut last_file: Option<String> = None;
        let mut on_progress = |progress: iso_engine::IsoProgress| {
            let percent = if progress.total_bytes > 0 {
                (progress.bytes_written as f64 / progress.total_bytes as f64 * 100.0)
                    .clamp(0.0, 100.0)
            } else {
                0.0
            };
            let now = Instant::now();
            let due = last_emit.is_none()
                || progress.bytes_written >= progress.total_bytes
                || progress.current_file != last_file
                || percent - last_percent >= 0.1
                || last_emit.is_some_and(|t| now.duration_since(t) >= Duration::from_millis(100));
            if !due {
                return;
            }
            last_emit = Some(now);
            last_percent = percent;
            last_file = progress.current_file.clone();
            // A failed emit (window closed) must not fail the burn.
            let _ = app.emit(
                "iso-progress",
                IsoProgressDto {
                    bytes_written: progress.bytes_written,
                    total_bytes: progress.total_bytes,
                    sectors_written: progress.sectors_written,
                    total_sectors: progress.total_sectors,
                    current_file: progress.current_file,
                    percent,
                },
            );
        };
        iso_engine::create_iso(&iso_entries, &options, &output, &mut on_progress)
            .map(EstimateDto::from)
            .map_err(|e| e.to_string())
    })
    .await;
    CREATE_IN_PROGRESS.store(false, Ordering::SeqCst);
    result.map_err(|e| format!("ISO creation task failed: {e}"))?
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            get_media_options,
            inspect_paths,
            estimate_iso,
            create_iso
        ])
        .run(tauri::generate_context!())
        .expect("error while running VirtualBurn");
}
