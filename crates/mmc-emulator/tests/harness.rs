//! Phase 3 test harness: scripted CDB sequences against [`MmcDrive`],
//! asserting status, sense triples, and response bytes the way a
//! burning client would observe them. Scenarios mirror
//! `docs/roadmap.md` Phase 3 exit criteria.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use mmc_emulator::{MmcDrive, MmcError};
use scsi_emulator::{Response, Status};
use virtualburn_core::{DiscState, MediaDefinition, MediaType};

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "virtualburn-mmc-harness-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ---------- CDB builders ----------

fn tur() -> [u8; 6] {
    [0x00; 6]
}

fn request_sense(alloc: u8) -> [u8; 6] {
    [0x03, 0, 0, 0, alloc, 0]
}

fn inquiry(evpd: bool, page: u8, alloc: u16) -> [u8; 6] {
    let mut cdb = [0x12, u8::from(evpd), page, 0, 0, 0];
    cdb[3..5].copy_from_slice(&alloc.to_be_bytes());
    cdb
}

fn get_configuration(rt: u8, starting_feature: u16, alloc: u16) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = 0x46;
    cdb[1] = rt;
    cdb[2..4].copy_from_slice(&starting_feature.to_be_bytes());
    cdb[7..9].copy_from_slice(&alloc.to_be_bytes());
    cdb
}

fn gesn(class_bitmap: u8, alloc: u16) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = 0x4A;
    cdb[1] = 1; // polled
    cdb[4] = class_bitmap;
    cdb[7..9].copy_from_slice(&alloc.to_be_bytes());
    cdb
}

fn mode_sense10(page: u8, alloc: u16) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = 0x5A;
    cdb[2] = page;
    cdb[7..9].copy_from_slice(&alloc.to_be_bytes());
    cdb
}

fn mode_select10(parameter_length: u16) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = 0x55;
    cdb[1] = 0x10; // PF
    cdb[7..9].copy_from_slice(&parameter_length.to_be_bytes());
    cdb
}

fn read_capacity() -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = 0x25;
    cdb
}

fn read_format_capacities(alloc: u16) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = 0x23;
    cdb[7..9].copy_from_slice(&alloc.to_be_bytes());
    cdb
}

fn read_disc_information(alloc: u16) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = 0x51;
    cdb[7..9].copy_from_slice(&alloc.to_be_bytes());
    cdb
}

fn read_track_information(address_type: u8, address: u32, alloc: u16) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = 0x52;
    cdb[1] = address_type;
    cdb[2..6].copy_from_slice(&address.to_be_bytes());
    cdb[7..9].copy_from_slice(&alloc.to_be_bytes());
    cdb
}

fn read_toc(msf: bool, format: u8, track: u8, alloc: u16) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = 0x43;
    cdb[1] = if msf { 0x02 } else { 0 };
    cdb[2] = format;
    cdb[6] = track;
    cdb[7..9].copy_from_slice(&alloc.to_be_bytes());
    cdb
}

fn read_disc_structure(media_type: u8, format: u8, alloc: u16) -> [u8; 12] {
    let mut cdb = [0u8; 12];
    cdb[0] = 0xAD;
    cdb[1] = media_type;
    cdb[7] = format;
    cdb[8..10].copy_from_slice(&alloc.to_be_bytes());
    cdb
}

fn reserve_track(size: u32) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = 0x53;
    cdb[2..6].copy_from_slice(&size.to_be_bytes());
    cdb
}

fn write10(lba: u32, blocks: u16) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = 0x2A;
    cdb[2..6].copy_from_slice(&lba.to_be_bytes());
    cdb[7..9].copy_from_slice(&blocks.to_be_bytes());
    cdb
}

fn read10(lba: u32, blocks: u16) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = 0x28;
    cdb[2..6].copy_from_slice(&lba.to_be_bytes());
    cdb[7..9].copy_from_slice(&blocks.to_be_bytes());
    cdb
}

fn verify10(lba: u32, blocks: u16, byte_check: bool) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = 0x2F;
    cdb[1] = if byte_check { 0x02 } else { 0 };
    cdb[2..6].copy_from_slice(&lba.to_be_bytes());
    cdb[7..9].copy_from_slice(&blocks.to_be_bytes());
    cdb
}

fn seek10(lba: u32) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = 0x2B;
    cdb[2..6].copy_from_slice(&lba.to_be_bytes());
    cdb
}

fn synchronize_cache() -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = 0x35;
    cdb
}

fn send_opc() -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = 0x54;
    cdb
}

fn close(function: u8) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = 0x5B;
    cdb[2] = function;
    cdb
}

fn prevent_allow(prevent: u8) -> [u8; 6] {
    [0x1E, 0, 0, 0, prevent, 0]
}

fn start_stop(load_eject: bool, start: bool) -> [u8; 6] {
    [
        0x1B,
        0,
        0,
        0,
        (u8::from(load_eject) << 1) | u8::from(start),
        0,
    ]
}

fn read_buffer_capacity(alloc: u16) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = 0x5C;
    cdb[7..9].copy_from_slice(&alloc.to_be_bytes());
    cdb
}

fn get_performance(starting_lba: u32, max_descriptors: u16, alloc: u16) -> [u8; 12] {
    let mut cdb = [0u8; 12];
    cdb[0] = 0xAC;
    cdb[2..6].copy_from_slice(&starting_lba.to_be_bytes());
    cdb[8..10].copy_from_slice(&max_descriptors.to_be_bytes());
    cdb[10..12].copy_from_slice(&alloc.to_be_bytes());
    cdb
}

fn set_cd_speed(read_kbps: u16, write_kbps: u16) -> [u8; 12] {
    let mut cdb = [0u8; 12];
    cdb[0] = 0xBB;
    cdb[2..4].copy_from_slice(&read_kbps.to_be_bytes());
    cdb[4..6].copy_from_slice(&write_kbps.to_be_bytes());
    cdb
}

