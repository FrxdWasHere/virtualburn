//! VirtualBurn command-line interface.
//!
//! Commands: list media presets, estimate an ISO image size, create an
//! ISO 9660 + Joliet image, and `emulate` — a scripted Phase 3 MMC
//! emulator burn session with a human-readable CDB trace. There is no
//! Windows virtual drive yet (Phase 4); the emulator is user-mode only.
//! Argument parsing is manual (zero dependencies beyond the workspace
//! crates).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use iso_engine::{create_iso, estimate, IsoEntry, IsoOptions};
use mmc_emulator::{trace_line, MmcDrive};
use scsi_emulator::Response;
use virtualburn_core::{format_bytes, MediaDefinition, MediaType, SECTOR_SIZE};

const MAIN_HELP: &str = "\
VirtualBurn — create ISO 9660 + Joliet disc images sized for CD/DVD media,
and demo the Phase 3 SCSI/MMC emulator. (No Windows virtual drive yet;
that is Phase 4.)

USAGE:
    virtualburn <command> [options]

COMMANDS:
    presets     List media types and capacity presets
    estimate    Estimate the size of an image without writing it
    create      Create an ISO image
    emulate     Scripted MMC emulator burn session with CDB trace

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

const EMULATE_HELP: &str = "\
USAGE:
    virtualburn emulate --output <disc.vb> [options]

Runs a scripted burn session against the Phase 3 MMC emulator: inserts
blank media, probes identity/configuration/disc/track state, writes demo
sectors with WRITE (10), synchronizes, finalizes, reads back and
verifies, then ejects. Every CDB and response is printed as a trace
line — the same opt-in trace format Phase 5 bug reports will attach.
The backing file (plus its .vbmeta.json sidecar) is left on disk.

OPTIONS:
    --output <disc.vb>        Backing file for the virtual disc (required).
    --media <id>              Media type: cd-r, cd-rw, dvd-r, dvd+r, dvd-rw,
                              dvd+rw (default: cd-r).
    --preset <id>             Capacity preset (default: media default).
    --capacity-sectors <n>    Custom capacity in sectors, instead of a preset.
    --sectors <n>             Demo data sectors to burn (default: 64).
    --image <file.iso>        Burn this image file sector-by-sector instead
                              of demo data (size must be a whole number of
                              2048-byte sectors and fit the media).
    --force                   Overwrite the backing file/sidecar if present.
    -h, --help                Show this help.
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
        "emulate" => {
            if args[1..].iter().any(|a| a == "-h" || a == "--help") {
                print!("{EMULATE_HELP}");
                return Ok(ExitCode::SUCCESS);
            }
            cmd_emulate(&args[1..])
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

/// One scripted CDB against the emulator, printed as a trace line.
fn traced(drive: &mut MmcDrive, cdb: &[u8], data_out: &[u8]) -> Response {
    let response = drive.execute(cdb, data_out);
    println!("  {}", trace_line(cdb, data_out.len(), &response));
    response
}

fn cdb10(opcode: u8) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = opcode;
    cdb
}

