//! Hand-audited OBS Studio 30+/31+/33+ C-ABI FFI bindings resolved dynamically from `obs.dll`.

use std::{
    any::Any,
    ffi::{CStr, CString, c_char, c_int, c_longlong, c_void},
};

use parking_lot::RwLock;
use tracing::{debug, error, info, warn};
use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
use windows_core::PCSTR;

pub const LIBOBS_API_VER: u32 = 30 << 24;

pub const OBS_LOG_ERROR: c_int = 100;
pub const OBS_LOG_WARNING: c_int = 200;
pub const OBS_LOG_INFO: c_int = 300;
pub const OBS_LOG_DEBUG: c_int = 400;

pub const OBS_SOURCE_TYPE_INPUT: u32 = 0;
pub const OBS_SOURCE_VIDEO: u32 = 1 << 0;
pub const OBS_SOURCE_AUDIO: u32 = 1 << 1;
pub const OBS_SOURCE_ASYNC: u32 = 1 << 2;
pub const OBS_SOURCE_CUSTOM_DRAW: u32 = 1 << 3;
pub const OBS_SOURCE_ASYNC_VIDEO: u32 = OBS_SOURCE_VIDEO | OBS_SOURCE_ASYNC;
pub const OBS_ICON_TYPE_DESKTOP_CAPTURE: u32 = 6;

pub const VIDEO_FORMAT_NV12: u32 = 2;
pub const VIDEO_CS_709: u32 = 2;
pub const VIDEO_RANGE_PARTIAL: u32 = 1;

pub const AUDIO_FORMAT_FLOAT_PLANAR: u32 = 8;
pub const SPEAKERS_STEREO: u32 = 2;

pub const OBS_TEXT_DEFAULT: u32 = 0;
pub const OBS_TEXT_PASSWORD: u32 = 1;

pub const OBS_COMBO_TYPE_EDITABLE: u32 = 1;
pub const OBS_COMBO_TYPE_LIST: u32 = 2;

pub const OBS_COMBO_FORMAT_INT: u32 = 1;
pub const OBS_COMBO_FORMAT_STRING: u32 = 3;

pub const MAX_AV_PLANES: usize = 8;

#[repr(C)]
pub struct ObsModule {
    _private: [u8; 0],
}

#[repr(C)]
pub struct ObsSource {
    _private: [u8; 0],
}

#[repr(C)]
pub struct ObsData {
    _private: [u8; 0],
}

#[repr(C)]
pub struct ObsProperties {
    _private: [u8; 0],
}

