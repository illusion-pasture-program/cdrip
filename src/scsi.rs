//! Raw MMC (SCSI Multimedia Commands) access to an optical drive on Windows,
//! via IOCTL_SCSI_PASS_THROUGH_DIRECT. Everything the ripper knows about the
//! disc comes through here: no OS audio-CD abstraction sits in between.
//!
//! Command layouts follow the MMC-6 spec (T10/1836-D):
//!   INQUIRY 0x12, TEST UNIT READY 0x00, MODE SENSE(10) 0x5A,
//!   READ TOC/PMA/ATIP 0x43, READ SUB-CHANNEL 0x42, READ CD 0xBE,
//!   SET CD SPEED 0xBB, START STOP UNIT 0x1B, PREVENT/ALLOW MEDIUM REMOVAL 0x1E.

use anyhow::{Context, Result, anyhow, bail};
use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ffi::c_void;
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDriveTypeW, GetLogicalDrives, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const DRIVE_CDROM: u32 = 5;
const IOCTL_SCSI_PASS_THROUGH_DIRECT: u32 = 0x0004_D014;
const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
const SCSI_IOCTL_DATA_IN: u8 = 1;
const SCSI_IOCTL_DATA_UNSPECIFIED: u8 = 2;

pub const SECTOR_AUDIO: usize = 2352;
pub const C2_BYTES: usize = 294;

#[repr(C)]
struct ScsiPassThroughDirect {
    length: u16,
    scsi_status: u8,
    path_id: u8,
    target_id: u8,
    lun: u8,
    cdb_length: u8,
    sense_info_length: u8,
    data_in: u8,
    data_transfer_length: u32,
    timeout_value: u32,
    data_buffer: *mut c_void,
    sense_info_offset: u32,
    cdb: [u8; 16],
}

#[repr(C)]
struct SptdWithSense {
    sptd: ScsiPassThroughDirect,
    filler: u32,
    sense: [u8; 32],
}

/// Page-aligned DMA buffer (SPTI-direct requires the adapter's alignment mask;
/// 4 KiB satisfies every adapter).
struct AlignedBuf {
    ptr: *mut u8,
    len: usize,
}
impl AlignedBuf {
    fn new(len: usize) -> Self {
        let len = len.max(16);
        let ptr = unsafe { alloc_zeroed(Layout::from_size_align(len, 4096).unwrap()) };
        assert!(!ptr.is_null(), "out of memory");
        AlignedBuf { ptr, len }
    }
    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}
impl Drop for AlignedBuf {
    fn drop(&mut self) {
        unsafe { dealloc(self.ptr, Layout::from_size_align(self.len, 4096).unwrap()) }
    }
}

/// SCSI sense data decoded to (key, ASC, ASCQ).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sense {
    pub key: u8,
    pub asc: u8,
    pub ascq: u8,
}

#[derive(Debug)]
pub enum CmdError {
    /// The command reached the drive and it returned CHECK CONDITION.
    Check(Sense),
    /// The IOCTL itself failed (Win32 error code).
    Os(u32),
    /// Non-zero SCSI status without sense data.
    Status(u8),
}
impl std::fmt::Display for CmdError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CmdError::Check(s) => write!(
                f,
                "SCSI check condition: sense key {:02X} ASC {:02X} ASCQ {:02X} ({})",
                s.key,
                s.asc,
                s.ascq,
                describe_sense(*s)
            ),
            CmdError::Os(e) => write!(f, "DeviceIoControl failed, Win32 error {e}"),
            CmdError::Status(s) => write!(f, "SCSI status {s:02X}"),
        }
    }
}
impl std::error::Error for CmdError {}

pub fn describe_sense(s: Sense) -> &'static str {
    match (s.key, s.asc) {
        (0x02, 0x3A) => "no disc in drive",
        (0x02, 0x04) => "drive becoming ready",
        (0x02, _) => "not ready",
        (0x03, _) => "medium error (unreadable sector)",
        (0x04, _) => "hardware error",
        (0x05, 0x21) => "LBA out of range",
        (0x05, 0x64) => "illegal mode for this track",
        (0x05, _) => "illegal request",
        (0x06, 0x28) => "medium changed",
        (0x06, 0x29) => "drive reset",
        (0x06, _) => "unit attention",
        _ => "other",
    }
}

