//! End-to-end proof: generate an ISO with iso-engine, burn it
//! sector-by-sector through the MMC emulator into the backend,
//! finalize, and check the backing file holds the image byte-for-byte.
//! The same flow is validated externally with the independent pycdlib
//! reader (see docs/mmc-emulator.md); this test keeps the Rust side
//! green in CI on any OS.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use iso_engine::{create_iso, IsoEntry, IsoOptions};
use mmc_emulator::MmcDrive;
use virtualburn_core::{MediaDefinition, MediaType, SECTOR_SIZE};

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "virtualburn-e2e-burn-{}-{unique}",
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

fn cdb10(opcode: u8) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = opcode;
    cdb
}

#[test]
fn iso_burned_through_emulator_is_byte_identical() {
    let dir = TempDir::new();
    // Source tree: nested dirs, a Unicode name, an empty file, a blob
    // spanning several sectors.
    let src = dir.0.join("src");
    std::fs::create_dir_all(src.join("nested/deeper")).unwrap();
    let readme = src.join("README.txt");
    std::fs::write(&readme, b"VirtualBurn Phase 3 end-to-end burn proof.\n").unwrap();
    let unicode = src.join("Résumé — final version (2026).txt");
    std::fs::write(&unicode, "unicode name content\n".repeat(50)).unwrap();
    let blob = src.join("nested/deeper/blob.bin");
    let blob_data: Vec<u8> = (0..200 * 1024u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&blob, &blob_data).unwrap();
    let empty = src.join("empty.txt");
    std::fs::write(&empty, b"").unwrap();

    let media = MediaDefinition::custom(MediaType::CdR, 1000).unwrap();
    let iso_path = dir.0.join("source.iso");
    let entries = vec![
        IsoEntry::file(readme, "README.txt"),
        IsoEntry::file(unicode, "Résumé — final version (2026).txt"),
        IsoEntry::directory("nested"),
        IsoEntry::directory("nested/deeper"),
        IsoEntry::file(blob, "nested/deeper/blob.bin"),
        IsoEntry::file(empty, "empty.txt"),
        IsoEntry::directory("empty folder"),
    ];
    let options = IsoOptions {
        volume_label: "VB PHASE3".to_string(),
        media,
    };
    let estimate = create_iso(&entries, &options, &iso_path, &mut |_| {}).unwrap();
    let iso_bytes = std::fs::read(&iso_path).unwrap();
    assert_eq!(iso_bytes.len() as u64, estimate.total_bytes);
    assert_eq!(iso_bytes.len() as u64 % SECTOR_SIZE, 0);

    // Burn through the emulator: blank CD-R, sequential WRITE (10)
    // chunks, SYNCHRONIZE CACHE, CLOSE TRACK/SESSION finalize.
    let backing = dir.0.join("burned.vb");
    let mut drive = MmcDrive::new();
    drive.insert_blank(&backing, media).unwrap();
    // Consume unit attention.
    let response = drive.execute(&[0x00; 6], &[]);
    assert!(!response.is_good());
    let response = drive.execute(&[0x00; 6], &[]);
    assert!(response.is_good());

    let chunk = 32 * SECTOR_SIZE as usize;
    let mut lba: u32 = 0;
    for piece in iso_bytes.chunks(chunk) {
        let blocks = (piece.len() as u64 / SECTOR_SIZE) as u16;
        let mut write = cdb10(0x2A);
        write[2..6].copy_from_slice(&lba.to_be_bytes());
        write[7..9].copy_from_slice(&blocks.to_be_bytes());
        let response = drive.execute(&write, piece);
        assert!(
            response.is_good(),
            "WRITE at LBA {lba} failed: {response:?}"
        );
        lba += blocks as u32;
    }
    assert_eq!(lba as u64, estimate.total_sectors);
    assert!(drive.execute(&cdb10(0x35), &[]).is_good()); // SYNCHRONIZE CACHE
    let mut close = cdb10(0x5B);
    close[2] = 3; // finalize disc
    assert!(drive.execute(&close, &[]).is_good());

    // Disc reports complete; read-back through READ (10) matches.
    let mut disc_info = cdb10(0x51);
    disc_info[8] = 34;
    let response = drive.execute(&disc_info, &[]);
    assert!(response.is_good());
    assert_eq!(response.data_in[2] & 0x03, 2, "disc status complete");

    let mut read_back = Vec::new();
    let mut read_lba: u32 = 0;
    while (read_lba as u64) < estimate.total_sectors {
        let blocks = 32u16.min((estimate.total_sectors - read_lba as u64) as u16);
        let mut read = cdb10(0x28);
        read[2..6].copy_from_slice(&read_lba.to_be_bytes());
        read[7..9].copy_from_slice(&blocks.to_be_bytes());
        let response = drive.execute(&read, &[]);
        assert!(response.is_good(), "READ at LBA {read_lba} failed");
        read_back.extend_from_slice(&response.data_in);
        read_lba += blocks as u32;
    }
    assert_eq!(read_back, iso_bytes);

    drive.eject().unwrap();
    // The backing file's written extent is the ISO, byte-for-byte.
    let backing_bytes = std::fs::read(&backing).unwrap();
    assert_eq!(&backing_bytes[..iso_bytes.len()], &iso_bytes[..]);
}
