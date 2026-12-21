use std::ffi::{CStr, c_char, c_int, c_longlong};

use parking_lot::Mutex;
use zerocast_obs::{
    ffi::{
        OBS_ICON_TYPE_DESKTOP_CAPTURE, OBS_LOG_INFO, OBS_SOURCE_ASYNC_VIDEO, OBS_SOURCE_AUDIO,
        ObsApi, ObsData, ObsProperties, ObsProperty, ObsSource, ObsSourceAudio, ObsSourceFrame,
        ObsSourceInfo, install_mock_obs_api,
    },
    obs_module_load, obs_module_unload,
};

struct SendInfo(ObsSourceInfo);
unsafe impl Send for SendInfo {}

static REGISTERED_INFO: Mutex<Option<SendInfo>> = Mutex::new(None);
static BLOG_LEVELS: Mutex<Vec<c_int>> = Mutex::new(Vec::new());

unsafe extern "C" fn mock_register_source_s(info: *const ObsSourceInfo, _size: usize) {
    if !info.is_null() {
        *REGISTERED_INFO.lock() = Some(SendInfo(unsafe { *info }));
    }
}

unsafe extern "C" fn mock_props_create() -> *mut ObsProperties {
    std::ptr::dangling_mut()
}

unsafe extern "C" fn mock_props_add_text(
    _p: *mut ObsProperties,
    _n: *const c_char,
    _d: *const c_char,
    _t: u32,
) -> *mut ObsProperty {
    std::ptr::dangling_mut()
}

unsafe extern "C" fn mock_props_add_int(
    _p: *mut ObsProperties,
    _n: *const c_char,
    _d: *const c_char,
    _min: c_int,
    _max: c_int,
    _step: c_int,
) -> *mut ObsProperty {
    std::ptr::dangling_mut()
}

unsafe extern "C" fn mock_props_add_bool(
    _p: *mut ObsProperties,
    _n: *const c_char,
    _d: *const c_char,
) -> *mut ObsProperty {
    std::ptr::dangling_mut()
}

unsafe extern "C" fn mock_props_add_list(
    _p: *mut ObsProperties,
    _n: *const c_char,
    _d: *const c_char,
    _t: u32,
    _f: u32,
) -> *mut ObsProperty {
    std::ptr::dangling_mut()
}

unsafe extern "C" fn mock_prop_list_add_string(
    _p: *mut ObsProperty,
    _n: *const c_char,
    _v: *const c_char,
) -> usize {
    0
}

unsafe extern "C" fn mock_prop_list_add_int(
    _p: *mut ObsProperty,
    _n: *const c_char,
    _v: c_longlong,
) -> usize {
    0
}

unsafe extern "C" fn mock_data_get_string(_data: *mut ObsData, _name: *const c_char) -> *const c_char {
    c"".as_ptr()
}

unsafe extern "C" fn mock_data_get_int(_data: *mut ObsData, _name: *const c_char) -> c_longlong {
    0
}

unsafe extern "C" fn mock_data_get_bool(_data: *mut ObsData, _name: *const c_char) -> bool {
    false
}

unsafe extern "C" fn mock_data_set_default_string(_: *mut ObsData, _: *const c_char, _: *const c_char) {}
unsafe extern "C" fn mock_data_set_default_int(_: *mut ObsData, _: *const c_char, _: c_longlong) {}
unsafe extern "C" fn mock_data_set_default_bool(_: *mut ObsData, _: *const c_char, _: bool) {}
unsafe extern "C" fn mock_output_video(_: *mut ObsSource, _: *const ObsSourceFrame) {}
unsafe extern "C" fn mock_output_audio(_: *mut ObsSource, _: *const ObsSourceAudio) {}
unsafe extern "C" fn mock_gettime_ns() -> u64 {
    1
}
unsafe extern "C" fn mock_video_format_get_parameters(
    _: u32,
    _: u32,
    _: *mut f32,
    _: *mut f32,
    _: *mut f32,
) -> bool {
    true
}

unsafe extern "C" fn mock_blog(level: c_int, _format: *const c_char, _: ...) {
    BLOG_LEVELS.lock().push(level);
}

#[test]
fn obs_module_load_and_callbacks_do_not_require_tokio_runtime() {
    assert!(tokio::runtime::Handle::try_current().is_err());

    install_mock_obs_api(ObsApi {
        obs_register_source_s: mock_register_source_s,
        obs_properties_create: mock_props_create,
        obs_properties_add_text: mock_props_add_text,
        obs_properties_add_int: mock_props_add_int,
        obs_properties_add_bool: mock_props_add_bool,
        obs_properties_add_list: mock_props_add_list,
        obs_property_list_add_string: mock_prop_list_add_string,
        obs_property_list_add_int: mock_prop_list_add_int,
        obs_data_get_string: mock_data_get_string,
        obs_data_get_int: mock_data_get_int,
        obs_data_get_bool: mock_data_get_bool,
        obs_data_set_default_string: mock_data_set_default_string,
        obs_data_set_default_int: mock_data_set_default_int,
        obs_data_set_default_bool: mock_data_set_default_bool,
        obs_source_output_video: mock_output_video,
        obs_source_output_audio: mock_output_audio,
        os_gettime_ns: mock_gettime_ns,
        video_format_get_parameters: mock_video_format_get_parameters,
        obs_enter_graphics: None,
        obs_leave_graphics: None,
        gs_texture_open_shared: None,
        gs_texture_destroy: None,
        gs_effect_get_param_by_name: None,
        gs_effect_set_texture: None,
        gs_draw_sprite: None,
        blog: Some(mock_blog),
    });

    assert!(unsafe { obs_module_load() });
    assert!(BLOG_LEVELS.lock().contains(&OBS_LOG_INFO));

    let info = REGISTERED_INFO
        .lock()
        .take()
        .expect("obs_register_source_s must be called")
        .0;
    assert_eq!(info.icon_type, OBS_ICON_TYPE_DESKTOP_CAPTURE);
    assert_eq!(
        info.output_flags,
        OBS_SOURCE_ASYNC_VIDEO | OBS_SOURCE_AUDIO
    );
    assert!(info.video_render.is_none());
    assert_eq!(
        unsafe { CStr::from_ptr(info.id) }.to_str().unwrap(),
        "zerocast_source"
    );

    let fake_settings = std::ptr::dangling_mut::<ObsData>();
    let fake_source = std::ptr::dangling_mut::<ObsSource>();

    unsafe { (info.get_defaults.unwrap())(fake_settings) };
    let props = unsafe { (info.get_properties.unwrap())(std::ptr::null_mut()) };
    assert!(!props.is_null());

    let ptr = unsafe { (info.create.unwrap())(fake_settings, fake_source) };
    assert!(!ptr.is_null());
    unsafe { (info.update.unwrap())(ptr, fake_settings) };
    let w = unsafe { (info.get_width.unwrap())(ptr) };
    let h = unsafe { (info.get_height.unwrap())(ptr) };
    assert_eq!((w, h), (0, 0));
    unsafe { (info.destroy.unwrap())(ptr) };

    unsafe { obs_module_unload() };
}