fn cmd_emulate(args: &[String]) -> Result<ExitCode, String> {
    let mut image_args = ImageArgs::default();
    let mut demo_sectors: u64 = 64;
    let mut sectors_given = false;
    let mut image_path: Option<PathBuf> = None;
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
            "--output" => image_args.output = Some(PathBuf::from(take_value(flag)?)),
            "--media" => image_args.media_id = Some(take_value(flag)?),
            "--preset" => image_args.preset_id = Some(take_value(flag)?),
            "--force" => {
                if inline_value.is_some() {
                    return Err("--force takes no value".to_string());
                }
                image_args.force = true;
            }
            "--image" => image_path = Some(PathBuf::from(take_value(flag)?)),
            "--capacity-sectors" => {
                let value = take_value(flag)?;
                image_args.capacity_sectors = Some(value.parse::<u64>().map_err(|_| {
                    format!("--capacity-sectors needs a whole number, got '{value}'")
                })?);
            }
            "--sectors" => {
                sectors_given = true;
                let value = take_value(flag)?;
                demo_sectors = value
                    .parse::<u64>()
                    .map_err(|_| format!("--sectors needs a whole number, got '{value}'"))?;
            }
            other => {
                return Err(format!(
                    "unknown option '{other}'; see `virtualburn emulate --help`"
                ))
            }
        }
        index += 1;
    }
    let output = image_args
        .output
        .clone()
        .ok_or_else(|| "--output is required for emulate".to_string())?;
    if image_args.preset_id.is_some() && image_args.capacity_sectors.is_some() {
        return Err("--preset and --capacity-sectors cannot be combined".to_string());
    }
    if demo_sectors == 0 {
        return Err("--sectors must be at least 1".to_string());
    }
    if sectors_given && image_path.is_some() {
        return Err("--sectors and --image cannot be combined".to_string());
    }
    if let Some(path) = &image_path {
        // Never let --force delete the source image.
        let same = match (std::fs::canonicalize(path), std::fs::canonicalize(&output)) {
            (Ok(a), Ok(b)) => a == b,
            _ => path == &output,
        };
        if same {
            return Err("--output must differ from --image".to_string());
        }
    }
    let media = resolve_media(&image_args)?;
    // Stream the image; a DVD image must not be loaded into RAM.
    let mut image_file: Option<std::fs::File> = match &image_path {
        Some(path) => {
            let file = std::fs::File::open(path)
                .map_err(|err| format!("cannot read image '{}': {err}", path.display()))?;
            let len = file
                .metadata()
                .map_err(|err| format!("cannot stat image '{}': {err}", path.display()))?
                .len();
            if len == 0 || len % SECTOR_SIZE != 0 {
                return Err(format!(
                    "image '{}' is {len} bytes, not a whole number of {SECTOR_SIZE}-byte sectors",
                    path.display()
                ));
            }
            demo_sectors = len / SECTOR_SIZE;
            Some(file)
        }
        None => None,
    };
    if demo_sectors > media.capacity_sectors() {
        return Err(format!(
            "--sectors {demo_sectors} exceeds media capacity of {} sectors",
            media.capacity_sectors()
        ));
    }
    if output.exists() {
        if !image_args.force {
            return Err(format!(
                "backing file '{}' already exists; pass --force to overwrite it",
                output.display()
            ));
        }
        std::fs::remove_file(&output)
            .map_err(|err| format!("cannot remove '{}': {err}", output.display()))?;
        let mut sidecar = output.as_os_str().to_os_string();
        sidecar.push(".vbmeta.json");
        let _ = std::fs::remove_file(PathBuf::from(sidecar));
    }

    println!(
        "VirtualBurn MMC emulator demo — {} media, {} sectors capacity, burning {demo_sectors} sectors",
        media.media_type().label(),
        media.capacity_sectors()
    );
    println!("Backing file: {}", output.display());
    let mut drive = MmcDrive::new();

    println!("[empty drive]");
    traced(&mut drive, &[0x00; 6], &[]); // TEST UNIT READY -> medium not present
    let mut inquiry = [0u8; 6];
    inquiry[0] = 0x12;
    inquiry[4] = 36;
    let response = traced(&mut drive, &inquiry, &[]);
    if response.data_in.len() >= 36 {
        let vendor = String::from_utf8_lossy(&response.data_in[8..16]);
        let product = String::from_utf8_lossy(&response.data_in[16..32]);
        let revision = String::from_utf8_lossy(&response.data_in[32..36]);
        println!(
            "    INQUIRY: vendor={} product={} revision={}",
            vendor.trim(),
            product.trim(),
            revision.trim()
        );
    }

    println!("[insert blank {}]", media.media_type().label());
    drive
        .insert_blank(&output, media)
        .map_err(|err| err.to_string())?;
    traced(&mut drive, &[0x00; 6], &[]); // unit attention: medium may have changed
    let mut request_sense = [0u8; 6];
    request_sense[0] = 0x03;
    request_sense[4] = 18;
    traced(&mut drive, &request_sense, &[]);
    traced(&mut drive, &[0x00; 6], &[]); // now ready

    let mut get_config = cdb10(0x46);
    get_config[8] = 0xFF;
    get_config[7] = 0x0F; // allocation 4095
    let response = traced(&mut drive, &get_config, &[]);
    if response.data_in.len() >= 8 {
        let profile = u16::from_be_bytes([response.data_in[6], response.data_in[7]]);
        println!("    GET CONFIGURATION: current profile {profile:04X}h");
    }

    let mut disc_info = cdb10(0x51);
    disc_info[8] = 34;
    let response = traced(&mut drive, &disc_info, &[]);
    if response.data_in.len() >= 3 {
        println!(
            "    READ DISC INFORMATION: disc status {} (0=empty), erasable={}",
            response.data_in[2] & 0x03,
            response.data_in[2] & 0x10 != 0
        );
    }
    let mut track_info = cdb10(0x52);
    track_info[1] = 0x01; // by track number
    track_info[5] = 0xFF; // invisible track
    track_info[8] = 48;
    let response = traced(&mut drive, &track_info, &[]);
    if response.data_in.len() >= 20 {
        let nwa = u32::from_be_bytes(response.data_in[12..16].try_into().unwrap());
        let free = u32::from_be_bytes(response.data_in[16..20].try_into().unwrap());
        println!("    READ TRACK INFORMATION: next writable address {nwa}, free blocks {free}");
    }

    println!("[burn]");
    traced(&mut drive, &cdb10(0x54), &[]); // SEND OPC INFORMATION (no-op)
    let chunk_sectors: u64 = 16;
    let mut lba: u64 = 0;
    while lba < demo_sectors {
        let blocks = chunk_sectors.min(demo_sectors - lba);
        let data = match &mut image_file {
            Some(file) => {
                use std::io::Read as _;
                let mut data = vec![0u8; (blocks * SECTOR_SIZE) as usize];
                file.read_exact(&mut data)
                    .map_err(|err| format!("cannot read image at LBA {lba}: {err}"))?;
                data
            }
            None => {
                let mut data = vec![0u8; (blocks * SECTOR_SIZE) as usize];
                for sector in 0..blocks {
                    let fill = ((lba + sector) % 251) as u8;
                    let start = (sector * SECTOR_SIZE) as usize;
                    data[start..start + SECTOR_SIZE as usize].fill(fill);
                }
                data
            }
        };
        let mut write = cdb10(0x2A);
        write[2..6].copy_from_slice(&(lba as u32).to_be_bytes());
        write[7..9].copy_from_slice(&(blocks as u16).to_be_bytes());
        let response = traced(&mut drive, &write, &data);
        if !response.is_good() {
            return Err(format!("WRITE (10) at LBA {lba} failed"));
        }
        lba += blocks;
    }
    traced(&mut drive, &cdb10(0x35), &[]); // SYNCHRONIZE CACHE
    let mut close = cdb10(0x5B);
    close[2] = 3; // finalize disc
    traced(&mut drive, &close, &[]);

    println!("[verify]");
    let response = traced(&mut drive, &disc_info, &[]);
    if response.data_in.len() >= 3 {
        println!(
            "    READ DISC INFORMATION: disc status {} (2=complete)",
            response.data_in[2] & 0x03
        );
    }
    // Read back every burned sector in chunks and compare.
    let mut verified = true;
    {
        use std::io::{Read as _, Seek as _, SeekFrom};
        if let Some(file) = &mut image_file {
            file.seek(SeekFrom::Start(0))
                .map_err(|err| format!("cannot rewind image: {err}"))?;
        }
        let mut read_lba: u64 = 0;
        while read_lba < demo_sectors {
            let blocks = 256u64.min(demo_sectors - read_lba);
            let mut read = cdb10(0x28);
            read[2..6].copy_from_slice(&(read_lba as u32).to_be_bytes());
            read[7..9].copy_from_slice(&(blocks as u16).to_be_bytes());
            let response = traced(&mut drive, &read, &[]);
            let chunk_ok = response.is_good()
                && response.data_in.len() as u64 == blocks * SECTOR_SIZE
                && match &mut image_file {
                    Some(file) => {
                        let mut expected = vec![0u8; response.data_in.len()];
                        file.read_exact(&mut expected).is_ok() && response.data_in == expected
                    }
                    None => response
                        .data_in
                        .chunks_exact(SECTOR_SIZE as usize)
                        .enumerate()
                        .all(|(offset, bytes)| {
                            bytes
                                .iter()
                                .all(|b| *b == ((read_lba as usize + offset) % 251) as u8)
                        }),
                };
            if !chunk_ok {
                verified = false;
                break;
            }
            read_lba += blocks;
        }
    }
    println!(
        "    READ (10) read-back: {}",
        if verified {
            "byte-identical"
        } else {
            "MISMATCH"
        }
    );
    if !verified {
        return Err("read-back verification failed".to_string());
    }
    // Writing to a finalized disc must be refused (write protected).
    let mut write = cdb10(0x2A);
    write[8] = 1;
    traced(&mut drive, &write, &vec![0u8; SECTOR_SIZE as usize]);

    println!("[eject]");
    drive.eject().map_err(|err| err.to_string())?;
    traced(&mut drive, &[0x00; 6], &[]); // unit attention: medium changed
    let mut request_sense = [0u8; 6];
    request_sense[0] = 0x03;
    request_sense[4] = 18;
    traced(&mut drive, &request_sense, &[]);
    let mut gesn = cdb10(0x4A);
    gesn[1] = 1; // polled
    gesn[4] = 0x10; // media class
    gesn[8] = 8;
    traced(&mut drive, &gesn, &[]);
    traced(&mut drive, &[0x00; 6], &[]); // unit attention again

    let snapshot = drive.snapshot();
    println!(
        "Done. Snapshot: media_present={} ejected={} state={:?}",
        snapshot.media_present, snapshot.ejected_media_present, snapshot.state
    );
    println!(
        "Finalized virtual disc left at {} ({} sectors written).",
        output.display(),
        demo_sectors
    );
    Ok(ExitCode::SUCCESS)
}
