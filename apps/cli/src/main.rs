//! VirtualBurn command-line interface.
//!
//! Phase 1 commands: list media presets, estimate an ISO image size, and
//! create an ISO 9660 + Joliet image. There is no virtual drive yet; this
//! CLI only writes image files. Argument parsing is manual (zero
//! dependencies beyond the workspace crates).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use iso_engine::{create_iso, estimate, IsoEntry, IsoOptions};
use virtualburn_core::{format_bytes, MediaDefinition, MediaType};

const MAIN_HELP: &str = "\
VirtualBurn — create ISO 9660 + Joliet disc images sized for CD/DVD media.
(Phase 1: image creation only; no virtual drive yet.)

USAGE:
    virtualburn <command> [options]

COMMANDS:
    presets     List media types and capacity presets
    estimate    Estimate the size of an image without writing it
    create      Create an ISO image

Run `virtualburn <command> --help` for command options.
";

const PRESETS_HELP: &str = "\
USAGE:
    virtualburn presets

Lists every media type with its capacity presets (sectors and bytes).
";

const CREATE_HELP: &str = "\
USAGE:
    virtualburn create --input <path> [--input <path> ...] --output <path.iso> [options]

OPTIONS:
    --input <path>            File or directory to put on the disc (repeatable).
                              A directory's contents go at the disc root,
                              recursively, including empty directories.
                              A file goes at the disc root under its file name.
    --output <path.iso>       Where to write the image (written atomically).
    --media <id>              Media type: cd-r, cd-rw, dvd-r, dvd+r, dvd-rw,
                              dvd+rw (default: cd-r).
    --preset <id>             Capacity preset for the media type, e.g. cd-650,
                              cd-700, dvd-r-sl, dvd+r-sl (default: the media
                              type's default preset). See `virtualburn presets`.
    --capacity-sectors <n>    Custom capacity in 2048-byte sectors, instead of
                              a preset.
    --label <text>            Volume label (default: output file name stem).
    --force                   Overwrite the output file if it already exists.
                              Without --force, create refuses to overwrite.
    -h, --help                Show this help.

Progress is reported on stderr; the final summary goes to stdout.
";

const ESTIMATE_HELP: &str = "\
USAGE:
    virtualburn estimate --input <path> [--input <path> ...] [options]

OPTIONS:
    --input <path>            File or directory to put on the disc (repeatable).
                              Same meaning as for `create`.
    --media <id>              Media type (default: cd-r).
    --preset <id>             Capacity preset (default: media default preset).
    --capacity-sectors <n>    Custom capacity in sectors, instead of a preset.
    --label <text>            Volume label (default: VIRTUALBURN).
    -h, --help                Show this help.

Prints total sectors/bytes, overhead, capacity, and whether the image
fits. Exits non-zero when the image does not fit.
";

#[derive(Debug, Default)]
struct ImageArgs {
    inputs: Vec<PathBuf>,
    output: Option<PathBuf>,
    media_id: Option<String>,
    preset_id: Option<String>,
    capacity_sectors: Option<u64>,
    label: Option<String>,
    force: bool,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::from(1)
        }
    }
}

fn run(args: &[String]) -> Result<ExitCode, String> {
    let Some(command) = args.first() else {
        print!("{MAIN_HELP}");
        return Ok(ExitCode::SUCCESS);
    };
    match command.as_str() {
        "-h" | "--help" | "help" => {
            print!("{MAIN_HELP}");
            Ok(ExitCode::SUCCESS)
        }
        "--version" | "-V" => {
            println!("virtualburn {}", env!("CARGO_PKG_VERSION"));
            Ok(ExitCode::SUCCESS)
        }
        "presets" => {
            if args[1..].iter().any(|a| a == "-h" || a == "--help") {
                print!("{PRESETS_HELP}");
                return Ok(ExitCode::SUCCESS);
            }
            if args.len() > 1 {
                return Err(format!(
                    "presets takes no arguments (got '{}'); see `virtualburn presets --help`",
                    args[1]
                ));
            }
            print_presets();
            Ok(ExitCode::SUCCESS)
        }
        "create" => {
            if args[1..].iter().any(|a| a == "-h" || a == "--help") {
                print!("{CREATE_HELP}");
                return Ok(ExitCode::SUCCESS);
            }
            let parsed = parse_image_args(&args[1..], true)?;
            cmd_create(&parsed)
        }
        "estimate" => {
            if args[1..].iter().any(|a| a == "-h" || a == "--help") {
                print!("{ESTIMATE_HELP}");
                return Ok(ExitCode::SUCCESS);
            }
            let parsed = parse_image_args(&args[1..], false)?;
            cmd_estimate(&parsed)
        }
        other => Err(format!("unknown command '{other}'\n\n{MAIN_HELP}")),
    }
}