// ---------- assertions / parsing ----------

fn sense_triple(response: &Response) -> (u8, u8, u8) {
    assert_eq!(
        response.status,
        Status::CheckCondition,
        "expected CHECK CONDITION, got GOOD with {} data bytes",
        response.data_in.len()
    );
    let sense = response.sense.expect("check condition carries sense");
    (sense.key, sense.asc, sense.ascq)
}

fn assert_sense(response: &Response, expected: (u8, u8, u8)) {
    assert_eq!(sense_triple(response), expected);
}

fn assert_good(response: &Response) {
    assert!(
        response.is_good(),
        "expected GOOD, got sense {:?}",
        response.sense
    );
}

fn be16(data: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes([data[offset], data[offset + 1]])
}

fn be32(data: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ])
}

/// Parse GET CONFIGURATION data into feature code -> (current, payload).
fn parse_features(data: &[u8]) -> BTreeMap<u16, (bool, Vec<u8>)> {
    let mut features = BTreeMap::new();
    let mut offset = 8;
    while offset + 4 <= data.len() {
        let code = be16(data, offset);
        let current = data[offset + 2] & 0x01 != 0;
        let additional = data[offset + 3] as usize;
        let payload = data[offset + 4..offset + 4 + additional].to_vec();
        features.insert(code, (current, payload));
        offset += 4 + additional;
    }
    assert_eq!(offset, data.len(), "feature descriptors tile the data");
    features
}

/// Deterministic sector payload: sector number in the first 4 bytes,
/// a sector-derived fill byte after it, so ordering errors show.
fn make_data(start_sector: u32, sectors: u32) -> Vec<u8> {
    let mut data = Vec::new();
    for sector in start_sector..start_sector + sectors {
        let mut block = vec![(sector % 251) as u8; 2048];
        block[0..4].copy_from_slice(&sector.to_be_bytes());
        data.extend_from_slice(&block);
    }
    data
}

/// Insert a blank disc and drain the media-change unit attention,
/// asserting it was raised exactly once.
fn insert_blank_drained(drive: &mut MmcDrive, path: &PathBuf, media: MediaType, sectors: u64) {
    drive
        .insert_blank(path, MediaDefinition::custom(media, sectors).unwrap())
        .unwrap();
    assert_sense(&drive.execute(&tur(), &[]), (0x06, 0x28, 0x00));
    assert_good(&drive.execute(&tur(), &[]));
}

// ---------- scenarios ----------

#[test]
fn scenario_01_no_media() {
    let mut drive = MmcDrive::new();

    assert_sense(&drive.execute(&tur(), &[]), (0x02, 0x3A, 0x00));

    let response = drive.execute(&inquiry(false, 0, 36), &[]);
    assert_good(&response);
    assert_eq!(response.data_in.len(), 36);
    assert_eq!(response.data_in[0], 0x05, "CD-ROM peripheral type");
    assert_eq!(response.data_in[1], 0x80, "removable medium");
    assert_eq!(&response.data_in[8..16], b"VIRTBURN");
    assert_eq!(&response.data_in[16..32], b"VirtualBurn RW  ");
    assert_eq!(&response.data_in[32..36], b"1.00");

    // VPD pages.
    let response = drive.execute(&inquiry(true, 0x00, 64), &[]);
    assert_eq!(
        response.data_in,
        vec![0x05, 0x00, 0x00, 0x03, 0x00, 0x80, 0x83]
    );
    let response = drive.execute(&inquiry(true, 0x80, 64), &[]);
    assert_eq!(&response.data_in[4..], b"VB0000000001");
    let response = drive.execute(&inquiry(true, 0x83, 64), &[]);
    assert_good(&response);
    assert_eq!(response.data_in.len(), 16);
    assert_sense(
        &drive.execute(&inquiry(true, 0x99, 64), &[]),
        (0x05, 0x24, 0x00),
    );

    // GET CONFIGURATION: no current profile, write features not current.
    let response = drive.execute(&get_configuration(0, 0, 4096), &[]);
    assert_good(&response);
    assert_eq!(be16(&response.data_in, 6), 0x0000, "current profile");
    let features = parse_features(&response.data_in);
    for code in [
        0x0000, 0x0001, 0x0002, 0x0003, 0x0004, 0x0010, 0x001F, 0x0021, 0x002A, 0x002B, 0x002D,
        0x002F, 0x0107,
    ] {
        assert!(
            features.contains_key(&code),
            "feature {code:04X} advertised"
        );
    }
    // 001Dh/001Eh require READ CD (Phase 6); 0022h/0023h/0026h/002Eh
    // are erase/format/overwrite/mastering claims we cannot keep yet.
    for code in [0x001D, 0x001E, 0x0022, 0x0023, 0x0026, 0x002E] {
        assert!(
            !features.contains_key(&code),
            "feature {code:04X} must not be advertised"
        );
    }
    assert!(features[&0x0000].0, "profile list current");
    assert!(
        !features[&0x0021].0,
        "incremental writable not current without media"
    );
    // RT=1 returns only current features; RT=2 only the named one;
    // RT=3 is invalid.
    let response = drive.execute(&get_configuration(1, 0, 4096), &[]);
    assert!(parse_features(&response.data_in)
        .values()
        .all(|(current, _)| *current));
    let response = drive.execute(&get_configuration(2, 0x0021, 4096), &[]);
    assert_eq!(parse_features(&response.data_in).len(), 1);
    assert_sense(
        &drive.execute(&get_configuration(3, 0, 4096), &[]),
        (0x05, 0x24, 0x00),
    );

    // GESN: media class supported, no event, not present, tray closed.
    let response = drive.execute(&gesn(0x10, 64), &[]);
    assert_good(&response);
    assert_eq!(response.data_in[3], 0x10, "supported classes");
    assert_eq!(response.data_in[4], 0, "no change event");
    assert_eq!(response.data_in[5], 0, "not present, tray closed");
    // Unpolled GESN is invalid; other classes report NEA.
    let mut unpolled = gesn(0x10, 64);
    unpolled[1] = 0;
    assert_sense(&drive.execute(&unpolled, &[]), (0x05, 0x24, 0x00));
    let response = drive.execute(&gesn(0x02, 64), &[]);
    assert_eq!(response.data_in[2], 0x80, "NEA for unrequested class");

    // READ FORMAT CAPACITIES succeeds empty: type 11b, zero blocks.
    let response = drive.execute(&read_format_capacities(64), &[]);
    assert_good(&response);
    assert_eq!(be32(&response.data_in, 4), 0);
    assert_eq!(response.data_in[8], 0x03);

    // Media commands report MEDIUM NOT PRESENT; Phase 6 opcodes report
    // INVALID COMMAND even with no media; unknown opcodes likewise.
    assert_sense(&drive.execute(&read_capacity(), &[]), (0x02, 0x3A, 0x00));
    assert_sense(
        &drive.execute(&write10(0, 1), &make_data(0, 1)),
        (0x02, 0x3A, 0x00),
    );
    assert_sense(&drive.execute(&[0xA1; 12], &[]), (0x05, 0x20, 0x00)); // BLANK
    assert_sense(&drive.execute(&[0x04; 6], &[]), (0x05, 0x20, 0x00)); // FORMAT UNIT
    assert_sense(&drive.execute(&[0x5D; 10], &[]), (0x05, 0x20, 0x00)); // SEND CUE SHEET
    assert_sense(&drive.execute(&[0xBE; 12], &[]), (0x05, 0x20, 0x00)); // READ CD
    assert_sense(&drive.execute(&[0xFF; 10], &[]), (0x05, 0x20, 0x00));
    assert_sense(&drive.execute(&[], &[]), (0x05, 0x24, 0x00));
    assert_sense(&drive.execute(&[0x28, 0, 0], &[]), (0x05, 0x24, 0x00)); // short READ

    // REQUEST SENSE reports the last sense, then clears it.
    let response = drive.execute(&request_sense(18), &[]);
    assert_good(&response);
    assert_eq!(response.data_in.len(), 18);
    assert_eq!(response.data_in[0], 0x70);
    assert_eq!(
        (
            response.data_in[2],
            response.data_in[12],
            response.data_in[13]
        ),
        (0x05, 0x24, 0x00)
    );
    let response = drive.execute(&request_sense(18), &[]);
    assert_eq!(
        (
            response.data_in[2],
            response.data_in[12],
            response.data_in[13]
        ),
        (0x00, 0x00, 0x00),
        "sense cleared after reporting"
    );
}

