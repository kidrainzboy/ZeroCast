# Báo cáo kiểm tra & Khắc phục chồng chéo mật khẩu — Phát màn hình vs Đồng bộ (v0.3.1)

- **Ngày kiểm tra**: `2026-12-17`
- **Phạm vi**: `zerocast-protocol`, `zerocast-net`, `zerocast-daemon`, `zerocast-app`, `README.md`

---

## 1. Hiện tượng & 4 Nguyên nhân gốc rễ (Root Causes)

Khi rà soát luồng xác thực và cấu hình mật khẩu giữa **Kết nối / Phát màn hình** (`Control`, `ObsViewOnly`) và **Tệp & Đồng bộ** (`FileSync`), hệ thống tồn tại 4 điểm chồng chéo và lỗi vòng đời sau:

1. **Server dùng chung 1 mật khẩu duy nhất cho cả Phát màn hình và Đồng bộ**
   - `QuicServer` (`crates/zerocast-net/src/quic.rs`) chỉ lưu một trường `password: String` để xác thực mọi `ClientRole` (`Control`, `ObsViewOnly`, `FileSync`).
   - `UiSettings` (`crates/zerocast-app/src/settings.rs`) chỉ có `server_password`, khiến giao diện *Tệp & Đồng bộ* không có ô mật khẩu riêng và luôn khởi động daemon với `server_password`.
   - **Hệ quả**: Người được cấp quyền đồng bộ tệp có thể dùng chính mật khẩu đó để điều khiển màn hình hoặc kết nối OBS (và ngược lại).

2. **Lỗi vòng đời daemon khi đổi mật khẩu lúc dịch vụ còn lại đang bật**
   - Trong `SupervisorCmd::ApplyCapabilities` (`crates/zerocast-app/src/session.rs`), khi một trong hai dịch vụ đang chạy (`is_running_locally == true`), thao tác bật dịch vụ còn lại chỉ gửi `IpcRequest::SetCapabilities` mà không khởi động lại daemon và cũng chưa có `IpcRequest` cập nhật mật khẩu live.
   - **Hệ quả**: Mật khẩu mới không có hiệu lực cho đến khi người dùng tắt **cả hai** dịch vụ cùng lúc.

3. **Thiếu kiểm tra cô lập vai trò (Role Isolation) ở tầng xử lý luồng trên Daemon**
   - `crates/zerocast-daemon/src/main.rs` cho phép mọi phiên `Control | FileSync` mở `SYNC_STREAM_MAGIC`, và chưa chặn `StartStream` / `SwitchMonitor` / `RequestIdr` nếu phiên đang xác thực bằng `ClientRole::FileSync`.

4. **Chồng chéo tự điền (prefill) và lưu đọng mật khẩu cũ ở phía Client**
   - `AppUiState::default()`, `open_add_sync_dialog()` và `open_edit_sync_dialog()` lấy `settings.password` (mật khẩu Remote Desktop) làm mật khẩu mặc định cho *Đồng bộ thư mục* và *Gửi tệp nhanh*.
   - `build_server_presets()` dùng chung `saved_servers[].saved_password` của Remote Desktop cho dropdown chọn máy ở phần Sync; đồng thời khi chuyển sang máy chưa lưu mật khẩu (`None`), ô nhập không được đặt lại mà giữ nguyên mật khẩu của máy chọn trước đó.

---

## 2. Các sửa đổi đã thực hiện & Cải thiện Log lỗi