fn print_presets() {
    for media in MediaType::all() {
        let kind = if media.is_rewritable() {
            "rewritable"
        } else {
            "write-once"
        };
        println!("{} ({}, {})", media.label(), media.id(), kind);
        for preset in media.presets() {
            let default_marker = if preset.id == media.default_preset().id {
                " (default)"
            } else {
                ""
            };
            println!(
                "    {:<10} {:<32} {:>10} sectors  {}{}",
                preset.id,
                preset.label,
                preset.sectors,
                format_bytes(preset.bytes()),
                default_marker
            );
        }
    }
}

/// Parse `--flag value` and `--flag=value` forms for create/estimate.
fn parse_image_args(args: &[String], require_output: bool) -> Result<ImageArgs, String> {
    let mut parsed = ImageArgs::default();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let (flag, inline_value) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_string())),
            _ => (arg.as_str(), None),
        };
        let mut take_value = |flag: &str| -> Result<String, String> {
            if let Some(value) = &inline_value {
                return Ok(value.clone());
            }
            index += 1;
            args.get(index)
                .cloned()
                .ok_or_else(|| format!("option {flag} needs a value"))
        };
        match flag {
            "--input" => parsed.inputs.push(PathBuf::from(take_value(flag)?)),
            "--output" => parsed.output = Some(PathBuf::from(take_value(flag)?)),
            "--media" => parsed.media_id = Some(take_value(flag)?),
            "--preset" => parsed.preset_id = Some(take_value(flag)?),
            "--label" => parsed.label = Some(take_value(flag)?),
            "--force" => {
                if inline_value.is_some() {
                    return Err("--force takes no value".to_string());
                }
                parsed.force = true;
            }
            "--capacity-sectors" => {
                let value = take_value(flag)?;
                parsed.capacity_sectors = Some(value.parse::<u64>().map_err(|_| {
                    format!("--capacity-sectors needs a whole number, got '{value}'")
                })?);
            }
            other => {
                return Err(format!(
                    "unknown option '{other}'; see `virtualburn {} --help`",
                    if require_output { "create" } else { "estimate" }
                ))
            }
        }
        index += 1;
    }
    if parsed.inputs.is_empty() {
        return Err("at least one --input is required".to_string());
    }
    if require_output && parsed.output.is_none() {
        return Err("--output is required for create".to_string());
    }
    if !require_output && parsed.output.is_some() {
        return Err("estimate does not take --output".to_string());
    }
    if !require_output && parsed.force {
        return Err("estimate does not take --force".to_string());
    }
    if parsed.preset_id.is_some() && parsed.capacity_sectors.is_some() {
        return Err("--preset and --capacity-sectors cannot be combined".to_string());
    }
    Ok(parsed)
}