#[repr(C)]
pub struct ObsProperty {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ObsSourceFrame {
    pub data: [*mut u8; MAX_AV_PLANES],
    pub linesize: [u32; MAX_AV_PLANES],
    pub width: u32,
    pub height: u32,
    pub timestamp: u64,
    pub format: u32,
    pub color_matrix: [f32; 16],
    pub full_range: bool,
    pub max_luminance: u16,
    pub color_range_min: [f32; 3],
    pub color_range_max: [f32; 3],
    pub flip: bool,
    pub flags: u8,
    pub trc: u8,
    pub refs: i32,
    pub prev_frame: bool,
}

impl Default for ObsSourceFrame {
    fn default() -> Self {
        Self {
            data: [std::ptr::null_mut(); MAX_AV_PLANES],
            linesize: [0; MAX_AV_PLANES],
            width: 0,
            height: 0,
            timestamp: 0,
            format: VIDEO_FORMAT_NV12,
            color_matrix: [0.0; 16],
            full_range: false,
            max_luminance: 0,
            color_range_min: [0.0; 3],
            color_range_max: [1.0; 3],
            flip: false,
            flags: 0,
            trc: 0,
            refs: 0,
            prev_frame: false,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ObsSourceAudio {
    pub data: [*const u8; MAX_AV_PLANES],
    pub frames: u32,
    pub speakers: u32,
    pub format: u32,
    pub samples_per_sec: u32,
    pub timestamp: u64,
}

impl Default for ObsSourceAudio {
    fn default() -> Self {
        Self {
            data: [std::ptr::null(); MAX_AV_PLANES],
            frames: 0,
            speakers: SPEAKERS_STEREO,
            format: AUDIO_FORMAT_FLOAT_PLANAR,
            samples_per_sec: 48_000,
            timestamp: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ObsSourceInfo {
    pub id: *const c_char,
    pub source_type: u32,
    pub output_flags: u32,
    pub get_name: Option<unsafe extern "C" fn(type_data: *mut c_void) -> *const c_char>,
    pub create: Option<unsafe extern "C" fn(settings: *mut ObsData, source: *mut ObsSource) -> *mut c_void>,
    pub destroy: Option<unsafe extern "C" fn(data: *mut c_void)>,
    pub get_width: Option<unsafe extern "C" fn(data: *mut c_void) -> u32>,
    pub get_height: Option<unsafe extern "C" fn(data: *mut c_void) -> u32>,
    pub get_defaults: Option<unsafe extern "C" fn(settings: *mut ObsData)>,
    pub get_properties: Option<unsafe extern "C" fn(data: *mut c_void) -> *mut ObsProperties>,
    pub update: Option<unsafe extern "C" fn(data: *mut c_void, settings: *mut ObsData)>,
    pub activate: Option<unsafe extern "C" fn(data: *mut c_void)>,
    pub deactivate: Option<unsafe extern "C" fn(data: *mut c_void)>,
    pub show: Option<unsafe extern "C" fn(data: *mut c_void)>,
    pub hide: Option<unsafe extern "C" fn(data: *mut c_void)>,
    pub video_tick: Option<unsafe extern "C" fn(data: *mut c_void, seconds: f32)>,
    pub video_render: Option<unsafe extern "C" fn(data: *mut c_void, effect: *mut c_void)>,
    pub filter_video: Option<unsafe extern "C" fn(data: *mut c_void, frame: *mut ObsSourceFrame) -> *mut ObsSourceFrame>,
    pub filter_audio: Option<unsafe extern "C" fn(data: *mut c_void, audio: *mut c_void) -> *mut c_void>,
    pub enum_active_sources: Option<unsafe extern "C" fn(data: *mut c_void, enum_callback: *mut c_void, param: *mut c_void)>,
    pub save: Option<unsafe extern "C" fn(data: *mut c_void, settings: *mut ObsData)>,
    pub load: Option<unsafe extern "C" fn(data: *mut c_void, settings: *mut ObsData)>,
    pub mouse_click: Option<unsafe extern "C" fn(data: *mut c_void, event: *const c_void, type_: i32, mouse_up: bool, click_count: u32)>,
    pub mouse_move: Option<unsafe extern "C" fn(data: *mut c_void, event: *const c_void, mouse_leave: bool)>,
    pub mouse_wheel: Option<unsafe extern "C" fn(data: *mut c_void, event: *const c_void, x_delta: i32, y_delta: i32)>,
    pub focus: Option<unsafe extern "C" fn(data: *mut c_void, focus: bool)>,
    pub key_click: Option<unsafe extern "C" fn(data: *mut c_void, event: *const c_void, key_up: bool)>,
    pub filter_remove: Option<unsafe extern "C" fn(data: *mut c_void, source: *mut ObsSource)>,
    pub type_data: *mut c_void,
    pub free_type_data: Option<unsafe extern "C" fn(type_data: *mut c_void)>,
    pub audio_render: Option<unsafe extern "C" fn(data: *mut c_void, ts_out: *mut u64, audio_output: *mut c_void, mixers: *mut u32, channels: usize, sample_rate: u64) -> bool>,
    pub enum_all_sources: Option<unsafe extern "C" fn(data: *mut c_void, enum_callback: *mut c_void, param: *mut c_void)>,
    pub transition_start: Option<unsafe extern "C" fn(data: *mut c_void)>,
    pub transition_stop: Option<unsafe extern "C" fn(data: *mut c_void)>,
    pub get_defaults2: Option<unsafe extern "C" fn(type_data: *mut c_void, settings: *mut ObsData)>,
    pub get_properties2: Option<unsafe extern "C" fn(data: *mut c_void, type_data: *mut c_void) -> *mut ObsProperties>,
    pub audio_mix: Option<unsafe extern "C" fn(data: *mut c_void, ts_out: *mut u64, audio_output: *mut c_void, mixers: usize, channels: u32, sample_rate: u64) -> bool>,
    pub icon_type: u32,
}

impl Default for ObsSourceInfo {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

/// Function pointer table dynamically bound to `obs.dll` (or mocked in unit/ABI tests).
#[derive(Clone, Copy)]
pub struct ObsApi {
    pub obs_register_source_s: unsafe extern "C" fn(info: *const ObsSourceInfo, size: usize),
    pub obs_properties_create: unsafe extern "C" fn() -> *mut ObsProperties,
    pub obs_properties_add_text: unsafe extern "C" fn(
        props: *mut ObsProperties,
        name: *const c_char,
        description: *const c_char,
        type_: u32,
    ) -> *mut ObsProperty,
    pub obs_properties_add_int: unsafe extern "C" fn(
        props: *mut ObsProperties,
        name: *const c_char,
        description: *const c_char,
        min: c_int,
        max: c_int,
        step: c_int,
    ) -> *mut ObsProperty,
    pub obs_properties_add_bool: unsafe extern "C" fn(
        props: *mut ObsProperties,
        name: *const c_char,
        description: *const c_char,
    ) -> *mut ObsProperty,
    pub obs_properties_add_list: unsafe extern "C" fn(
        props: *mut ObsProperties,
        name: *const c_char,
        description: *const c_char,
        type_: u32,
        format: u32,
    ) -> *mut ObsProperty,
    pub obs_property_list_add_string: unsafe extern "C" fn(
        p: *mut ObsProperty,
        name: *const c_char,
        val: *const c_char,
    ) -> usize,
    pub obs_property_list_add_int: unsafe extern "C" fn(
        p: *mut ObsProperty,
        name: *const c_char,
        val: c_longlong,
    ) -> usize,
    pub obs_data_get_string: unsafe extern "C" fn(data: *mut ObsData, name: *const c_char) -> *const c_char,
    pub obs_data_get_int: unsafe extern "C" fn(data: *mut ObsData, name: *const c_char) -> c_longlong,
    pub obs_data_get_bool: unsafe extern "C" fn(data: *mut ObsData, name: *const c_char) -> bool,
    pub obs_data_set_default_string: unsafe extern "C" fn(data: *mut ObsData, name: *const c_char, val: *const c_char),
    pub obs_data_set_default_int: unsafe extern "C" fn(data: *mut ObsData, name: *const c_char, val: c_longlong),
    pub obs_data_set_default_bool: unsafe extern "C" fn(data: *mut ObsData, name: *const c_char, val: bool),
    pub obs_source_output_video: unsafe extern "C" fn(source: *mut ObsSource, frame: *const ObsSourceFrame),
    pub obs_source_output_audio: unsafe extern "C" fn(source: *mut ObsSource, audio: *const ObsSourceAudio),
    pub os_gettime_ns: unsafe extern "C" fn() -> u64,
    pub video_format_get_parameters: unsafe extern "C" fn(
        color_space: u32,
        range: u32,
        matrix: *mut f32,
        range_min: *mut f32,
        range_max: *mut f32,
    ) -> bool,
    // Optional libobs graphics symbols for Phase 5 zero-copy shared GPU textures.
    pub obs_enter_graphics: Option<unsafe extern "C" fn()>,
    pub obs_leave_graphics: Option<unsafe extern "C" fn()>,
    pub gs_texture_open_shared: Option<unsafe extern "C" fn(handle: u32) -> *mut c_void>,
    pub gs_texture_destroy: Option<unsafe extern "C" fn(tex: *mut c_void)>,
    pub gs_effect_get_param_by_name:
        Option<unsafe extern "C" fn(effect: *mut c_void, name: *const c_char) -> *mut c_void>,
    pub gs_effect_set_texture: Option<unsafe extern "C" fn(param: *mut c_void, tex: *mut c_void)>,
    pub gs_draw_sprite:
        Option<unsafe extern "C" fn(tex: *mut c_void, flip: u32, width: u32, height: u32)>,
    pub blog: Option<unsafe extern "C" fn(log_level: c_int, format: *const c_char, ...)>,
}

static OBS_API: RwLock<Option<ObsApi>> = RwLock::new(None);

/// Installs a mock [`ObsApi`] table (for automated ABI tests).
pub fn install_mock_obs_api(api: ObsApi) {
    *OBS_API.write() = Some(api);
}

/// Returns the active [`ObsApi`], loading symbols from `obs.dll` if not already loaded.
pub fn try_get_obs_api() -> Result<ObsApi, String> {
    if let Some(api) = *OBS_API.read() {
        return Ok(api);
    }
    let loaded = ObsApi::load_from_process()?;
    *OBS_API.write() = Some(loaded);
    Ok(loaded)
}

/// Returns the active [`ObsApi`], loading symbols from `obs.dll` if not already loaded.
pub fn get_obs_api() -> Option<ObsApi> {
    try_get_obs_api().ok()
}

/// Logs a message to both `zerocast-obs.log` (via `tracing`) and OBS Studio's `blog` if available.
pub fn obs_blog(level: c_int, msg: &str) {
    match level {
        OBS_LOG_ERROR => error!("[zerocast-obs] {msg}"),
        OBS_LOG_WARNING => warn!("[zerocast-obs] {msg}"),
        OBS_LOG_INFO => info!("[zerocast-obs] {msg}"),
        _ => debug!("[zerocast-obs] {msg}"),
    }

    if let Some(api) = get_obs_api()
        && let Some(blog) = api.blog
    {
        let sanitized = msg.replace('\0', " ");
        if let Ok(c_msg) = CString::new(sanitized) {
            unsafe {
                blog(level, c"[zerocast-obs] %s".as_ptr(), c_msg.as_ptr());
            }
        }
    }
}

/// Formats a `std::panic::catch_unwind` payload for safe error logging across C-ABI boundaries.
pub fn format_panic_payload(payload: Box<dyn Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

unsafe fn resolve_sym<T: Copy>(
    module: windows::Win32::Foundation::HMODULE,
    name: &'static [u8],
) -> Result<T, String> {
    unsafe {
        let proc = GetProcAddress(module, PCSTR(name.as_ptr()))
            .ok_or_else(|| format!("missing obs.dll symbol: {}", String::from_utf8_lossy(name)))?;
        Ok(std::mem::transmute_copy(&proc))
    }
}

impl ObsApi {
    pub fn load_from_process() -> Result<Self, String> {
        unsafe {
            let module = GetModuleHandleA(PCSTR(c"obs.dll".as_ptr().cast()))
                .map_err(|e| format!("GetModuleHandleA(obs.dll) failed: {e}"))?;
            Ok(Self {
                obs_register_source_s: resolve_sym(module, b"obs_register_source_s\0")?,
                obs_properties_create: resolve_sym(module, b"obs_properties_create\0")?,
                obs_properties_add_text: resolve_sym(module, b"obs_properties_add_text\0")?,
                obs_properties_add_int: resolve_sym(module, b"obs_properties_add_int\0")?,
                obs_properties_add_bool: resolve_sym(module, b"obs_properties_add_bool\0")?,
                obs_properties_add_list: resolve_sym(module, b"obs_properties_add_list\0")?,
                obs_property_list_add_string: resolve_sym(module, b"obs_property_list_add_string\0")?,
                obs_property_list_add_int: resolve_sym(module, b"obs_property_list_add_int\0")?,
                obs_data_get_string: resolve_sym(module, b"obs_data_get_string\0")?,
                obs_data_get_int: resolve_sym(module, b"obs_data_get_int\0")?,
                obs_data_get_bool: resolve_sym(module, b"obs_data_get_bool\0")?,
                obs_data_set_default_string: resolve_sym(module, b"obs_data_set_default_string\0")?,
                obs_data_set_default_int: resolve_sym(module, b"obs_data_set_default_int\0")?,
                obs_data_set_default_bool: resolve_sym(module, b"obs_data_set_default_bool\0")?,
                obs_source_output_video: resolve_sym(module, b"obs_source_output_video\0")?,
                obs_source_output_audio: resolve_sym(module, b"obs_source_output_audio\0")?,
                os_gettime_ns: resolve_sym(module, b"os_gettime_ns\0")?,
                video_format_get_parameters: resolve_sym(module, b"video_format_get_parameters\0")?,
                obs_enter_graphics: resolve_sym(module, b"obs_enter_graphics\0").ok(),
                obs_leave_graphics: resolve_sym(module, b"obs_leave_graphics\0").ok(),
                gs_texture_open_shared: resolve_sym(module, b"gs_texture_open_shared\0").ok(),
                gs_texture_destroy: resolve_sym(module, b"gs_texture_destroy\0").ok(),
                gs_effect_get_param_by_name: resolve_sym(module, b"gs_effect_get_param_by_name\0").ok(),
                gs_effect_set_texture: resolve_sym(module, b"gs_effect_set_texture\0").ok(),
                gs_draw_sprite: resolve_sym(module, b"gs_draw_sprite\0").ok(),
                blog: resolve_sym(module, b"blog\0").ok(),
            })
        }
    }
}

/// Safely reads an `obs_data_get_string` pointer into a Rust `String`.
///
/// # Safety
/// `settings` must be null or a valid `obs_data_t*` pointer managed by OBS.
pub unsafe fn read_obs_string(api: &ObsApi, settings: *mut ObsData, key: &CStr) -> String {
    if settings.is_null() {
        return String::new();
    }
    unsafe {
        let ptr = (api.obs_data_get_string)(settings, key.as_ptr());
        if ptr.is_null() {
            return String::new();
        }
        CStr::from_ptr(ptr).to_string_lossy().into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn libobs_source_output_flag_bitmasks_match_obs_source_h() {
        assert_eq!(OBS_SOURCE_VIDEO, 0x01);
        assert_eq!(OBS_SOURCE_AUDIO, 0x02);
        assert_eq!(OBS_SOURCE_ASYNC, 0x04);
        assert_eq!(OBS_SOURCE_CUSTOM_DRAW, 0x08);
        assert_eq!(OBS_SOURCE_ASYNC_VIDEO, 0x05);
        assert_eq!(OBS_SOURCE_ASYNC_VIDEO | OBS_SOURCE_AUDIO, 0x07);

        let info = crate::source::build_source_info();
        assert_eq!(info.output_flags, 0x07);
        assert!(info.video_render.is_none());
    }
}
