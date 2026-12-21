use thiserror::Error;

/// Errors returned by input encoding, raw input capture, SendInput injection, or clipboard sync.
#[derive(Debug, Error)]
pub enum InputError {
    #[error("serialization error: {0}")]
    Serialization(String),

    #[error("Win32 error: {0}")]
    Win32(String),

    #[error("SendInput injected {sent} of {expected} events")]
    PartialInject { sent: u32, expected: u32 },

    #[error("SendInput rejected ({sent}/{expected}): {reason}")]
    InjectRejected {
        sent: u32,
        expected: u32,
        reason: String,
    },
}

impl From<windows::core::Error> for InputError {
    fn from(err: windows::core::Error) -> Self {
        Self::Win32(err.to_string())
    }
}
