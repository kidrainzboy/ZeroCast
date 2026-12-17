# Báo cáo kiểm tra lỗi & Log Report — OBS Studio không khởi động được khi nạp plugin ZeroCast (`v0.3.1` → `v0.3.2`)

- **Ngày kiểm tra**: `2026-12-17`
- **Phiên bản gặp lỗi**: `v0.3.1` (`zerocast-obs.dll`, kích thước `5,234,688` bytes, SHA-256 `BFA8720BA7D56A26FA0A42FAB507663F1FA52BD4CF49E8E75980E12D5A41B172`)
- **Phiên bản đã sửa & đóng gói lại**: `v0.3.2`
- **Môi trường tái hiện**: Windows 10/11 x64, OBS Studio `33.0.3.0` (`C:\Program Files\obs-studio\bin\64bit\obs64.exe`), plugin cài tại `C:\ProgramData\obs-studio\plugins\zerocast-obs\bin\64bit\zerocast-obs.dll`

---

## 1. Hiện tượng & Bằng chứng pháp y (Log OBS + Windows Event Log + Disassembly)

### 1.1 Triệu chứng người dùng
- Mở OBS Studio bình thường: `obs64.exe` chỉ xuất hiện ngắn trong Background Processes rồi tự đóng ngay, không mở được cửa sổ ứng dụng.
- Chỉ mở được OBS khi chạy Safe Mode (tắt plugin bên thứ ba) hoặc xoá thư mục `C:\ProgramData\obs-studio\plugins\zerocast-obs`.

### 1.2 Bằng chứng từ Log OBS (`%APPDATA%\obs-studio\logs\`)
- Hai lần khởi chạy gần nhất (`2026-12-17 16-33-37.txt` và `2026-12-17 16-37-35.txt`) đều dừng đột ngột ngay sau khi `distroav` nạp xong, đúng thời điểm OBS chuyển sang nạp `zerocast-obs.dll` theo thứ tự thư mục chữ cái:
  ```text
  16:37:41.836: [distroav] obs_module_load: you can haz DistroAV (Version 6.1.1)
  16:37:41.847: [distroav] obs_module_load: NDI library detected ('NDI SDK WIN64 16:08:06 Feb 17 2026 6.3.1.0')
  16:37:41.847: [distroav] NDI Version detected: 6.3.1.0
  16:37:41.847: [distroav] obs_module_load: NDI library initialized successfully
  16:37:41.850: [distroav] plugin loaded successfully (version 6.1.1)
  ```
- Không có dòng log nào từ `zerocast-obs` kịp ghi ra trước khi tiến trình thoát.

### 1.3 Bằng chứng từ Windows Application Event Log (Event ID `1000`)
- Các lần sập trong ngày `2026-12-17` đều ghi nhận lỗi trực tiếp trong `zerocast-obs.dll` với mã lỗi `__fastfail` (`0xc0000409`):
  ```text
  Faulting application name: obs64.exe, version: 33.0.3.0, time stamp: 0xc6cd0b47
  Faulting module name: zerocast-obs.dll, version: 0.0.0.0, time stamp: 0x6b23a807
  Exception code: 0xc0000409
  Fault offset: 0x0000000000363605
  Faulting module path: C:\ProgramData\obs-studio\plugins\zerocast-obs\bin\64bit\zerocast-obs.dll
  ```
- Dịch ngược `target\release\zerocast_obs.dll` tại RVA `0x363605` (`0x180363605`) bằng `dumpbin /DISASM` cho thấy chuỗi dữ liệu tại `0x445ddd`:
  ```text
  00000001803635EA: lea rdx,[180445DDDh]  ; "thread caused non-unwinding panic. aborting.\nfailed to write whole buffer"
  0000000180363602: push 7
  0000000180363604: pop rcx                ; FAST_FAIL_FATAL_APP_EXIT
  0000000180363605: int 29h
  ```