#[test]
fn scenario_02_blank_cd_r_full_burn() {
    let dir = TempDir::new();
    let mut drive = MmcDrive::new();
    insert_blank_drained(&mut drive, &dir.join("cd.vb"), MediaType::CdR, 1000);

    // Blank disc/track information.
    let response = drive.execute(&read_disc_information(64), &[]);
    assert_good(&response);
    assert_eq!(response.data_in.len(), 34);
    assert_eq!(response.data_in[2] & 0x03, 0, "disc status empty");
    assert_eq!((response.data_in[2] >> 2) & 0x03, 0, "last session empty");
    assert_eq!(response.data_in[2] & 0x10, 0, "CD-R not erasable");
    assert_eq!(response.data_in[4], 1, "one session");
    assert_eq!(response.data_in[8], 0x00, "CD disc type at byte 8");

    let response = drive.execute(&read_track_information(1, 1, 64), &[]);
    assert_good(&response);
    assert_eq!(response.data_in[2], 1, "track 1");
    assert_eq!(response.data_in[6] & 0x40, 0x40, "blank bit");
    assert_eq!(response.data_in[7] & 0x01, 1, "NWA valid");
    assert_eq!(be32(&response.data_in, 8), 0, "track start");
    assert_eq!(be32(&response.data_in, 12), 0, "next writable");
    assert_eq!(be32(&response.data_in, 16), 1000, "free blocks");
    assert_eq!(be32(&response.data_in, 24), 1000, "track size");

    // MODE SELECT write parameters: multi-session 3 accepted and read
    // back; write type 3 (raw) rejected with PARAMETER VALUE INVALID.
    let response = drive.execute(&mode_sense10(0x05, 256), &[]);
    assert_good(&response);
    // Header 8 + block descriptor 8, then the page.
    let mut page = response.data_in[16..16 + 52].to_vec();
    assert_eq!(page[0] & 0x3F, 0x05);
    page[3] |= 0xC0; // multi-session 3
    let mut params = vec![0u8; 8]; // header, no block descriptor
    params.extend_from_slice(&page);
    assert_good(&drive.execute(&mode_select10(params.len() as u16), &params));
    let response = drive.execute(&mode_sense10(0x05, 256), &[]);
    assert_eq!(response.data_in[16 + 3] >> 6, 3, "multi-session stored");

    page[2] = 0x40 | 3; // write type 3 (raw): not modelled
    let mut params = vec![0u8; 8]; // header, no block descriptor
    params.extend_from_slice(&page);
    assert_sense(
        &drive.execute(&mode_select10(params.len() as u16), &params),
        (0x05, 0x26, 0x02),
    );

    // Reserve, then burn 40 sectors in three sequential chunks.
    assert_good(&drive.execute(&reserve_track(100), &[]));
    assert_sense(&drive.execute(&reserve_track(10), &[]), (0x05, 0x2C, 0x00));
    assert_good(&drive.execute(&write10(0, 16), &make_data(0, 16)));
    // Out-of-sequence write is rejected: INVALID ADDRESS FOR WRITE.
    assert_sense(
        &drive.execute(&write10(20, 1), &make_data(20, 1)),
        (0x05, 0x21, 0x02),
    );
    assert_good(&drive.execute(&write10(16, 16), &make_data(16, 16)));
    assert_good(&drive.execute(&write10(32, 8), &make_data(32, 8)));
    assert_good(&drive.execute(&send_opc(), &[]));
    assert_good(&drive.execute(&synchronize_cache(), &[]));

    let response = drive.execute(&read_track_information(1, 1, 64), &[]);
    assert_eq!(be32(&response.data_in, 12), 40, "NWA after burn");
    assert_eq!(be32(&response.data_in, 24), 100, "reserved track size");

    // Finalize via CLOSE TRACK/SESSION function 2.
    assert_good(&drive.execute(&close(2), &[]));
    assert_eq!(drive.snapshot().state, Some(DiscState::Finalized));

    let response = drive.execute(&read_disc_information(64), &[]);
    assert_eq!(response.data_in[2] & 0x03, 2, "disc status complete");
    assert_eq!(
        (response.data_in[2] >> 2) & 0x03,
        3,
        "last session complete"
    );
    assert_eq!(
        &response.data_in[16..24],
        &[0xFF; 8],
        "lead-in and lead-out FF when complete"
    );

    let response = drive.execute(&read_track_information(1, 1, 64), &[]);
    assert_eq!(response.data_in[7] & 0x01, 0, "NWA invalid when finalized");
    assert_eq!(response.data_in[7] & 0x02, 0x02, "LRA valid");
    assert_eq!(be32(&response.data_in, 16), 0, "no free blocks");
    assert_eq!(be32(&response.data_in, 24), 40, "final track size");
    assert_eq!(be32(&response.data_in, 28), 39, "last recorded address");

    let response = drive.execute(&read_capacity(), &[]);
    assert_eq!(be32(&response.data_in, 0), 39, "last LBA");
    assert_eq!(be32(&response.data_in, 4), 2048, "block size");

    // TOC: track 1 at 0, lead-out at the written extent.
    let response = drive.execute(&read_toc(false, 0, 1, 64), &[]);
    assert_good(&response);
    assert_eq!((response.data_in[2], response.data_in[3]), (1, 1));
    assert_eq!(response.data_in[6], 1);
    assert_eq!(be32(&response.data_in, 8), 0);
    assert_eq!(response.data_in[14], 0xAA);
    assert_eq!(be32(&response.data_in, 16), 40, "lead-out LBA");

    // Read back byte-identical; further writes are WRITE PROTECTED;
    // re-closing is a sequence error.
    let response = drive.execute(&read10(0, 40), &[]);
    assert_good(&response);
    assert_eq!(response.data_in, make_data(0, 40));
    assert_sense(
        &drive.execute(&write10(40, 1), &make_data(40, 1)),
        (0x07, 0x27, 0x00),
    );
    assert_sense(&drive.execute(&close(2), &[]), (0x05, 0x2C, 0x00));
    assert_sense(&drive.execute(&read10(40, 1), &[]), (0x05, 0x21, 0x00));
}

