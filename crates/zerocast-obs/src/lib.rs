//! Standalone OBS Studio 30+/31+/33+ Source Plugin (`zerocast_obs.dll`).

pub mod ffi;
pub mod source;

use std::{
    ffi::{CStr, c_char},
    sync::atomic::{AtomicUsize, Ordering},
};

use ffi::{LIBOBS_API_VER, ObsModule, ObsSourceInfo, get_obs_api};
use source::{build_source_info, start_shared_mdns, stop_shared_mdns};

static MODULE_PTR: AtomicUsize = AtomicUsize::new(0);

const MODULE_NAME: &CStr = c"ZeroCast OBS Source";
const MODULE_DESC: &CStr = c"Ultra-low-latency ZeroCast LAN screen + audio source (zero client UI required)";
const MODULE_AUTHOR: &CStr = c"ZeroCast";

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
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .try_init();

    let Some(api) = get_obs_api() else {
        return false;
    };

    start_shared_mdns();
    let info: ObsSourceInfo = build_source_info();
    unsafe {
        (api.obs_register_source_s)(&info, std::mem::size_of::<ObsSourceInfo>());
        if let Some(blog) = api.blog {
            blog(
                200, // LOG_INFO in libobs
                c"[zerocast-obs] Loaded ZeroCast OBS Source (%s)".as_ptr(),
                c"zerocast_source".as_ptr(),
            );
        }
    }
    true
}

/// Stops background discovery when OBS unloads the plugin.
///
/// # Safety
/// Called by OBS Studio runtime on shutdown.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn obs_module_unload() {
    stop_shared_mdns();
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