fn resolve_media(args: &ImageArgs) -> Result<MediaDefinition, String> {
    let media = match &args.media_id {
        Some(id) => MediaType::from_id(id).ok_or_else(|| {
            format!(
                "unknown media '{id}' (known: {})",
                MediaType::all()
                    .iter()
                    .map(|m| m.id())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?,
        None => MediaType::CdR,
    };
    if let Some(sectors) = args.capacity_sectors {
        MediaDefinition::custom(media, sectors).map_err(|err| err.to_string())
    } else {
        let preset_id = args
            .preset_id
            .as_deref()
            .unwrap_or_else(|| media.default_preset().id);
        MediaDefinition::from_preset(media, preset_id).map_err(|err| err.to_string())
    }
}

/// Expand `--input` paths into disc entries. Directory contents land at
/// the disc root (recursively, empty directories preserved); files land
/// at the root under their file name.
fn collect_entries(inputs: &[PathBuf]) -> Result<Vec<IsoEntry>, String> {
    let mut entries = Vec::new();
    for input in inputs {
        let metadata = std::fs::metadata(input)
            .map_err(|_| format!("input not found: '{}'", input.display()))?;
        if metadata.is_dir() {
            let before = entries.len();
            collect_directory(input, Path::new(""), &mut entries)?;
            if entries.len() == before {
                return Err(format!("input directory is empty: '{}'", input.display()));
            }
        } else if metadata.is_file() {
            let name = input
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .ok_or_else(|| format!("input file has no file name: '{}'", input.display()))?;
            entries.push(IsoEntry::file(input.clone(), name));
        } else {
            return Err(format!(
                "input is neither a file nor a directory: '{}'",
                input.display()
            ));
        }
    }
    Ok(entries)
}

fn collect_directory(
    dir: &Path,
    disc_prefix: &Path,
    entries: &mut Vec<IsoEntry>,
) -> Result<(), String> {
    let mut children: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|err| format!("cannot read directory '{}': {err}", dir.display()))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<_, _>>()
        .map_err(|err| format!("cannot read directory '{}': {err}", dir.display()))?;
    children.sort();
    for child in children {
        let name = child
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let disc_path = disc_prefix.join(&name);
        let disc_path_string = disc_path.to_string_lossy().replace('\\', "/");
        // symlink_metadata so symlinked directories are not followed into
        // possible loops; symlinks to files are copied as files.
        let link_metadata = std::fs::symlink_metadata(&child)
            .map_err(|err| format!("cannot stat '{}': {err}", child.display()))?;
        if link_metadata.file_type().is_symlink() {
            let target = std::fs::metadata(&child)
                .map_err(|_| format!("broken symlink: '{}'", child.display()))?;
            if target.is_dir() {
                return Err(format!(
                    "symlinked directories are not followed: '{}'",
                    child.display()
                ));
            }
            entries.push(IsoEntry::file(child, disc_path_string));
        } else if link_metadata.is_dir() {
            entries.push(IsoEntry::directory(disc_path_string));
            collect_directory(&child, &disc_path, entries)?;
        } else if link_metadata.is_file() {
            entries.push(IsoEntry::file(child, disc_path_string));
        } else {
            return Err(format!("unsupported special file: '{}'", child.display()));
        }
    }
    Ok(())
}

fn build_options(args: &ImageArgs, default_label: &str) -> Result<IsoOptions, String> {
    Ok(IsoOptions {
        volume_label: args
            .label
            .clone()
            .unwrap_or_else(|| default_label.to_string()),
        media: resolve_media(args)?,
    })
}

fn cmd_estimate(args: &ImageArgs) -> Result<ExitCode, String> {
    let entries = collect_entries(&args.inputs)?;
    let options = build_options(args, "VIRTUALBURN")?;
    let estimate = estimate(&entries, &options).map_err(|err| err.to_string())?;
    println!(
        "Media:         {} ({})",
        options.media.media_type().label(),
        options.media.media_type().id()
    );
    println!("Volume label:  {}", options.volume_label);
    println!("Entries:       {}", entries.len());
    println!("File data:     {}", format_bytes(estimate.file_bytes));
    println!(
        "Image size:    {} sectors ({})",
        estimate.total_sectors,
        format_bytes(estimate.total_bytes)
    );
    println!("Overhead:      {} sectors", estimate.overhead_sectors);
    println!(
        "Capacity:      {} sectors ({})",
        estimate.capacity_sectors,
        format_bytes(estimate.capacity_bytes)
    );
    if estimate.fits {
        let percent = estimate.total_sectors as f64 * 100.0 / estimate.capacity_sectors as f64;
        println!("Fits:          yes ({percent:.1}% of capacity)");
        Ok(ExitCode::SUCCESS)
    } else {
        println!(
            "Fits:          no (over by {} / {} bytes)",
            format_bytes(estimate.over_by_bytes),
            estimate.over_by_bytes
        );
        eprintln!("error: image does not fit on the selected media");
        Ok(ExitCode::from(1))
    }
}

fn cmd_create(args: &ImageArgs) -> Result<ExitCode, String> {
    let output = args.output.clone().expect("checked in parse_image_args");
    if output.exists() && !args.force {
        return Err(format!(
            "output '{}' already exists; pass --force to overwrite it",
            output.display()
        ));
    }
    let entries = collect_entries(&args.inputs)?;
    let default_label = output
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .filter(|stem| !stem.trim().is_empty())
        .unwrap_or_else(|| "VIRTUALBURN".to_string());
    let options = build_options(args, &default_label)?;

    let mut last_percent: i64 = -1;
    let mut last_file: Option<String> = None;
    let estimate = create_iso(&entries, &options, &output, &mut |progress| {
        let percent = if progress.total_bytes == 0 {
            100
        } else {
            (progress.bytes_written * 100 / progress.total_bytes) as i64
        };
        if percent != last_percent || progress.current_file != last_file {
            last_percent = percent;
            last_file = progress.current_file.clone();
            match &progress.current_file {
                Some(file) => eprint!(
                    "\r  {percent:>3}%  sector {}/{}  {file}          ",
                    progress.sectors_written, progress.total_sectors
                ),
                None => eprint!(
                    "\r  {percent:>3}%  sector {}/{}          ",
                    progress.sectors_written, progress.total_sectors
                ),
            }
        }
    })
    .map_err(|err| {
        eprintln!();
        err.to_string()
    })?;
    eprintln!();

    let percent = estimate.total_sectors as f64 * 100.0 / estimate.capacity_sectors as f64;
    println!("Created {}", output.display());
    println!(
        "  Media:  {} ({}), label \"{}\"",
        options.media.media_type().label(),
        options.media.media_type().id(),
        options.volume_label
    );
    println!(
        "  Size:   {} sectors ({}) of {} sectors capacity ({percent:.1}%)",
        estimate.total_sectors,
        format_bytes(estimate.total_bytes),
        estimate.capacity_sectors
    );
    println!(
        "  Files:  {} bytes of file data, {} sectors overhead",
        estimate.file_bytes, estimate.overhead_sectors
    );
    Ok(ExitCode::SUCCESS)
}
