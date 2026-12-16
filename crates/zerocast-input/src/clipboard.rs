use windows::Win32::{
    Foundation::{HANDLE, HGLOBAL},
    System::{
        DataExchange::{
            CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
            OpenClipboard, SetClipboardData,
        },
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
    },
};

use crate::InputError;

const CF_UNICODETEXT_FMT: u32 = 13;

/// Reads UTF-8 text from the Windows clipboard if `CF_UNICODETEXT` is available.
pub fn read_clipboard_text() -> Result<Option<String>, InputError> {
    unsafe {
        if OpenClipboard(None).is_err() {
            return Ok(None);
        }
        let result = (|| -> Result<Option<String>, InputError> {
            let Ok(handle) = GetClipboardData(CF_UNICODETEXT_FMT) else {
                return Ok(None);
            };
            if handle.0.is_null() {
                return Ok(None);
            }
            let hglobal = HGLOBAL(handle.0);
            let ptr = GlobalLock(hglobal) as *const u16;
            if ptr.is_null() {
                return Ok(None);
            }
            let mut len = 0usize;
            while *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let text = String::from_utf16_lossy(slice);
            let _ = GlobalUnlock(hglobal);
            Ok(Some(text))
        })();
        let _ = CloseClipboard();
        result
    }
}

/// Writes UTF-8 text to the Windows clipboard as `CF_UNICODETEXT`.
pub fn write_clipboard_text(text: &str) -> Result<(), InputError> {
    unsafe {
        OpenClipboard(None)?;
        let res = (|| -> Result<(), InputError> {
            EmptyClipboard()?;
            let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            let byte_len = wide.len() * 2;
            let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len)?;
            let ptr = GlobalLock(hmem) as *mut u16;
            if ptr.is_null() {
                return Err(InputError::Win32("GlobalLock returned null".into()));
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
            let _ = GlobalUnlock(hmem);
            SetClipboardData(CF_UNICODETEXT_FMT, HANDLE(hmem.0))?;
            Ok(())
        })();
        let _ = CloseClipboard();
        res
    }
}

/// Polls Windows clipboard sequence number and suppresses remote-write echo loops.
#[derive(Debug, Default)]
pub struct ClipboardWatcher {
    last_seq: u32,
    last_written_hash: Option<[u8; 32]>,
}

impl ClipboardWatcher {
    pub fn new() -> Self {
        Self {
            last_seq: unsafe { GetClipboardSequenceNumber() },
            last_written_hash: None,
        }
    }

    /// Writes remote text to the local clipboard and records its hash to ignore the self-change event.
    pub fn apply_remote_text(&mut self, text: &str) -> Result<(), InputError> {
        self.last_written_hash = Some(*blake3::hash(text.as_bytes()).as_bytes());
        write_clipboard_text(text)?;
        self.last_seq = unsafe { GetClipboardSequenceNumber() };
        Ok(())
    }

    /// Returns `Some(text)` when the local clipboard changed due to a user copy/cut.
    pub fn poll_local_change(&mut self) -> Result<Option<String>, InputError> {
        let seq = unsafe { GetClipboardSequenceNumber() };
        if seq == self.last_seq {
            return Ok(None);
        }
        self.last_seq = seq;

        let Some(text) = read_clipboard_text()? else {
            return Ok(None);
        };
        let hash = *blake3::hash(text.as_bytes()).as_bytes();
        if self.last_written_hash == Some(hash) {
            return Ok(None);
        }
        self.last_written_hash = Some(hash);
        Ok(Some(text))
    }
}
