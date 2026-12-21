# ZeroCast — Danh sách lỗi cần sửa (2026-12-19)

- **Phiên bản hiện tại**: `0.4.1`
- **Trạng thái**: Đã khắc phục (Resolved)
- **Lưu ý cho Agent**: Đã cập nhật phiên bản đồng bộ `0.4.0` → `0.4.1` theo quy tắc trong `AGENTS.md`.

---

## 1. Client không thể click chuột điều khiển Server khi Task Manager đang mở

- **Mô tả lỗi**: Khi cửa sổ **Task Manager** đang mở và hiển thị trên máy Server, phía Client không thể thao tác click chuột để điều khiển Server. Nếu minimize (thu nhỏ) Task Manager xuống thì Client lại thao tác click chuột bình thường.
- **Crate liên quan**: `crates/zerocast-input`, `crates/zerocast-daemon`, `crates/zerocast-app`
- **Gợi ý hướng kiểm tra**:
  - Kiểm tra cơ chế **UIPI (User Interface Privilege Isolation)** trên Windows: Task Manager chạy ở mức quyền elevated (Admin/High Integrity). Nếu tiến trình inject input (`SendInput`) bên Server chỉ chạy ở mức Medium Integrity (không có quyền Admin hoặc `uiAccess="true"` / Windows Service chạy trong session phù hợp), Windows sẽ chặn toàn bộ sự kiện chuột/phím gửi tới cửa sổ elevated hoặc khi cửa sổ elevated đang chiếm focus/hit-test.
  - Đánh giá phương án xử lý: chạy daemon/input injector với quyền elevated (hoặc Windows Service + helper có `uiAccess`), hoặc thông báo rõ trạng thái giới hạn UIPI trên UI nếu chưa chạy ở chế độ elevated.
- **Trạng thái**: ✅ Đã khắc phục ở `0.4.1` (Phương án B + nút Admin dự phòng).
  - `zerocast-input`: bổ sung `OpenInputDesktop` / `SetThreadDesktop` tự động gắn đúng desktop tương tác (`Default`/`Winlogon`) và báo rõ `GetLastError()` qua `InputError::InjectRejected`.
  - `zerocast-net`: gán DACL cho Named Pipe IPC (`D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;AU)`, `reject_remote_clients(true)`) để GUI Medium-integrity giao tiếp được với daemon quyền Admin/SYSTEM.
  - `zerocast-daemon`: chuyển `ZeroCastService` (Session-0) thành supervisor nhân bản token SYSTEM + `SetTokenInformation(TokenSessionId)` spawn worker `--service-worker server` trong console session tương tác (vượt UIPI, UAC & màn hình khoá); log rate-limited lỗi `SendInput`; dùng `%PUBLIC%\Downloads\ZeroCast` cho thư mục nhận mặc định khi chạy dưới quyền Service. `InstallService` tự cập nhật cấu hình qua `ChangeServiceConfigW` nếu dịch vụ đã tồn tại.
  - `zerocast-protocol` / `zerocast-app`: báo `elevated` & `running_as_service` qua IPC, hiển thị badge quyền trên tab Server và cảnh báo UIPI kèm nút **"Khởi động lại với quyền Admin"** (`ShellExecuteW` `"runas"`).

---

## 2. Lỗi đồng bộ file gây conflict khi file đang mở (đặc biệt là file document có thể chỉnh sửa)

- **Mô tả lỗi**: Trong quá trình đồng bộ file, nếu file đang ở trạng thái mở (đặc biệt các định dạng document cho phép edit như `.ppt`/`.pptx`, `.doc`/`.docx`, `.txt`, v.v.) sẽ xảy ra lỗi / xung đột (conflict).
- **Crate liên quan**: `crates/zerocast-sync`, `crates/zerocast-app`
- **Gợi ý hướng kiểm tra**:
  - Kiểm tra hành vi file locking trên Windows (ví dụ: Microsoft Office giữ exclusive write lock và tạo file tạm dạng `~$*.docx`, `~$*.pptx`, `.tmp`).
  - Kiểm tra việc lọc (ignore) các file tạm/lock file của Office và editor để tránh trigger sync thừa hoặc conflict giả.
  - Kiểm tra cơ chế đọc/ghi an toàn khi file đang bị lock:
    - Mở đọc với share mode phù hợp (`FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`) hoặc cơ chế retry/backoff khi không thể ghi đè file đang mở.
    - Ghi vào file tạm rồi atomic rename; nếu đích đang bị lock, xếp hàng chờ (deferred retry) hoặc tạo bản conflict rõ ràng thay vì fail/corrupt đồng bộ.
  - Kiểm tra debounce cho file watcher khi editor lưu file nhiều bước (save-to-temp + rename).
  - Hãy tham khảo cách Syncthing đồng bộ