#[test]
fn scenario_03_blank_dvd_plus_r_burn() {
    let dir = TempDir::new();
    let mut drive = MmcDrive::new();
    insert_blank_drained(&mut drive, &dir.join("dvd.vb"), MediaType::DvdPlusR, 2000);

    let response = drive.execute(&get_configuration(0, 0, 4096), &[]);
    assert_eq!(be16(&response.data_in, 6), 0x001B, "DVD+R current profile");
    let features = parse_features(&response.data_in);
    assert!(features[&0x002B].0, "DVD+R feature current");
    assert_eq!(features[&0x002B].1[0] & 0x01, 1, "DVD+R write bit");
    assert!(features[&0x0021].0, "incremental writable current on blank");
    assert!(features[&0x001F].0, "DVD read current");
    assert!(!features.contains_key(&0x001E), "CD read not advertised");
    let profiles = &features[&0x0000].1;
    let current_profiles: Vec<u16> = profiles
        .chunks(4)
        .filter(|chunk| chunk[2] & 0x01 != 0)
        .map(|chunk| be16(chunk, 0))
        .collect();
    assert_eq!(current_profiles, vec![0x001B]);

    // DVD physical format information: book type Ah, part version 1.
    let response = drive.execute(&read_disc_structure(0, 0, 4096), &[]);
    assert_good(&response);
    assert_eq!(response.data_in.len(), 4 + 2048);
    assert_eq!(response.data_in[4], 0xA1);
    assert_eq!(be32(&response.data_in, 8), 0x0003_0000, "data area start");
    assert_eq!(
        be32(&response.data_in, 12),
        0x0003_0000 + 2000 - 1,
        "data area end"
    );

    let response = drive.execute(&read_disc_information(64), &[]);
    assert_eq!(response.data_in[8], 0xFF, "DVD disc type at byte 8");

    assert_good(&drive.execute(&write10(0, 32), &make_data(0, 32)));
    assert_good(&drive.execute(&synchronize_cache(), &[]));
    assert_good(&drive.execute(&close(6), &[])); // finalize variant
    let response = drive.execute(&read10(0, 32), &[]);
    assert_eq!(response.data_in, make_data(0, 32));
    assert_sense(
        &drive.execute(&write10(32, 1), &make_data(32, 1)),
        (0x07, 0x27, 0x00),
    );

    // Write Protect current bit means "host may change persistent
    // write-protect state" — never current here, even finalized.
    let response = drive.execute(&get_configuration(2, 0x0004, 256), &[]);
    assert!(!parse_features(&response.data_in)[&0x0004].0);
}