- Kết quả đối chiếu toàn bộ 26 symbol từ `C:\Program Files\obs-studio\bin\64bit\obs.dll` xác nhận mọi symbol OBS cần thiết đều tồn tại (không phải lỗi thiếu export).

---

## 2. Nguyên nhân gốc rễ (Root Causes)

1. **Nguyên nhân trực tiếp gây sập (`0xc0000409`): `MdnsBrowser::start()` gọi `tokio::spawn()` khi chưa có Tokio runtime**
   - Trong `crates/zerocast-obs/src/lib.rs`, `obs_module_load()` gọi `start_shared_mdns()` → `MdnsBrowser::start()` (`crates/zerocast-net/src/mdns.rs`).
   - `MdnsBrowser::start()` dùng `tokio::spawn(async move { ... })`.
   - OBS Studio gọi `obs_module_load()` từ luồng C++ chính của `obs64.exe`, nơi **không có Tokio reactor/runtime đang chạy**. Do đó `tokio::spawn` panic ngay lập tức (`there is no reactor running`).
   - Vì `obs_module_load` là `extern "C"` trong Rust edition 2024, panic không được phép unwind qua ranh giới ABI C và kích hoạt `thread caused non-unwinding panic. aborting.` (`int 29h` / `0xc0000409`), giết chết toàn bộ `obs64.exe` trước khi mở giao diện.
   - **Lý do test cũ bỏ sót**: `crates/zerocast-obs/tests/obs_abi.rs` chạy dưới `#[tokio::test]`, vô tình dựng sẵn Tokio runtime khi gọi `obs_module_load()`.

2. **Các lỗ hổng phòng vệ và ghi log đi kèm**:
   - Các hàm `extern "C"` trong `crates/zerocast-obs` chưa bọc `std::panic::catch_unwind`, nên bất kỳ panic nào đều làm sập cả OBS Studio.
   - `zerocast-obs` chỉ khởi tạo `tracing_subscriber` ghi ra `stderr` (vô hình với ứng dụng GUI `obs64.exe`), dùng mức `200` (`LOG_WARNING`) thay vì `300` (`LOG_INFO`) khi nạp plugin, và đặt `OBS_ICON_TYPE_DESKTOP_CAPTURE = 3` (Slideshow) thay vì `6` (Desktop Capture).
   - `obs_destroy()` trước đây chờ tối đa `1500ms` trên `done_rx` và thoát khi luồng nền còn giữ raw `source_ptr: usize`, tiềm ẩn use-after-free nếu phiên mạng đóng chậm.

---

## 3. Các sửa đổi đã thực hiện (`v0.3.2`)

