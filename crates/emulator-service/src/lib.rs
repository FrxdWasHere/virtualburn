//! Phase 4 user-mode emulator service core.
//!
//! Owns the one `MmcDrive`, executes forwarded CDBs from the StorPort shim
//! (driver-protocol frames), and exposes media control (insert/eject/load/
//! status) for the desktop app. Transport (inverted-call IOCTLs on Windows,
//! local pipe for control) is deliberately outside this crate so the core is
//! testable on any OS; the Windows host binary wires transports to
//! [`Service::handle_frame`] / [`Service::control`].
//!
//! Failure rule: shutdown or a dead transport fails every pending request
//! with sense (`service_unavailable`) — an SRB must never hang because the
//! service went away, and the image is left in its persisted state, never
//! silently finalised.

#![forbid(unsafe_code)]

use driver_protocol::{
    decode_request, encode_response, ProtocolError, RequestFrame, ResponseFrame,
};
use mmc_emulator::{DriveSnapshot, MmcDrive, MmcError};
use std::collections::VecDeque;
use std::path::PathBuf;
use virtualburn_core::MediaDefinition;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Control {
    InsertBlank {
        backing_path: PathBuf,
        media: MediaDefinition,
    },
    InsertExisting {
        backing_path: PathBuf,
    },
    Eject,
    Load,
    Status,
}

#[derive(Debug)]
pub enum ControlReply {
    Ok,
    Status(DriveSnapshot),
    Error(String),
}

pub struct Service {
    drive: MmcDrive,
    pending: VecDeque<RequestFrame>,
    accepting: bool,
    trace: bool,
}

impl Default for Service {
    fn default() -> Self {
        Self::new()
    }
}

impl Service {
    pub fn new() -> Self {
        Self {
            drive: MmcDrive::new(),
            pending: VecDeque::new(),
            accepting: true,
            trace: false,
        }
    }
    pub fn set_trace(&mut self, on: bool) {
        self.trace = on;
    }
    pub fn snapshot(&self) -> DriveSnapshot {
        self.drive.snapshot()
    }
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Queue a forwarded CDB (inverted-call arrival). Returns false when
    /// shutting down; caller must then complete the SRB with
    /// `ResponseFrame::service_unavailable`.
    pub fn enqueue(&mut self, frame: RequestFrame) -> bool {
        if !self.accepting {
            return false;
        }
        self.pending.push_back(frame);
        true
    }

    /// Execute the oldest pending CDB, if any. One at a time, in order:
    /// MMC sequential-write semantics depend on command order.
    pub fn run_next(&mut self) -> Option<ResponseFrame> {
        let req = self.pending.pop_front()?;
        let response = self.drive.execute(&req.cdb, &req.data_out);
        if self.trace {
            eprintln!(
                "{}",
                mmc_emulator::trace_line(&req.cdb, req.data_out.len(), &response)
            );
        }
        Some(ResponseFrame::from_response(
            req.session_id,
            req.request_id,
            req.allocation_len,
            response,
        ))
    }

    /// Convenience for transports: bytes in, bytes out.
    pub fn handle_frame(&mut self, bytes: &[u8]) -> Result<Vec<u8>, ProtocolError> {
        let req = decode_request(bytes)?;
        if !self.enqueue(req.clone()) {
            return encode_response(&ResponseFrame::service_unavailable(
                req.session_id,
                req.request_id,
            ));
        }
        // Drain in order; the response for this request is the one whose id
        // matches (earlier queued requests are executed first, their
        // responses belong to their own inverted calls in the real host;
        // this synchronous helper is for tests/simple transports).
        let mut mine = None;
        while let Some(resp) = self.run_next() {
            if resp.request_id == req.request_id {
                mine = Some(resp);
                break;
            }
        }
        encode_response(&mine.expect("enqueued request must execute"))
    }

    pub fn control(&mut self, control: Control) -> ControlReply {
        let result: Result<Option<DriveSnapshot>, MmcError> = match control {
            Control::InsertBlank {
                backing_path,
                media,
            } => self.drive.insert_blank(&backing_path, media).map(|_| None),
            Control::InsertExisting { backing_path } => {
                self.drive.insert_existing(&backing_path).map(|_| None)
            }
            Control::Eject => self.drive.eject().map(|_| None),
            Control::Load => self.drive.load().map(|_| None),
            Control::Status => Ok(Some(self.drive.snapshot())),
        };
        match result {
            Ok(Some(s)) => ControlReply::Status(s),
            Ok(None) => ControlReply::Ok,
            Err(e) => ControlReply::Error(e.to_string()),
        }
    }

    /// Stop accepting work and fail everything pending with sense.
    pub fn shutdown(&mut self) -> Vec<ResponseFrame> {
        self.accepting = false;
        self.pending
            .drain(..)
            .map(|r| ResponseFrame::service_unavailable(r.session_id, r.request_id))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use driver_protocol::{decode_response, encode_request};
    use virtualburn_core::MediaType;

    fn inquiry(id: u64) -> Vec<u8> {
        encode_request(&RequestFrame {
            session_id: 0,
            request_id: id,
            cdb: vec![0x12, 0, 0, 0, 36, 0],
            data_out: vec![],
            allocation_len: 36,
        })
        .unwrap()
    }

    #[test]
    fn inquiry_through_service_reports_cdrom() {
        let mut svc = Service::new();
        let resp = decode_response(&svc.handle_frame(&inquiry(1)).unwrap()).unwrap();
        assert_eq!(resp.request_id, 1);
        assert_eq!(resp.data_in[0] & 0x1F, 5); // CD-ROM peripheral type
        assert_eq!(resp.data_in[1] & 0x80, 0x80); // removable
    }

    #[test]
    fn insert_eject_status_control() {
        let dir = std::env::temp_dir().join(format!("vb-svc-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("blank.vb");
        let _ = std::fs::remove_file(&path);
        let mut svc = Service::new();
        let media = MediaDefinition::custom(MediaType::CdR, 1000).unwrap();
        assert!(matches!(
            svc.control(Control::InsertBlank {
                backing_path: path.clone(),
                media
            }),
            ControlReply::Ok
        ));
        match svc.control(Control::Status) {
            ControlReply::Status(s) => assert!(s.media_present),
            other => panic!("{other:?}"),
        }
        assert!(matches!(svc.control(Control::Eject), ControlReply::Ok));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutdown_fails_pending_with_sense() {
        let mut svc = Service::new();
        assert!(svc.enqueue(RequestFrame {
            session_id: 0,
            request_id: 9,
            cdb: vec![0; 6],
            data_out: vec![],
            allocation_len: 0
        }));
        let failed = svc.shutdown();
        assert_eq!(failed.len(), 1);
        assert!(failed[0].sense.is_some());
        assert!(!svc.enqueue(RequestFrame {
            session_id: 0,
            request_id: 10,
            cdb: vec![0; 6],
            data_out: vec![],
            allocation_len: 0
        }));
    }
}
