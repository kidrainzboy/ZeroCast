use thiserror::Error;

/// Errors emitted by capture, D3D11 processing, Media Foundation codecs, and WASAPI audio.
#[derive(Debug, Error)]
pub enum MediaError {
    #[error("Win32/COM error: {0}")]
    Win32(String),

    #[error("no suitable hardware DXGI adapter found")]
    NoAdapter,

    #[error("monitor index {0} not found")]
    MonitorNotFound(u32),

    #[error("DXGI desktop duplication access lost (resolution/fullscreen switch)")]
    AccessLost,

    #[error("encoder initialization error: {0}")]
    EncoderInit(String),

    #[error("decoder initialization error: {0}")]
    DecoderInit(String),

    #[error("codec error: {0}")]
    CodecError(String),

    #[error("audio error: {0}")]
    AudioError(String),
}

impl From<windows_core::Error> for MediaError {
    fn from(err: windows_core::Error) -> Self {
        Self::Win32(format!("{err}"))
    }
}