| Hạng mục | File đã sửa | Nội dung khắc phục |
| :--- | :--- | :--- |
| **Loại bỏ phụ thuộc Tokio khỏi mDNS Browser** | `crates/zerocast-net/src/mdns.rs`, `tests/phase1_integration.rs` | Chuyển vòng lặp nhận sự kiện của `MdnsBrowser` từ `tokio::spawn` sang `std::thread::Builder` (`zerocast-mdns-browser`) dùng `receiver.recv_timeout(200ms)` + `AtomicBool` + `Drop`, giữ nguyên API `watch::Receiver`. Thêm unit/integration test `mdns_browser_starts_and_stops_without_tokio_runtime` (`#[test]` thuần không Tokio). |
| **FFI & Logging chuẩn OBS** | `crates/zerocast-obs/src/ffi.rs` | Sửa `OBS_ICON_TYPE_DESKTOP_CAPTURE = 6`; bổ sung `OBS_LOG_ERROR/WARNING/INFO/DEBUG`, `try_get_obs_api()`, `obs_blog()` (ghi đồng thời vào file log `tracing` và `blog()` của OBS), và `format_panic_payload()`. |
| **Rolling File Log & `catch_unwind` Entrypoint** | `crates/zerocast-obs/src/lib.rs` | Thêm `open_rolling_log_file("zerocast-obs.log")` tại `%APPDATA%\ZeroCast\ZeroCast\config\logs\zerocast-obs.log` (tự xoay vòng khi > 2 MiB); bọc `obs_module_load` và `obs_module_unload` trong `catch_unwind`; ghi rõ thông báo nạp plugin v`0.3.2` ở mức `OBS_LOG_INFO`. |
| **Bảo vệ `source_ptr` & `catch_unwind` Callback** | `crates/zerocast-obs/src/source.rs` | Bọc tất cả 7 callback `extern "C"` (`obs_create`, `obs_destroy`, `obs_get_width`, `obs_get_height`, `obs_update`, `obs_get_defaults`, `obs_get_properties`) trong `catch_unwind`; thay `expect()`/`unwrap()` bằng xử lý an toàn; đổi `source_ptr` thành `Arc<Mutex<usize>>` và đặt về `0` trong `obs_destroy`; throttle log lỗi kết nối qua `obs_blog`. |
| **Test không Tokio cho OBS Plugin** | `crates/zerocast-obs/tests/obs_no_runtime.rs` | Bổ sung test `#[test]` thuần (xác nhận `tokio::runtime::Handle::try_current().is_err()`) kiểm tra toàn bộ `obs_module_load` → `get_defaults` → `get_properties` → `create` → `update` → `get_width/height` → `destroy` → `obs_module_unload`. |
| **Nâng phiên bản `0.3.2`** | `Cargo.toml`, `installer/zerocast.iss`, `scripts/build-installer.ps1`, `README.md` | Đồng bộ phiên bản workspace, bộ cài Inno Setup, script đóng gói Portable/Setup và tài liệu lên `0.3.2`. |

---

## 4. Kết quả kiểm thử & Smoke Test

### 4.1 `cargo test --workspace` (**47/47 passed, 0 failed, 0 ignored**)
- `zerocast` (`zerocast-app`): **11/11 passed** (`65.25s`)
- `zerocast-daemon`: **2/2 passed**
- `zerocast-input` (`input_codec`): **1/1 passed**
- `zerocast-media` (unit): **2/2 passed**
- `zerocast-media` (`media_pipeline`): **7/7 passed** (`1.19s`)
- `zerocast-net` (`phase1_integration`, gồm `mdns_browser_starts_and_stops_without_tokio_runtime`): **7/7 passed** (`3.98s`)
- `zerocast-obs` (`obs_abi`): **1/1 passed** (`1.14s`)
- `zerocast-obs` (`obs_no_runtime`): **1/1 passed** (`0.01s`)
- `zerocast-protocol`: **9/9 passed** (`0.44s`)
- `zerocast-sync` (`sync_integration`): **6/6 passed** (`5.67s`)

### 4.2 Smoke Test trực tiếp DLL Release qua Python `ctypes` (không Tokio runtime)
Nạp trực tiếp `target\release\zerocast_obs.dll`:
- `obs_module_ver()` → `0x1e000000` (`30 << 24`)
- `obs_module_name()` → `b'ZeroCast OBS Source'`
- `obs_module_load()` (khi không nằm trong tiến trình `obs64.exe` có `obs.dll`) → trả về `False` an toàn, không panic/abort, đồng thời ghi log lỗi vào `zerocast-obs.log`.

---

## 5. Bộ cài đặt & Gói phát hành `v0.3.2`

Biên dịch thành công qua `powershell -NoProfile -ExecutionPolicy Bypass -File scripts\build-installer.ps1`:

- **Installer Windows x64**: `dist\ZeroCast-Setup-0.3.2-x64.exe`
  - Kích thước: `10,425,116` bytes (`9.94 MB`)
  - SHA-256: `C7CA6A6160D01AD19565E8A3FA4A4DC9F046D8AA3A750C4347E5F93D1E99DB1F`
- **Bản Portable Win64**: `dist\ZeroCast-0.3.2-win64-portable.zip`
  - Kích thước: `15,888,691` bytes (`15.15 MB`)
  - SHA-256: `C084A4F13ECCAF9E0C97A391403862F9E5F56DA05E0660F051E7D9DC3425231A`