#[test]
fn scenario_04_eject_insert_events_and_prevent() {
    let dir = TempDir::new();
    let mut drive = MmcDrive::new();
    drive
        .insert_blank(
            &dir.join("disc.vb"),
            MediaDefinition::custom(MediaType::CdR, 1000).unwrap(),
        )
        .unwrap();

    // INQUIRY is exempt from unit attention and does not consume it.
    assert_good(&drive.execute(&inquiry(false, 0, 36), &[]));
    assert_sense(&drive.execute(&tur(), &[]), (0x06, 0x28, 0x00));
    assert_good(&drive.execute(&tur(), &[]));

    // New-media event, consumed once.
    let response = drive.execute(&gesn(0x10, 64), &[]);
    assert_eq!(response.data_in[4], 2, "new media event");
    assert_eq!(response.data_in[5] & 0x02, 0x02, "media present");
    let response = drive.execute(&gesn(0x10, 64), &[]);
    assert_eq!(response.data_in[4], 0, "event consumed");

    // Prevent removal: both the CDB eject and the API eject refuse.
    assert_good(&drive.execute(&prevent_allow(1), &[]));
    assert_sense(
        &drive.execute(&start_stop(true, false), &[]),
        (0x05, 0x53, 0x02),
    );
    assert!(matches!(drive.eject(), Err(MmcError::RemovalPrevented)));
    assert!(drive.snapshot().media_present);

    // Allow, then eject via START STOP UNIT.
    assert_good(&drive.execute(&prevent_allow(0), &[]));
    assert_good(&drive.execute(&start_stop(true, false), &[]));
    assert!(!drive.snapshot().media_present);
    assert!(drive.snapshot().ejected_media_present);

    // Unit attention on the next command, then MEDIUM NOT PRESENT —
    // TRAY OPEN (disc sitting in the ejected slot).
    assert_sense(&drive.execute(&tur(), &[]), (0x06, 0x28, 0x00));
    assert_sense(&drive.execute(&tur(), &[]), (0x02, 0x3A, 0x02));

    // Removal event with tray-open status.
    let response = drive.execute(&gesn(0x10, 64), &[]);
    assert_eq!(response.data_in[4], 3, "media removal event");
    assert_eq!(response.data_in[5], 0x01, "tray open, not present");

    // Load via START STOP UNIT (LoEj+Start); REQUEST SENSE reports
    // the unit attention instead of failing the next command.
    assert_good(&drive.execute(&start_stop(true, true), &[]));
    let response = drive.execute(&request_sense(18), &[]);
    assert_eq!(
        (
            response.data_in[2],
            response.data_in[12],
            response.data_in[13]
        ),
        (0x06, 0x28, 0x00)
    );
    assert_good(&drive.execute(&tur(), &[]));
    let response = drive.execute(&gesn(0x10, 64), &[]);
    assert_eq!(response.data_in[4], 2, "new media event after load");
}

#[test]
fn scenario_05_write_past_capacity_and_reservation() {
    let dir = TempDir::new();
    let mut drive = MmcDrive::new();
    insert_blank_drained(&mut drive, &dir.join("small.vb"), MediaType::CdR, 100);

    assert_good(&drive.execute(&write10(0, 60), &make_data(0, 60)));
    // 41 more would pass capacity: rejected, no partial write.
    assert_sense(
        &drive.execute(&write10(60, 41), &make_data(60, 41)),
        (0x05, 0x21, 0x00),
    );
    let response = drive.execute(&read_track_information(1, 1, 64), &[]);
    assert_eq!(
        be32(&response.data_in, 12),
        60,
        "NWA unchanged after rejected write"
    );
    assert_eq!(drive.snapshot().written_sectors, Some(60));

    assert_good(&drive.execute(&write10(60, 40), &make_data(60, 40)));
    assert_sense(
        &drive.execute(&write10(100, 1), &make_data(100, 1)),
        (0x05, 0x21, 0x00),
    );

    // Reservation bounds: reserve past free space, write past the
    // reservation, then close the track and confirm writes stop.
    let mut drive = MmcDrive::new();
    insert_blank_drained(&mut drive, &dir.join("reserved.vb"), MediaType::CdR, 100);
    assert_sense(&drive.execute(&reserve_track(101), &[]), (0x05, 0x21, 0x00));
    assert_good(&drive.execute(&reserve_track(50), &[]));
    assert_sense(
        &drive.execute(&write10(0, 51), &make_data(0, 51)),
        (0x05, 0x21, 0x00),
    );
    assert_eq!(
        drive.snapshot().written_sectors,
        Some(0),
        "no partial write"
    );
    assert_good(&drive.execute(&write10(0, 50), &make_data(0, 50)));
    assert_good(&drive.execute(&close(0), &[])); // close track
    assert_sense(
        &drive.execute(&write10(50, 1), &make_data(50, 1)),
        (0x05, 0x2C, 0x00),
    );
    // Session can still be closed/finalized after track close.
    assert_good(&drive.execute(&close(2), &[]));
}

#[test]
fn scenario_06_aborted_burn_resumes() {
    let dir = TempDir::new();
    let backing = dir.join("aborted.vb");
    {
        let mut drive = MmcDrive::new();
        insert_blank_drained(&mut drive, &backing, MediaType::CdR, 1000);
        assert_good(&drive.execute(&write10(0, 20), &make_data(0, 20)));
        assert_good(&drive.execute(&synchronize_cache(), &[]));
        // Drive dropped mid-burn: no close, no finalize, no eject.
    }
    let mut drive = MmcDrive::new();
    drive.insert_existing(&backing).unwrap();
    assert_sense(&drive.execute(&tur(), &[]), (0x06, 0x28, 0x00));
    assert_good(&drive.execute(&tur(), &[]));
    let snapshot = drive.snapshot();
    assert_eq!(snapshot.state, Some(DiscState::Writing));
    assert_eq!(snapshot.written_sectors, Some(20));

    let response = drive.execute(&read_disc_information(64), &[]);
    assert_eq!(response.data_in[2] & 0x03, 1, "disc incomplete");
    let response = drive.execute(&read_track_information(1, 1, 64), &[]);
    assert_eq!(be32(&response.data_in, 12), 20, "resume at NWA 20");

    assert_good(&drive.execute(&write10(20, 20), &make_data(20, 20)));
    assert_good(&drive.execute(&close(2), &[]));
    let response = drive.execute(&read10(0, 40), &[]);
    assert_eq!(response.data_in, make_data(0, 40));
}