| Hạng mục | File đã sửa | Nội dung khắc phục |
| :--- | :--- | :--- |
| **Giao thức IPC** | `crates/zerocast-protocol/src/ipc.rs` | Thêm `IpcRequest::SetPasswords { screen_password, sync_password }` và unit test `set_passwords_ipc_roundtrip`. |
| **QUIC Server Auth & Log** | `crates/zerocast-net/src/quic.rs`, `tests/phase1_integration.rs` | Tách `screen_password` và `sync_password` (`Arc<RwLock<String>>`) trong `QuicServer`; thêm `bind_with_passwords`, `set_passwords`, `set_screen_password`, `set_sync_password` (giữ `bind` tương thích ngược). Phân biệt lỗi & log `warn!`: `"invalid screen sharing password"` vs `"invalid file sync password"`. |
| **Daemon CLI, Service, Role & Log** | `crates/zerocast-daemon/src/main.rs`, `service.rs` | Thêm `--sync-password` cho `server` & `install-service` (mặc định bằng `--password` trên CLI nếu bỏ trống); xử lý `IpcRequest::SetPasswords` live (chỉ log cờ `updated_screen`/`updated_sync`, **không** log plaintext password); log `distinct_sync_password` khi khởi động; chặn `SYNC_STREAM_MAGIC` trên non-`FileSync` và chặn `StartStream`/`SwitchMonitor`/`RequestIdr` trên `FileSync` kèm `warn!`; bổ sung log `warn!` cho `sync_single_peer` và `TriggerAdHocSend` khi lỗi. |
| **Tách cài đặt ứng dụng** | `crates/zerocast-app/src/settings.rs` | Thêm `sync_server_password`, `sync_client_password`, và `saved_sync_passwords` (keyed theo `ip:port`) với `#[serde(default ...)]` để tương thích ngược `ui_settings.json` cũ; thêm `upsert_saved_server_in_memory` và 2 unit test. |
| **Cập nhật mật khẩu live từ GUI** | `crates/zerocast-app/src/session.rs`, `main.rs` | Truyền đồng thời `screen_password` & `sync_password` khi spawn daemon và luôn gửi `IpcRequest::SetPasswords` trước `SetCapabilities` / `SendIpcEnsuringSync`. |
| **Tách giao diện & i18n** | `crates/zerocast-app/src/ui.rs`, `i18n.rs` | Làm rõ nhãn Việt/Anh cho *Mật khẩu phát màn hình* vs *Mật khẩu đồng bộ*; thêm ô **Mật khẩu đồng bộ (máy này)** ngay trong tab *Tệp & Đồng bộ* (cập nhật live khi `lost_focus`); tách hoàn toàn preset/prefill của Sync khỏi `settings.password` và `saved_servers[].saved_password`, reset về `sync_client_password` nếu máy chưa lưu mật khẩu Sync. |
| **Tài liệu** | `README.md`, `docs/BUG_REPORT_PASSWORD_SEPARATION_2026-12-17.md` | Cập nhật hướng dẫn `--sync-password`, tách mật khẩu Phát màn hình / Đồng bộ trong UI & bảng cổng bảo mật. |

---

## 3. Kết quả kiểm thử (`cargo test --workspace`)

Chạy toàn bộ workspace sau khi hoàn tất chỉnh sửa — **45/45 test đạt (0 lỗi, 0 bỏ qua)**:

- `zerocast` (`zerocast-app`): **11/11 passed** (`67.35s`, gồm `legacy_settings_deserialize_with_default_sync_passwords`, `upsert_saved_server_does_not_overwrite_sync_passwords`, `sync_and_screen_passwords_remain_isolated_in_ui_state`, và `files_and_sync_controls_never_clip_across_widths_and_dpi` qua các độ rộng `780..1600` và DPI `1.0..2.0`)
- `zerocast-daemon`: **2/2 passed** (`service_bin_path_quotes_exe_and_password`, `service_bin_path_includes_sync_password_when_provided`)
- `zerocast-input` (`input_codec`): **1/1 passed**
- `zerocast-media` (unit): **2/2 passed**
- `zerocast-media` (`media_pipeline`): **7/7 passed** (`1.23s`)
- `zerocast-net` (`phase1_integration`): **6/6 passed** (`3.91s`, gồm `quic_separate_screen_and_sync_passwords_and_live_update`)
- `zerocast-obs` (`obs_abi`): **1/1 passed** (`1.05s`)
- `zerocast-protocol`: **9/9 passed** (`0.46s`, gồm `set_passwords_ipc_roundtrip`)
- `zerocast-sync` (`sync_integration`): **6/6 passed** (`5.72s`)
