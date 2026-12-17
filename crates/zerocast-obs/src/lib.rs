//! Standalone OBS Studio 30+/31+/33+ Source Plugin (`zerocast_obs.dll`).

pub mod ffi;
pub mod source;

use std::{
    ffi::{CStr, c_char},
    sync::{
        Arc, Mutex, Once,
        atomic::{AtomicUsize, Ordering},
    },
};

use ffi::{
    LIBOBS_API_VER, OBS_LOG_ERROR, OBS_LOG_INFO, ObsModule, ObsSourceInfo, format_panic_payload,
    obs_blog, try_get_obs_api,
};
use source::{build_source_info, start_shared_mdns, stop_shared_mdns};

static MODULE_PTR: AtomicUsize = AtomicUsize::new(0);
static LOG_INIT: Once = Once::new();

const MODULE_NAME: &CStr = c"ZeroCast OBS Source";
const MODULE_DESC: &CStr = c"Ultra-low-latency ZeroCast LAN screen + audio source (zero client UI required)";
const MODULE_AUTHOR: &CStr = c"ZeroCast";

fn open_rolling_log_file(file_name: &str) -> Option<Arc<Mutex<std::fs::File>>> {
    let dir = zerocast_net::ServerIdentity::default_config_dir()
        .ok()?
        .join("logs");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(file_name);
    let truncate = std::fs::metadata(&path)
        .map(|m| m.len() > 2 * 1024 * 1024)
        .unwrap_or(false);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(!truncate)
        .truncate(truncate)
        .open(path)
        .ok()?;
    Some(Arc::new(Mutex::new(file)))
}

struct FileLogWriter(Option<Arc<Mutex<std::fs::File>>>);

impl std::io::Write for FileLogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Some(file) = &self.0
            && let Ok(mut guard) = file.lock()
        {
            let _ = std::io::Write::write_all(&mut *guard, buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Some(file) = &self.0
            && let Ok(mut guard) = file.lock()
        {
            let _ = std::io::Write::flush(&mut *guard);
        }
        Ok(())
    }
}

fn init_plugin_logging() {
    LOG_INIT.call_once(|| {
        let log_file = open_rolling_log_file("zerocast-obs.log");
        if log_file.is_some() {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| "info".into()),
                )
                .with_ansi(false)
                .with_writer(move || FileLogWriter(log_file.clone()))
                .try_init();
        }
    });
}

/// Stores the OBS module pointer passed on load.
///
/// # Safety
/// Called by OBS Studio during plugin initialization.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn obs_module_set_pointer(module: *mut ObsModule) {
    MODULE_PTR.store(module as usize, Ordering::Release);
}

/// Returns the OBS module pointer previously set by OBS Studio.
///
/// # Safety
/// Called by OBS Studio runtime.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn obs_current_module() -> *mut ObsModule {
    MODULE_PTR.load(Ordering::Acquire) as *mut ObsModule
}

/// Returns the targeted libobs API version.
///
/// # Safety
/// Called by OBS Studio runtime.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn obs_module_ver() -> u32 {
    LIBOBS_API_VER
}

/// Registers the ZeroCast OBS source with `obs.dll`.
///
/// # Safety
/// Called by OBS Studio runtime when loading the plugin DLL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn obs_module_load() -> bool {
    init_plugin_logging();

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let api = match try_get_obs_api() {
            Ok(api) => api,
            Err(err) => {
                tracing::error!(%err, "[zerocast-obs] failed to resolve obs.dll symbols");
                return false;
            }
        };

        start_shared_mdns();
        let info: ObsSourceInfo = build_source_info();
        unsafe {
            (api.obs_register_source_s)(&info, std::mem::size_of::<ObsSourceInfo>());
        }
        obs_blog(
            OBS_LOG_INFO,
            &format!(
                "Loaded ZeroCast OBS Source v{} (zerocast_source)",
                env!("CARGO_PKG_VERSION")
            ),
        );
        true
    }));

    match res {
        Ok(loaded) => loaded,
        Err(payload) => {
            obs_blog(
                OBS_LOG_ERROR,
                &format!("panic in obs_module_load: {}", format_panic_payload(payload)),
            );
            false
        }
    }
}

/// Stops background discovery when OBS unloads the plugin.
///
/// # Safety
/// Called by OBS Studio runtime on shutdown.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn obs_module_unload() {
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        obs_blog(OBS_LOG_INFO, "Unloading ZeroCast OBS Source");
        stop_shared_mdns();
    }));

    if let Err(payload) = res {
        obs_blog(
            OBS_LOG_ERROR,
            &format!(
                "panic in obs_module_unload: {}",
                format_panic_payload(payload)
            ),
        );
    }
}

/// Returns the human-readable plugin module name.
///
/// # Safety
/// Called by OBS Studio runtime.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn obs_module_name() -> *const c_char {
    MODULE_NAME.as_ptr()
}

/// Returns the plugin description string.
///
/// # Safety
/// Called by OBS Studio runtime.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn obs_module_description() -> *const c_char {
    MODULE_DESC.as_ptr()
}

/// Returns the plugin author string.
///
/// # Safety
/// Called by OBS Studio runtime.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn obs_module_author() -> *const c_char {
    MODULE_AUTHOR.as_ptr()
}