#[test]
fn scenario_07_appendable_close_session() {
    let dir = TempDir::new();
    let mut drive = MmcDrive::new();
    insert_blank_drained(&mut drive, &dir.join("appendable.vb"), MediaType::CdR, 1000);
    assert_good(&drive.execute(&write10(0, 30), &make_data(0, 30)));

    // Blank-disc close rules are covered in scenario 05's drive; here
    // close the session leaving the disc appendable.
    assert_good(&drive.execute(&close(1), &[]));
    assert_eq!(drive.snapshot().state, Some(DiscState::Appendable));

    let response = drive.execute(&read_disc_information(64), &[]);
    assert_eq!(response.data_in[2] & 0x03, 1, "disc incomplete");
    assert_eq!((response.data_in[2] >> 2) & 0x03, 0, "last session empty");
    assert_eq!(response.data_in[4], 2, "two sessions");
    assert_eq!(response.data_in[5], 2, "first track of last session");
    assert_eq!(response.data_in[6], 2, "last track of last session");

    // Invisible track 2 (and FFh) describe the next session's space.
    for address in [2u32, 0xFF] {
        let response = drive.execute(&read_track_information(1, address, 64), &[]);
        assert_good(&response);
        assert_eq!(response.data_in[6] & 0x40, 0x40, "invisible track blank");
        assert_eq!(be32(&response.data_in, 8), 30, "invisible track start");
        assert_eq!(be32(&response.data_in, 12), 30, "invisible NWA");
        assert_eq!(be32(&response.data_in, 16), 970, "invisible free blocks");
    }

    // Appending is Phase 6: writes are sequence errors, reads work.
    assert_sense(
        &drive.execute(&write10(30, 1), &make_data(30, 1)),
        (0x05, 0x2C, 0x00),
    );
    let response = drive.execute(&read10(0, 30), &[]);
    assert_eq!(response.data_in, make_data(0, 30));
    assert_sense(&drive.execute(&close(1), &[]), (0x05, 0x2C, 0x00));

    // Finalize from appendable works.
    assert_good(&drive.execute(&close(2), &[]));
    let response = drive.execute(&read_disc_information(64), &[]);
    assert_eq!(
        response.data_in[2] & 0x03,
        2,
        "disc complete after finalize"
    );
    assert_sense(
        &drive.execute(&write10(30, 1), &make_data(30, 1)),
        (0x07, 0x27, 0x00),
    );
}

#[test]
fn scenario_08_random_cdbs_never_panic() {
    let dir = TempDir::new();
    // Deterministic xorshift64: same sequence on every run.
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };

    for with_media in [true, false] {
        let mut drive = MmcDrive::new();
        if with_media {
            insert_blank_drained(&mut drive, &dir.join("fuzz.vb"), MediaType::CdR, 1000);
        }
        for _ in 0..5000 {
            let cdb_len = (next() % 17) as usize; // 0..=16
            let cdb: Vec<u8> = (0..cdb_len).map(|_| next() as u8).collect();
            let data_len = (next() % 65) as usize; // 0..=64
            let data_out: Vec<u8> = (0..data_len).map(|_| next() as u8).collect();
            let response = drive.execute(&cdb, &data_out);
            assert!(matches!(
                response.status,
                Status::Good | Status::CheckCondition
            ));
            assert_eq!(
                response.sense.is_some(),
                response.status == Status::CheckCondition,
                "sense present exactly on CHECK CONDITION for CDB {cdb:02X?}"
            );
            if response.status == Status::CheckCondition {
                assert!(response.data_in.is_empty());
            }
        }
    }
}

#[test]
fn scenario_09_allocation_truncation() {
    let dir = TempDir::new();
    let mut drive = MmcDrive::new();
    insert_blank_drained(&mut drive, &dir.join("trunc.vb"), MediaType::CdR, 1000);

    let response = drive.execute(&inquiry(false, 0, 8), &[]);
    assert_good(&response);
    assert_eq!(response.data_in.len(), 8);
    assert_eq!(
        response.data_in[4], 31,
        "additional length survives truncation"
    );
    let response = drive.execute(&inquiry(false, 0, 0), &[]);
    assert_good(&response);
    assert!(response.data_in.is_empty());

    let full = drive.execute(&get_configuration(0, 0, 4096), &[]);
    let truncated = drive.execute(&get_configuration(0, 0, 10), &[]);
    assert_eq!(truncated.data_in.len(), 10);
    assert_eq!(truncated.data_in, full.data_in[..10]);

    let response = drive.execute(&read_disc_information(4), &[]);
    assert_eq!(response.data_in.len(), 4);
    assert_eq!(
        be16(&response.data_in, 0),
        32,
        "declared length untruncated"
    );

    let response = drive.execute(&gesn(0x10, 2), &[]);
    assert_eq!(response.data_in.len(), 2);

    let response = drive.execute(&mode_sense10(0x3F, 5), &[]);
    assert_eq!(response.data_in.len(), 5);

    // REQUEST SENSE truncates to its allocation byte.
    assert_sense(&drive.execute(&read10(0, 1), &[]), (0x05, 0x21, 0x00));
    let response = drive.execute(&request_sense(4), &[]);
    assert_eq!(response.data_in.len(), 4);
}

