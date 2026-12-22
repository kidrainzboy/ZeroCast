//! Native Windows low-latency input capture (WM_INPUT Raw Input),
//! SendInput scancode/mouse injection, and bidirectional clipboard sync.

pub mod capture;
pub mod clipboard;
pub mod codec;
pub mod error;
pub mod inject;

pub use capture::set_cursor_lock;
pub use clipboard::{ClipboardWatcher, read_clipboard_text, write_clipboard_text};
pub use codec::{decode_input_event, encode_input_event, encode_input_event_into};
pub use error::InputError;
pub use inject::{InputInjector, MonitorRect, Win32InputInjector, map_monitor_norm_to_virtual_desk};
