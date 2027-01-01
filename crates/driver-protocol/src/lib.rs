//! Phase 4 wire protocol: thin StorPort shim <-> user-mode emulator service.
//!
//! Mirrors `driver/include/virtualburn_protocol.h` field by field (the ABI):
//! 104-byte `VB_TRANSACT`, magic `VBRN`, version 1, CDB <= 16, sense <= 32,
//! data payload <= 256 KiB (the miniport's MaximumTransferLength, so StorPort
//! splits larger transfers). Inverted calls: service posts TRANSACT IRPs
//! carrying the previous response; driver completes one with the next CDB.
//! Validation is strict and total: malformed frames error, never panic.

#![forbid(unsafe_code)]

use scsi_emulator::{Response, Sense, Status};
use std::fmt;

pub const MAGIC: u32 = 0x4E52_4256; // 'V','B','R','N' little-endian
pub const VERSION: u32 = 1;
pub const TRANSACT_LEN: usize = 104;
pub const MAX_CDB_LEN: usize = 16;
pub const MAX_SENSE_LEN: usize = 32;
pub const MAX_DATA_LEN: usize = 256 * 1024;
pub const OP_HELLO: u32 = 1;
pub const OP_TRANSACT: u32 = 2;
pub const OP_BYE: u32 = 3;
pub const FLAG_DATA_IN: u32 = 1;
pub const FLAG_DATA_OUT: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    TooShort,
    BadMagic,
    UnsupportedVersion(u32),
    UnknownOp(u32),
    CdbTooLong(usize),
    SenseTooLong(usize),
    DataTooLong(usize),
    LengthMismatch { expected: usize, actual: usize },
    InvalidStatus(u8),
}
impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for ProtocolError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestFrame {
    pub session_id: u32,
    pub request_id: u64,
    pub cdb: Vec<u8>,
    pub data_out: Vec<u8>,
    pub allocation_len: u32,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseFrame {
    pub session_id: u32,
    pub request_id: u64,
    pub status: Status,
    pub sense: Option<Sense>,
    pub data_in: Vec<u8>,
}

fn base(session_id: u32, request_id: u64) -> Vec<u8> {
    let mut b = vec![0u8; TRANSACT_LEN];
    b[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    b[4..8].copy_from_slice(&VERSION.to_le_bytes());
    b[8..12].copy_from_slice(&OP_TRANSACT.to_le_bytes());
    b[12..16].copy_from_slice(&session_id.to_le_bytes());
    b[16..24].copy_from_slice(&request_id.to_le_bytes());
    b
}

pub fn encode_request(r: &RequestFrame) -> Result<Vec<u8>, ProtocolError> {
    if r.cdb.len() > MAX_CDB_LEN {
        return Err(ProtocolError::CdbTooLong(r.cdb.len()));
    }
    if r.data_out.len() > MAX_DATA_LEN {
        return Err(ProtocolError::DataTooLong(r.data_out.len()));
    }
    let mut b = base(r.session_id, r.request_id);
    let flags = (if r.allocation_len > 0 {
        FLAG_DATA_IN
    } else {
        0
    }) | (if !r.data_out.is_empty() {
        FLAG_DATA_OUT
    } else {
        0
    });
    b[24..28].copy_from_slice(&flags.to_le_bytes());
    b[28..32].copy_from_slice(&(r.cdb.len() as u32).to_le_bytes());
    b[32..32 + r.cdb.len()].copy_from_slice(&r.cdb);
    b[52..56].copy_from_slice(&(r.data_out.len() as u32).to_le_bytes());
    b[56..60].copy_from_slice(&r.allocation_len.to_le_bytes());
    b.extend_from_slice(&r.data_out);
    Ok(b)
}

pub fn encode_response(r: &ResponseFrame) -> Result<Vec<u8>, ProtocolError> {
    if r.data_in.len() > MAX_DATA_LEN {
        return Err(ProtocolError::DataTooLong(r.data_in.len()));
    }
    let mut b = base(r.session_id, r.request_id);
    if !r.data_in.is_empty() {
        b[24..28].copy_from_slice(&FLAG_DATA_IN.to_le_bytes());
    }
    b[52..56].copy_from_slice(&(r.data_in.len() as u32).to_le_bytes());
    if let Some(sense) = r.sense {
        let bytes = sense.to_fixed_bytes();
        b[60..64].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
        b[64..64 + bytes.len()].copy_from_slice(&bytes);
    }
    b[96] = r.status.code();
    b.extend_from_slice(&r.data_in);
    Ok(b)
}

struct Parsed {
    session_id: u32,
    request_id: u64,
    cdb_len: usize,
    data_len: usize,
    allocation_len: u32,
    sense_len: usize,
    status: u8,
}
fn parse(bytes: &[u8]) -> Result<Parsed, ProtocolError> {
    if bytes.len() < TRANSACT_LEN {
        return Err(ProtocolError::TooShort);
    }
    let u32at = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap());
    if u32at(0) != MAGIC {
        return Err(ProtocolError::BadMagic);
    }
    if u32at(4) != VERSION {
        return Err(ProtocolError::UnsupportedVersion(u32at(4)));
    }
    if u32at(8) != OP_TRANSACT {
        return Err(ProtocolError::UnknownOp(u32at(8)));
    }
    let cdb_len = u32at(28) as usize;
    let data_len = u32at(52) as usize;
    let sense_len = u32at(60) as usize;
    if cdb_len > MAX_CDB_LEN {
        return Err(ProtocolError::CdbTooLong(cdb_len));
    }
    if sense_len > MAX_SENSE_LEN {
        return Err(ProtocolError::SenseTooLong(sense_len));
    }
    if data_len > MAX_DATA_LEN {
        return Err(ProtocolError::DataTooLong(data_len));
    }
    let expected = TRANSACT_LEN + data_len;
    if bytes.len() != expected {
        return Err(ProtocolError::LengthMismatch {
            expected,
            actual: bytes.len(),
        });
    }
    Ok(Parsed {
        session_id: u32at(12),
        request_id: u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
        cdb_len,
        data_len,
        allocation_len: u32at(56),
        sense_len,
        status: bytes[96],
    })
}

pub fn decode_request(bytes: &[u8]) -> Result<RequestFrame, ProtocolError> {
    let p = parse(bytes)?;
    Ok(RequestFrame {
        session_id: p.session_id,
        request_id: p.request_id,
        cdb: bytes[32..32 + p.cdb_len].to_vec(),
        data_out: bytes[TRANSACT_LEN..].to_vec(),
        allocation_len: p.allocation_len,
    })
}

pub fn decode_response(bytes: &[u8]) -> Result<ResponseFrame, ProtocolError> {
    let p = parse(bytes)?;
    let status = match p.status {
        0 => Status::Good,
        2 => Status::CheckCondition,
        other => return Err(ProtocolError::InvalidStatus(other)),
    };
    let sense = if p.sense_len >= 14 {
        let s = &bytes[64..64 + p.sense_len];
        let info = if s[0] & 0x80 != 0 {
            Some(u32::from_be_bytes(s[3..7].try_into().unwrap()))
        } else {
            None
        };
        Some(Sense {
            key: s[2] & 0x0F,
            asc: s[12],
            ascq: s[13],
            information: info,
        })
    } else if p.sense_len == 0 {
        None
    } else {
        return Err(ProtocolError::SenseTooLong(p.sense_len));
    };
    let _ = p.data_len;
    Ok(ResponseFrame {
        session_id: p.session_id,
        request_id: p.request_id,
        status,
        sense,
        data_in: bytes[TRANSACT_LEN..].to_vec(),
    })
}

impl ResponseFrame {
    pub fn from_response(
        session_id: u32,
        request_id: u64,
        allocation_len: u32,
        mut r: Response,
    ) -> Self {
        r.data_in.truncate(allocation_len as usize);
        Self {
            session_id,
            request_id,
            status: r.status,
            sense: r.sense,
            data_in: r.data_in,
        }
    }
    /// Clean failure when the service is absent/dying: SRB completes with
    /// sense, never hangs the storage stack.
    pub fn service_unavailable(session_id: u32, request_id: u64) -> Self {
        Self {
            session_id,
            request_id,
            status: Status::CheckCondition,
            sense: Some(Sense::MEDIUM_NOT_PRESENT),
            data_in: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn request_round_trip() {
        let r = RequestFrame {
            session_id: 3,
            request_id: 42,
            cdb: vec![0x12, 0, 0, 0, 36, 0],
            data_out: vec![1, 2, 3],
            allocation_len: 36,
        };
        let bytes = encode_request(&r).unwrap();
        assert_eq!(bytes.len(), TRANSACT_LEN + 3);
        assert_eq!(decode_request(&bytes).unwrap(), r);
    }
    #[test]
    fn response_round_trip_with_sense() {
        let r = ResponseFrame {
            session_id: 3,
            request_id: 7,
            status: Status::CheckCondition,
            sense: Some(Sense::MEDIUM_NOT_PRESENT.with_information(9)),
            data_in: vec![],
        };
        assert_eq!(decode_response(&encode_response(&r).unwrap()).unwrap(), r);
    }
    #[test]
    fn malformed_rejected_not_panicked() {
        assert_eq!(decode_request(&[]), Err(ProtocolError::TooShort));
        assert_eq!(decode_request(&[0u8; 120]), Err(ProtocolError::BadMagic));
        let mut f = encode_request(&RequestFrame {
            session_id: 0,
            request_id: 1,
            cdb: vec![0],
            data_out: vec![],
            allocation_len: 0,
        })
        .unwrap();
        f.push(0);
        assert!(matches!(
            decode_request(&f),
            Err(ProtocolError::LengthMismatch { .. })
        ));
    }
    #[test]
    fn oversize_rejected() {
        let r = RequestFrame {
            session_id: 0,
            request_id: 1,
            cdb: vec![0; 17],
            data_out: vec![],
            allocation_len: 0,
        };
        assert_eq!(encode_request(&r), Err(ProtocolError::CdbTooLong(17)));
    }
    #[test]
    fn allocation_truncates() {
        let f = ResponseFrame::from_response(0, 1, 2, Response::good(vec![1, 2, 3, 4]));
        assert_eq!(f.data_in, vec![1, 2]);
    }
}