#[test]
fn scenario_10_insert_image_read_only() {
    let dir = TempDir::new();
    let image = dir.join("image.iso");
    std::fs::write(&image, make_data(0, 10)).unwrap();

    let mut drive = MmcDrive::new();
    drive.insert_image(&image, MediaType::DvdR).unwrap();
    assert_sense(&drive.execute(&tur(), &[]), (0x06, 0x28, 0x00));
    assert_good(&drive.execute(&tur(), &[]));
    assert_eq!(drive.snapshot().state, Some(DiscState::Finalized));
    assert_eq!(drive.snapshot().capacity_sectors, Some(10));

    let response = drive.execute(&get_configuration(0, 0, 4096), &[]);
    assert_eq!(be16(&response.data_in, 6), 0x0011, "DVD-R current profile");

    let response = drive.execute(&read10(0, 10), &[]);
    assert_good(&response);
    assert_eq!(response.data_in, make_data(0, 10));
    assert_sense(
        &drive.execute(&write10(10, 1), &make_data(10, 1)),
        (0x07, 0x27, 0x00),
    );

    let response = drive.execute(&read_disc_information(64), &[]);
    assert_eq!(response.data_in[2] & 0x03, 2, "image disc complete");
    assert_eq!(response.data_in[8], 0xFF, "DVD disc type at byte 8");

    let response = drive.execute(&read_capacity(), &[]);
    assert_eq!(be32(&response.data_in, 0), 9, "last LBA of 10-sector image");

    // Syncing a read-only image succeeds and writes no sidecar.
    assert_good(&drive.execute(&synchronize_cache(), &[]));
    assert!(!dir.join("image.iso.vbmeta.json").exists());

    // Eject/load cycle keeps the image readable.
    drive.eject().unwrap();
    drive.load().unwrap();
    // Eject+load coalesce into one unit attention.
    assert_sense(&drive.execute(&tur(), &[]), (0x06, 0x28, 0x00));
    assert_good(&drive.execute(&tur(), &[]));
    let response = drive.execute(&read10(0, 10), &[]);
    assert_eq!(response.data_in, make_data(0, 10));
}

#[test]
fn scenario_11_mode_pages_speeds_and_misc() {
    let dir = TempDir::new();
    let mut drive = MmcDrive::new();
    insert_blank_drained(&mut drive, &dir.join("misc.vb"), MediaType::CdR, 1000);
    assert_good(&drive.execute(&write10(0, 10), &make_data(0, 10)));

    // MODE SENSE (6) capabilities page: buffer and speed fields.
    let mut cdb6 = [0u8; 6];
    cdb6[0] = 0x1A;
    cdb6[2] = 0x2A;
    cdb6[4] = 255;
    let response = drive.execute(&cdb6, &[]);
    assert_good(&response);
    // Header 4 + block descriptor 8, then page 2Ah.
    let page = &response.data_in[12..12 + 30];
    assert_eq!(page[0] & 0x3F, 0x2A);
    assert_eq!(page[1], 0x1C);
    assert_eq!(be16(page, 12), 2048, "buffer size KiB");
    assert_eq!(be16(page, 14), 8467, "current CD read speed kB/s");
    assert_eq!(be16(page, 20), 8467, "current CD write speed kB/s");

    // All-pages sense and changeable-values masks.
    let response = drive.execute(&mode_sense10(0x3F, 4096), &[]);
    assert_good(&response);
    assert_eq!(response.data_in.len(), 8 + 8 + 12 + 52 + 12 + 30);
    let mut changeable = mode_sense10(0x05, 256);
    changeable[2] = 0x40 | 0x05; // PC=1
    let response = drive.execute(&changeable, &[]);
    // Changeable mask: write-parameters bytes 2/3/4/8 are FFh, the
    // rest zero (page starts at offset 16).
    let mask = &response.data_in[16..16 + 52];
    for (index, byte) in mask.iter().enumerate().skip(2) {
        let expected = if [2, 3, 4, 8].contains(&index) {
            0xFF
        } else {
            0
        };
        assert_eq!(*byte, expected, "changeable mask byte {index}");
    }
    assert_sense(
        &drive.execute(&mode_sense10(0x07, 256), &[]),
        (0x05, 0x24, 0x00),
    );

    // MODE SELECT rejections: PF clear, unknown page, truncated list,
    // read-only page echoed with different values.
    let mut no_pf = mode_select10(16);
    no_pf[1] = 0;
    assert_sense(&drive.execute(&no_pf, &[0u8; 16]), (0x05, 0x24, 0x00));
    let mut params = vec![0u8; 8]; // header, no block descriptor
    params.extend_from_slice(&[0x07, 0x02, 0, 0]);
    assert_sense(
        &drive.execute(&mode_select10(params.len() as u16), &params),
        (0x05, 0x26, 0x00),
    );
    assert_sense(
        &drive.execute(&mode_select10(64), &[0u8; 16]),
        (0x05, 0x26, 0x00),
    );
    let mut params = vec![0u8; 8]; // header, no block descriptor
    params.extend_from_slice(&[0x01, 0x0A]);
    params.extend_from_slice(&[0xFF; 10]);
    assert_sense(
        &drive.execute(&mode_select10(params.len() as u16), &params),
        (0x05, 0x26, 0x00),
    );

    // SET CD SPEED then GET PERFORMANCE / mode page reflect it.
    assert_good(&drive.execute(&set_cd_speed(4234, 2117), &[]));
    let response = drive.execute(&get_performance(0, 1, 64), &[]);
    assert_good(&response);
    assert_eq!(be32(&response.data_in, 12), 2117, "write performance kB/s");
    assert_eq!(be32(&response.data_in, 16), 999, "end LBA while writing");
    let response = drive.execute(&mode_sense10(0x2A, 256), &[]);
    let page = &response.data_in[16..16 + 30];
    assert_eq!(be16(page, 14), 4234);
    assert_eq!(be16(page, 20), 2117);

    // SET STREAMING derives write speed from size/time.
    let mut streaming_cdb = [0u8; 12];
    streaming_cdb[0] = 0xB6;
    streaming_cdb[9..11].copy_from_slice(&28u16.to_be_bytes());
    let mut params = vec![0u8; 28];
    // Size is in kilobytes, time in ms: 3000 kB / 1000 ms = 3000 kB/s.
    params[20..24].copy_from_slice(&3_000u32.to_be_bytes());
    params[24..28].copy_from_slice(&1000u32.to_be_bytes());
    assert_good(&drive.execute(&streaming_cdb, &params));
    let response = drive.execute(&get_performance(0, 1, 64), &[]);
    assert_eq!(be32(&response.data_in, 12), 3000);
    assert_sense(
        &drive.execute(&streaming_cdb, &[0u8; 10]),
        (0x05, 0x26, 0x00),
    );

    // READ BUFFER CAPACITY: 2 MiB buffer, all blank.
    let response = drive.execute(&read_buffer_capacity(64), &[]);
    assert_eq!(be32(&response.data_in, 4), 2 * 1024 * 1024);
    assert_eq!(be32(&response.data_in, 8), 2 * 1024 * 1024);

    // VERIFY with byte check: match, mismatch, out of range.
    assert_good(&drive.execute(&verify10(0, 10, true), &make_data(0, 10)));
    let mut wrong = make_data(0, 10);
    wrong[100] ^= 0xFF;
    assert_sense(
        &drive.execute(&verify10(0, 10, true), &wrong),
        (0x0E, 0x1D, 0x00), // MISCOMPARE DURING VERIFY
    );
    assert_good(&drive.execute(&verify10(0, 10, false), &[]));
    assert_sense(
        &drive.execute(&verify10(5, 10, false), &[]),
        (0x05, 0x21, 0x00),
    );

    // SEEK bounds and misc rejections.
    assert_good(&drive.execute(&seek10(999), &[]));
    assert_sense(&drive.execute(&seek10(1000), &[]), (0x05, 0x21, 0x00));
    assert_sense(
        &drive.execute(&read_toc(false, 2, 1, 64), &[]),
        (0x05, 0x24, 0x00),
    );
    assert_sense(
        &drive.execute(&read_disc_structure(0, 0, 64), &[]),
        (0x05, 0x24, 0x00),
        // CD media has no DVD disc structure
    );
    assert_sense(&drive.execute(&close(4), &[]), (0x05, 0x24, 0x00));
    assert_sense(
        &drive.execute(&read_track_information(1, 7, 64), &[]),
        (0x05, 0x24, 0x00),
    );
    assert_sense(
        &drive.execute(&read_track_information(0, 1001, 64), &[]),
        (0x05, 0x21, 0x00),
    );

    // MSF TOC: lead-out at written extent 10 -> 00:02:10 (150+10 frames).
    let response = drive.execute(&read_toc(true, 0, 0xAA, 64), &[]);
    assert_good(&response);
    assert_eq!(&response.data_in[8..12], &[0, 0, 2, 10]);
}