pub struct Drive {
    handle: HANDLE,
    pub letter: char,
    /// Largest transfer the storage adapter accepts in one command (bytes).
    pub max_transfer: usize,
}

unsafe impl Send for Drive {}

impl Drop for Drive {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.handle) };
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Inquiry {
    pub vendor: String,
    pub product: String,
    pub revision: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Capabilities {
    /// MODE SENSE page 2Ah byte 5 bit 0.
    pub cdda_supported: bool,
    /// Byte 5 bit 1: "CD-DA stream is accurate" (drive can resume a read at an exact sample position).
    pub cdda_accurate_stream: bool,
    /// Byte 5 bit 4: drive can return C2 error pointers.
    pub c2_pointers: bool,
    /// Bytes 12-13: drive buffer size in KiB.
    pub buffer_kib: u32,
    /// Bytes 8-9 (obsolete in MMC-6 but still populated): max read speed, KB/s.
    pub max_read_kbps: u32,
}

/// Enumerate drive letters Windows classifies as optical.
pub fn list_cd_letters() -> Vec<char> {
    let mask = unsafe { GetLogicalDrives() };
    let mut out = vec![];
    for i in 0..26u32 {
        if mask & (1 << i) != 0 {
            let letter = (b'A' + i as u8) as char;
            let root: Vec<u16> = format!("{letter}:\\").encode_utf16().chain([0]).collect();
            if unsafe { GetDriveTypeW(root.as_ptr()) } == DRIVE_CDROM {
                out.push(letter);
            }
        }
    }
    out
}

impl Drive {
    pub fn open(letter: char) -> Result<Drive> {
        let letter = letter.to_ascii_uppercase();
        let path: Vec<u16> = format!("\\\\.\\{letter}:").encode_utf16().chain([0]).collect();
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let e = unsafe { GetLastError() };
            bail!("cannot open drive {letter}: (Win32 error {e}){}", if e == 5 { " — access denied" } else { "" });
        }
        let mut d = Drive { handle, letter, max_transfer: 65536 };
        if let Ok(mt) = d.query_max_transfer() {
            if mt >= SECTOR_AUDIO {
                d.max_transfer = mt;
            }
        }
        Ok(d)
    }

    /// IOCTL_STORAGE_QUERY_PROPERTY / StorageAdapterProperty → STORAGE_ADAPTER_DESCRIPTOR.
    /// MaximumTransferLength is at byte 8, MaximumPhysicalPages at byte 12.
    fn query_max_transfer(&self) -> Result<usize> {
        // STORAGE_PROPERTY_QUERY { PropertyId = StorageAdapterProperty(1), QueryType = PropertyStandardQuery(0), AdditionalParameters[1] }
        let query: [u32; 3] = [1, 0, 0];
        let mut out = [0u8; 64];
        let mut ret = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                self.handle,
                IOCTL_STORAGE_QUERY_PROPERTY,
                query.as_ptr() as *const c_void,
                12,
                out.as_mut_ptr() as *mut c_void,
                out.len() as u32,
                &mut ret,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || ret < 16 {
            bail!("adapter query failed");
        }
        let max_len = u32::from_le_bytes(out[8..12].try_into().unwrap()) as usize;
        let max_pages = u32::from_le_bytes(out[12..16].try_into().unwrap()) as usize;
        // Each physical page is 4 KiB; a transfer spanning N pages may need N+1 if unaligned —
        // our buffer is page-aligned so (pages * 4096) is the real bound.
        let by_pages = if max_pages > 0 { max_pages.saturating_sub(1) * 4096 } else { usize::MAX };
        Ok(max_len.min(by_pages))
    }

    /// Execute one CDB. `data_len` bytes are read into the returned buffer (DATA IN),
    /// or no data phase if `data_len == 0`.
    pub fn exec(&self, cdb: &[u8], data_len: usize, timeout_s: u32) -> std::result::Result<Vec<u8>, CmdError> {
        let buf = AlignedBuf::new(data_len);
        let mut s = SptdWithSense {
            sptd: ScsiPassThroughDirect {
                length: std::mem::size_of::<ScsiPassThroughDirect>() as u16,
                scsi_status: 0,
                path_id: 0,
                target_id: 0,
                lun: 0,
                cdb_length: cdb.len() as u8,
                sense_info_length: 32,
                data_in: if data_len > 0 { SCSI_IOCTL_DATA_IN } else { SCSI_IOCTL_DATA_UNSPECIFIED },
                data_transfer_length: data_len as u32,
                timeout_value: timeout_s,
                data_buffer: if data_len > 0 { buf.ptr as *mut c_void } else { std::ptr::null_mut() },
                sense_info_offset: std::mem::offset_of!(SptdWithSense, sense) as u32,
                cdb: [0; 16],
            },
            filler: 0,
            sense: [0; 32],
        };
        s.sptd.cdb[..cdb.len()].copy_from_slice(cdb);
        let size = std::mem::size_of::<SptdWithSense>() as u32;
        let mut ret = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                self.handle,
                IOCTL_SCSI_PASS_THROUGH_DIRECT,
                &s as *const _ as *const c_void,
                size,
                &mut s as *mut _ as *mut c_void,
                size,
                &mut ret,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(CmdError::Os(unsafe { GetLastError() }));
        }
        if s.sptd.scsi_status != 0 {
            // Fixed-format sense (0x70/0x71): key at byte 2, ASC 12, ASCQ 13.
            // Descriptor-format (0x72/0x73): key at 1, ASC 2, ASCQ 3.
            let sb = &s.sense;
            let sense = match sb[0] & 0x7F {
                0x70 | 0x71 => Some(Sense { key: sb[2] & 0x0F, asc: sb[12], ascq: sb[13] }),
                0x72 | 0x73 => Some(Sense { key: sb[1] & 0x0F, asc: sb[2], ascq: sb[3] }),
                _ => None,
            };
            return Err(match sense {
                Some(se) => CmdError::Check(se),
                None => CmdError::Status(s.sptd.scsi_status),
            });
        }
        Ok(buf.as_slice()[..data_len].to_vec())
    }

    pub fn inquiry(&self) -> Result<Inquiry> {
        let d = self.exec(&[0x12, 0, 0, 0, 96, 0], 96, 10)?;
        let s = |r: std::ops::Range<usize>| String::from_utf8_lossy(&d[r]).trim().to_string();
        Ok(Inquiry { vendor: s(8..16), product: s(16..32), revision: s(32..36) })
    }

    /// TEST UNIT READY. Ok(()) when a disc is loaded and readable.
    pub fn test_unit_ready(&self) -> std::result::Result<(), CmdError> {
        self.exec(&[0, 0, 0, 0, 0, 0], 0, 10).map(|_| ())
    }

    /// Wait up to `secs` for the drive to report ready (spin-up after tray close).
    pub fn wait_ready(&self, secs: u32) -> Result<()> {
        let mut last = None;
        for _ in 0..secs * 2 {
            match self.test_unit_ready() {
                Ok(()) => return Ok(()),
                Err(CmdError::Check(s)) if s.key == 0x02 && s.asc == 0x3A => {
                    bail!("no disc in drive {}:", self.letter)
                }
                Err(e) => last = Some(e),
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        Err(anyhow!("drive {}: not ready: {}", self.letter, last.map(|e| e.to_string()).unwrap_or_default()))
    }

    /// MODE SENSE(10), page 2Ah (CD/DVD Capabilities and Mechanical Status).
    pub fn capabilities(&self) -> Result<Capabilities> {
        let d = self.exec(&[0x5A, 0x08, 0x2A, 0, 0, 0, 0, 0x01, 0x00, 0], 256, 10)?;
        // 8-byte mode parameter header; block descriptor length at bytes 6-7 (DBD=1 so normally 0).
        let bdl = u16::from_be_bytes([d[6], d[7]]) as usize;
        let p = &d[8 + bdl..];
        if p[0] & 0x3F != 0x2A {
            bail!("unexpected mode page {:02X}", p[0]);
        }
        Ok(Capabilities {
            cdda_supported: p[5] & 0x01 != 0,
            cdda_accurate_stream: p[5] & 0x02 != 0,
            c2_pointers: p[5] & 0x10 != 0,
            max_read_kbps: u16::from_be_bytes([p[8], p[9]]) as u32,
            buffer_kib: u16::from_be_bytes([p[12], p[13]]) as u32,
        })
    }

    /// READ TOC/PMA/ATIP. `format` 0 = TOC, 1 = session info, 5 = CD-TEXT. LBA addressing.
    pub fn read_toc_raw(&self, format: u8, track: u8) -> Result<Vec<u8>> {
        // First fetch the 4-byte header to learn the full length, then fetch everything.
        let cdb = |len: u16| [0x43, 0x00, format & 0x0F, 0, 0, 0, track, (len >> 8) as u8, len as u8, 0];
        let head = self.exec(&cdb(4), 4, 20)?;
        let total = (u16::from_be_bytes([head[0], head[1]]) as usize + 2).min(0xFFFE);
        if total <= 4 {
            return Ok(head);
        }
        let d = self.exec(&cdb(total as u16), total, 20)?;
        Ok(d)
    }

    /// READ SUB-CHANNEL with SubQ=1. format 2 = Media Catalog Number, 3 = ISRC.
    pub fn read_subchannel(&self, format: u8, track: u8) -> Result<Vec<u8>> {
        // 5 s: a drive that hasn't found the Q-subchannel item by then won't find it.
        Ok(self.exec(&[0x42, 0x00, 0x40, format, 0, 0, track, 0, 48, 0], 48, 5)?)
    }

    /// READ CD (0xBE) for CD-DA. Returns `count` sectors of 2352 bytes, optionally each
    /// followed by 294 bytes of C2 error pointers (one bit per audio byte, MSB first).
    ///
    /// CDB: byte1 bits 2-4 expected sector type = 001b (CD-DA); bytes 2-5 LBA;
    /// bytes 6-8 transfer length; byte9 = 0x10 (user data) | 0x02 (C2 error block, 294 bytes).
    pub fn read_cd(&self, lba: i32, count: u32, c2: bool) -> std::result::Result<Vec<u8>, CmdError> {
        let per = SECTOR_AUDIO + if c2 { C2_BYTES } else { 0 };
        let l = lba as u32;
        let cdb = [
            0xBE,
            0x04,
            (l >> 24) as u8,
            (l >> 16) as u8,
            (l >> 8) as u8,
            l as u8,
            (count >> 16) as u8,
            (count >> 8) as u8,
            count as u8,
            if c2 { 0x12 } else { 0x10 },
            0x00,
            0x00,
        ];
        // 30 s per command: generous for a drive's own internal retries on a bad sector,
        // but a hung drive surfaces as an error instead of a stall.
        self.exec(&cdb, per * count as usize, 30)
    }

    /// SET CD SPEED. `kbps` = 0xFFFF for maximum. 1x CD-DA = 176.4 KB/s.
    pub fn set_speed(&self, kbps: u16) -> Result<()> {
        self.exec(&[0xBB, 0, (kbps >> 8) as u8, kbps as u8, 0xFF, 0xFF, 0, 0, 0, 0, 0, 0], 0, 10)?;
        Ok(())
    }

    /// START STOP UNIT with LoEj=1: Start=0 ejects, Start=1 loads.
    pub fn eject(&self, load: bool) -> Result<()> {
        let _ = self.exec(&[0x1E, 0, 0, 0, 0, 0], 0, 10); // allow medium removal
        self.exec(&[0x1B, 0, 0, 0, if load { 0x03 } else { 0x02 }, 0], 0, 30)?;
        Ok(())
    }
}

pub fn open_auto(letter: Option<char>) -> Result<Drive> {
    let letter = match letter {
        Some(l) => l,
        None => {
            let all = list_cd_letters();
            match all.as_slice() {
                [] => bail!("no optical drive found"),
                [one] => *one,
                many => bail!(
                    "several optical drives found ({}); pick one with --drive",
                    many.iter().map(|c| format!("{c}:")).collect::<Vec<_>>().join(", ")
                ),
            }
        }
    };
    Drive::open(letter).with_context(|| format!("opening drive {letter}:"))
}