- **Trạng thái**: ✅ Đã khắc phục ở `0.4.1`.
  - `ignore_rules.rs`: thêm ignore mặc định (không phân biệt hoa/thường) cho `~$*`, `~WRL*.tmp`, `.~lock.*`, `*.tmp`, `*.part`, `*.crdownload`, `*.swp`, `desktop.ini`, `Thumbs.db`.
  - `chunker.rs` / `error.rs`: mở đọc bằng `share_mode(7)`, kiểm tra `(size, mtime)` trước/sau khi hash chống torn read (`FileChangedDuringRead`), thêm `is_file_locked_for_replace`, retry ngắn trong `atomic_replace_file` và map mã lỗi Win32 `5/32/33/1175/1176/1177` sang `SyncError::FileLocked`.
  - `wire.rs`: thêm message `SyncMessage::ChunkUnavailable` ở cuối enum (tương thích wire) để cô lập lỗi ở cấp file mà không làm đứt QUIC stream.
  - `folder_sync.rs`: chuyển watcher sang resettable idle debounce (1.5s, tối đa 6s), nâng cấp `InFlightWrites` dùng RAII `InFlightGuard` + cooldown TTL 1.8s, cô lập lỗi `scan_local_with_skipped`, bảo vệ file khỏi tombstone giả khi còn file lock Office/LibreOffice, và dọn `.zerocast.tmp` tự động.
  - `zerocast-daemon`: thêm hàng đợi deferred retry với backoff `5s → 15s → 30s` khi gặp file đang mở (không đánh dấu peer lỗi đỏ).
  - Bổ sung unit test & integration test `open_locked_pptx_defers_without_conflict_or_aborting_other_files`.

---

## 3. Plugin OBS chưa bắt được hình ảnh từ Server

- **Mô tả lỗi**: Plugin OBS (`zerocast-obs`) hiện chưa nhận / chưa hiển thị được luồng hình ảnh từ Server.
- **Crate liên quan**: `crates/zerocast-obs`, `crates/zerocast-media`, `crates/zerocast-net`, `crates/zerocast-protocol`
- **Gợi ý hướng kiểm tra**:
  - Đối chiếu với các báo cáo trước trong `docs/BUG_REPORT_NO_VIDEO_2026-12-17.md` và `docs/BUG_REPORT_OBS_CRASH_2026-12-17.md`.
  - Kiểm tra toàn bộ pipeline từ kết nối mạng (`zerocast-net` / handshake / xác thực mật khẩu nếu có thay đổi từ `BUG_REPORT_PASSWORD_SEPARATION_2026-12-17.md`) → nhận gói video → decode frame (`zerocast-media`) → đẩy texture/frame vào OBS source (`obs_source_output_video` / format pixel, kích thước, timestamp).
  - Kiểm tra log của OBS Studio để xem plugin có kết nối được tới Server không, có nhận được frame không, hay bị drop/lỗi ở bước decode hoặc render.
- **Trạng thái**: ✅ Đã khắc phục ở `0.4.1` (kèm toàn bộ lỗi phụ trong `source.rs`).
  - `ffi.rs`: sửa bitmask chuẩn `libobs/obs-source.h` — `OBS_SOURCE_ASYNC = 1 << 2` (`0x04`), `OBS_SOURCE_CUSTOM_DRAW = 1 << 3` (`0x08`), `OBS_SOURCE_ASYNC_VIDEO = 0x05`, `output_flags = 0x07`; bổ sung unit test xác minh bitmask.
  - `source.rs`: thêm fallback `MfVideoDecoder::new_software` khi lỗi khởi tạo hoặc 5 lỗi decode liên tiếp + log lỗi decode/staging; sửa lỗi `reassembler.push_chunk` sang `reset()` + `RequestIdr` (không abort session); cảnh báo & clamp `monitor_index` theo `client.session.monitors`; poll `client.control_recv` và đảm bảo đóng/join decode thread sạch; dừng retry vô hạn khi lỗi xác thực/TOFU (chờ `obs_update`); gỡ checkbox `zero_copy_gpu` vô tác dụng; khởi tạo kích thước async `(0, 0)` trước frame đầu tiên.
  - Cập nhật `tests/obs_no_runtime.rs` và `tests/obs_abi.rs` kiểm chứng `output_flags` và `get_width`/`get_height`.