#[test]
fn scenario_12_reviewer_regressions() {
    // Byte-layout regressions from the independent review: page 2Ah
    // capability bits, Removable Medium feature byte, disc-info
    // offsets, reserve-after-write, transfer cap, aborted burn
    // without sync.
    let dir = TempDir::new();
    let mut drive = MmcDrive::new();
    insert_blank_drained(&mut drive, &dir.join("reg.vb"), MediaType::CdR, 1000);

    // Page 2Ah: byte2 1Bh (DVD-R/DVD-ROM/CD-RW/CD-R read), byte3 13h
    // (DVD-R write, CD-R/RW write, CD-R write), BUF bit set.
    let response = drive.execute(&mode_sense10(0x2A, 256), &[]);
    let page = &response.data_in[16..16 + 30];
    assert_eq!(page[2], 0x1B, "read capability bits");
    assert_eq!(page[3], 0x13, "write capability bits");
    assert_eq!(page[4] & 0x80, 0x80, "BUF bit");

    // Removable Medium feature payload: tray + Eject + Lock in byte 4
    // of the descriptor (payload byte 0), reserved byte zero.
    let response = drive.execute(&get_configuration(2, 0x0003, 256), &[]);
    let features = parse_features(&response.data_in);
    assert_eq!(features[&0x0003].1, vec![0x29, 0, 0, 0]);

    // Disc information: disc type at byte 8, byte 7 zero, lead-in
    // MSF at 16..20 (00:02:00 for blank), lead-out at 20..24.
    let response = drive.execute(&read_disc_information(64), &[]);
    assert_eq!(response.data_in[7], 0, "DID_V/DBC_V byte clear");
    assert_eq!(response.data_in[8], 0x00, "CD disc type");
    assert_eq!(&response.data_in[16..20], &[0, 0, 2, 0], "lead-in MSF");
    assert_eq!(response.data_in[33], 0, "OPC entries byte");

    // Reserve after writing has begun must not brick the disc.
    assert_good(&drive.execute(&write10(0, 10), &make_data(0, 10)));
    assert_sense(&drive.execute(&reserve_track(100), &[]), (0x05, 0x2C, 0x00));
    assert_good(&drive.execute(&write10(10, 10), &make_data(10, 10)));

    // Oversized transfers are rejected, not allocated.
    let mut big_read = [0u8; 12];
    big_read[0] = 0xA8; // READ (12)
    big_read[6..10].copy_from_slice(&1_000_000u32.to_be_bytes());
    assert_sense(&drive.execute(&big_read, &[]), (0x05, 0x24, 0x00));

    // Aborted burn without SYNCHRONIZE CACHE: drop and re-insert;
    // state and written extent survive (metadata persisted per write).
    drop(drive);
    let mut drive = MmcDrive::new();
    drive.insert_existing(&dir.join("reg.vb")).unwrap();
    assert_eq!(drive.snapshot().state, Some(DiscState::Writing));
    assert_eq!(drive.snapshot().written_sectors, Some(20));
    // Drain unit attention, then resume at the next writable address.
    assert_sense(&drive.execute(&tur(), &[]), (0x06, 0x28, 0x00));
    assert_good(&drive.execute(&write10(20, 5), &make_data(20, 5)));
    assert_good(&drive.execute(&close(3), &[]));
}
