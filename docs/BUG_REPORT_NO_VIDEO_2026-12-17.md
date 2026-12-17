# Báo cáo kiểm tra lỗi & Log Report — Không nhận được hình ảnh (v0.2.0 → v0.2.1)

- **Ngày kiểm tra**: `2026-12-17`
- **Phiên bản gặp lỗi**: `v0.2.0`
- **Phiên bản đã sửa & đóng gói lại**: `v0.2.1`
- **Máy Client kiểm tra (log thực tế)**: `C:\Users\VNC HCM\AppData\Roaming\ZeroCast\ZeroCast\config\logs\zerocast.log`
- **Máy Host mục tiêu**: `LAPTOP-LQT6T70V` (`192.168.9.172`, cổng QUIC `27800`, cổng UDP `27801`, `codec: H264`, `target_fps: 60`, `target_bitrate_mbps: 25`, `fec_parity: 1`, `audio_enabled: false`)

---

## 1. Hiện tượng quan sát được & Bằng chứng từ Log / Cấu hình

### 1.1 Kết nối tới cổng `27800` (QUIC Control)
- Ảnh chụp màn hình #2 cho thấy tiêu đề cửa sổ: `ZeroCast • LAPTOP-LQT6T70V (192.168.9.172:27800)`, thanh trạng thái hiển thị `0x0 • 0.0 FPS | RTT 1.1 ms • Dec 0.0 ms`, nhưng màn hình vẫn dừng ở trạng thái:
  > *"Đang chờ khung hình từ máy chủ... Đã xác thực thành công. Đang đồng bộ luồng video GPU từ máy Host."*
- Đối chiếu log thực tế tại `C:\Users\VNC HCM\AppData\Roaming\ZeroCast\ZeroCast\config\logs\zerocast.log`:
  ```text
  2026-12-17T04:15:01.490682Z  INFO zerocast: ZeroCast Multi-Host D3D11 + VNC Hub + Remote Windows ready
  2026-12-17T06:42:59.886675Z  INFO zerocast::session: connected and streaming session_id=1 host_name=LAPTOP-LQT6T70V udp_remote=192.168.9.172:27801
  2026-12-17T06:42:59.938305Z  WARN zerocast_media::mf_decoder: decoder MFT attempt failed err=DecoderInit("MFTEnumEx returned 0 decoders") flags=68 allow_d3d=true require_d3d=true
  2026-12-17T06:42:59.955413Z  INFO zerocast_media::mf_decoder: Media Foundation video decoder initialized width=1920 height=1080 codec=H264 is_async=false d3d_aware=false
  ```
  Các phiên thử tiếp theo (`session_id=2, 4, 6, 8, 9` tại `192.168.9.172:27801`) đều có cùng kịch bản:
  - Kết nối QUIC TLS 1.3 + xác thực Argon2id PSK thành công.
  - Gói UDP Ping/Pong 2 chiều trên cổng `27801` hoạt động thông suốt (`RTT 1.1 ms`).
  - `MfVideoDecoder` khởi tạo thành công ở chế độ software fallback (`d3d_aware=false`), không ghi nhận lỗi decode nào phía Client, nhưng không có khung hình nào được giải mã/hiển thị (`0x0 • 0.0 FPS`).

### 1.2 Kết nối thử tới cổng `27801` (UDP Media)
- Ảnh chụp màn hình #3 cho thấy cửa sổ `192.168.9.172:27801` dừng ở *"Đang kết nối tới máy chủ... Đang bắt tay QUIC TLS 1.3 và xác thực mật khẩu Argon2id PSK"*, `RTT 0.0 ms`.
- Log thực tế tại `zerocast.log` (dòng 26–30):
  ```text
  2026-12-17T06:49:09.631316Z ERROR zerocast::session: session ended with error err=QUIC connection error: timed out attempt=0 session_id=10
  2026-12-17T06:49:40.636913Z ERROR zerocast::session: session ended with error err=QUIC connection error: timed out attempt=1 session_id=10
  ...
  2026-12-17T06:51:24.649468Z ERROR zerocast::session: session ended with error err=QUIC connection error: timed out attempt=4 session_id=10
  ```
- Trích đoạn cấu hình `ui_settings.json` (đã ẩn mật khẩu):
  ```json
  {
    "manual_addr": "192.168.9.172:27801",
    "password": "***",
    "host_quic_port": 27800,
    "host_udp_port": 27801,
    "codec": "H264",
    "target_fps": 60,
    "target_bitrate_mbps": 25,
    "fec_parity": 1,
    "audio_enabled": false
  }
  ```
- **Giải thích cổng `27801` vs `27800`**:
  - Cổng `27800/UDP` là cổng **QUIC Control** — nơi Client bắt tay TLS 1.3, xác thực PSK và nhận thông tin `host_udp_port` (`27801`) từ thông điệp `ControlMessage::AuthOk`.
  - Cổng `27801/UDP` là socket **Raw UDP AEAD** thuần tuý (`UdpTransport`), chỉ giải mã các gói có `session_token` đã đăng ký sau khi xác thực qua QUIC. Do đó kết nối trực tiếp Client vào `ip:27801` sẽ luôn bị bỏ qua ở tầng raw UDP và timeout ở bước QUIC handshake (`QUIC connection error: timed out`).

---

## 2. Nguyên nhân gốc rễ (Root Causes) khiến cổng `27800` không lên hình

Dù kết nối tới đúng cổng `27800` và đường truyền UDP `27801` đã thông (`RTT 1.1 ms`), luồng video phía Host/Client vẫn kẹt ở `0x0 • 0.0 FPS` do **7 lỗi kỹ thuật** trong mã nguồn `v0.2.0`:

1. **Treo (Deadlock) trên Async Media Foundation Encoder & Decoder (`GetEvent(0)`)**
   - Trong `crates/zerocast-media/src/mf_encoder.rs` và `mf_decoder.rs`, khi gặp MFT bất đồng bộ (`is_async = true` — phổ biến trên GPU laptop Intel QuickSync / NVIDIA NVENC / AMD AMF), hàm `encode_nv12` / `decode_to_gpu` gọi `ev_gen.GetEvent(wait_ev)` (`flags = 0`, **chặn vĩnh viễn**).
   - Ngoài ra, một số MFT cấp sẵn nhiều token `METransformNeedInput` trước khi xuất khung hình đầu tiên (priming), hoặc không trả sự kiện mới ngay khi hàng đợi đã có `need_input_count > 0`, làm luồng `zerocast-enc-0` treo cứng trong `GetEvent(0)` và không bao giờ xuất ra khung hình nào.
   - Bên cạnh đó, `try_init_with_flags` trước đây chỉ *sắp xếp* ưu tiên adapter theo `MFT_ENUM_ADAPTER_LUID` chứ không *loại trừ* MFT khác adapter khi `require_d3d = true` trên laptop hybrid GPU (Optimus).

2. **Thiếu DPI Awareness (`Per-Monitor V2`) gây lặp vô tận mở lại capture trên Laptop có Display Scaling**
   - Cả `zerocast-daemon` và `zerocast-app` đều chưa gọi `SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)`.
   - Trong `crates/zerocast-media/src/capture.rs`, `DxgiCapturer::dimensions_changed()` so sánh kích thước vật lý của DXGI (`1920x1080`) với `enumerate_monitors()` (lấy từ `DXGI_OUTPUT_DESC.DesktopCoordinates`, có thể bị ảo hoá DPI ví dụ `1280x720` ở mức scale 150% trên laptop `LAPTOP-LQT6T70V`).
   - Kết quả: cứ mỗi 30 lần timeout (~0.5 giây trên màn hình tĩnh), `dimensions_changed()` báo sai rằng độ phân giải đã đổi, phá huỷ và khởi tạo lại toàn bộ pipeline capture/encoder liên tục trước khi frame kịp xuất ra!

3. **Không xả được khung hình mồi (Priming Frames) khi màn hình Host đứng yên**
   - Trong `crates/zerocast-media/src/fanout.rs`, khi màn hình tĩnh (`CaptureOutcome::Timeout`), nhánh timeout chỉ gửi đúng **1 frame** từ `last_frame()` rồi xoá `idr_flag`. Nếu encoder phần cứng cần 2–4 priming frames để xả ra IDR đầu tiên, hoặc gói IDR đầu tiên gửi đi trước khi nhận `ClientHelloHolePunch` (`NoRemoteAddress`), pipeline đứng yên không xả frame tiếp theo cho đến khi có chuyển động chuột/màn hình.

4. **Thiếu fallback CPU thuần khi `ID3D11VideoProcessor` / D3D11 gặp lỗi (HDR, driver ảo, hybrid GPU)**
   - Trong `fanout.rs`, lỗi ở bước `converter.convert(texture)` (`BGRA -> NV12` bằng `ID3D11VideoProcessor`) bị gộp chung vào `consecutive_encode_errors` và chỉ tăng `encoder_mode_idx`, khiến `run_monitor_encode_loop` lặp lại `DxgiCapturer` mà không chuyển sang GDI fallback.
   - `run_gdi_fallback_loop` trước đây cũng phụ thuộc bắt buộc vào `D3D11Context::default_hardware()` và `BgraToNv12Converter`; nếu driver từ chối `ID3D11VideoProcessor` (ví dụ màn hình HDR 10-bit `R16G16B16A16_FLOAT` hoặc máy ảo/RDP), toàn bộ fallback đều thất bại thầm lặng.

5. **Decoder trên Client không bật DXVA D3D11 & sai lệch UV plane ở chuẩn `1088` macroblock**
   - Trong `mf_decoder.rs`, lần thử 1 tìm `MFT_ENUM_FLAG_HARDWARE` trả về `0 decoders` (vì trên Windows, `CMSH264DecoderMFT` dùng flag Sync/Async MFT kèm DXVA chứ không đăng ký dưới cờ `MFT_ENUM_FLAG_HARDWARE`), nên lần thử 2 ép `allow_d3d = false` (`d3d_aware=false`).
   - Khi đọc buffer `IMF2DBuffer::Lock2D`, phần bù UV dùng `h * pitch` thay vì kiểm tra `coded_height` (nhiều decoder trả 1088 dòng cho video 1080p), có nguy cơ lệch chroma theo chiều dọc hoặc đọc thiếu buffer.

6. **Pacing gói UDP cho Keyframe lớn & thiếu quan sát telemetry**
   - `UdpTransport::send_video_frame` trước đây dừng pacing sau 3ms và giãn cách mỗi 16 gói; với keyframe 1080p/2K lớn trên Wi-Fi dễ rớt >2 gói liên tiếp vượt ngưỡng phục hồi XOR FEC.
   - `zerocast-daemon` và `zerocast-app` trước đây không ghi log chi tiết các mốc: học được địa chỉ UDP của Client (`learned client UDP endpoint`), mã hoá frame đầu tiên trên Host, nhận gói UDP video đầu tiên trên Client, reassemble frame, cũng như số lượng gói mất / evictions trên màn hình chờ.

7. **Lưu ý về chế độ Windows Service (`Session-0`)**
   - Nếu người dùng chạy Host qua `ZeroCastService` (Session-0), cần lưu ý Windows chặn `DXGI Desktop Duplication` và `GDI GetDC` từ Session-0 (chỉ capture được từ process chạy trong Session người dùng đăng nhập). Khởi chạy Host qua nút **Bật chế độ Host** trong `zerocast.exe` hoặc `zerocast-daemon.exe host` trong session người dùng không bị giới hạn này.

---

## 3. Các sửa đổi đã thực hiện trong phiên bản `v0.2.1`

| Hạng mục | File đã sửa | Nội dung khắc phục |
| :--- | :--- | :--- |
| **Nâng phiên bản & DPI** | `Cargo.toml`, `installer/zerocast.iss`, `scripts/build-installer.ps1`, `README.md` | Nâng toàn bộ phiên bản lên `0.2.1`, bật feature `Win32_UI_HiDpi`, gọi `enable_per_monitor_dpi_awareness()` (`Per-Monitor V2`) ở đầu `zerocast.exe` và `zerocast-daemon.exe`. |
| **Sửa Async MFT Encoder** | `crates/zerocast-media/src/mf_encoder.rs` | Bỏ hoàn toàn `GetEvent(0)` blocking; dùng polling non-blocking `MF_E_NO_EVENTS_AVAILABLE` có deadline + hàng đợi `pending_outputs`; xử lý `MF_E_TRANSFORM_STREAM_CHANGE`; lọc đúng adapter LUID khi `require_d3d=true`; thêm `new_software_cpu_only` & `encode_cpu_nv12`. |
| **Sửa Decoder & UV Offset** | `crates/zerocast-media/src/mf_decoder.rs` | Thêm bước thử DXVA D3D-aware trên Sync/Async MFT trước khi fallback CPU (`d3d_aware=true` đã hoạt động trong test); bỏ `GetEvent(0)` blocking; theo dõi `coded_height` cho `IMF2DBuffer`; log các frame bị drop khi chờ IDR. |
| **Physical Size & Pure-CPU Fallback** | `crates/zerocast-media/src/d3d11.rs`, `capture.rs`, `lib.rs` | Tăng ring `BgraToNv12Converter` lên 6 texture; kiểm tra độ phân giải vật lý qua `EnumDisplaySettingsW`; thêm `convert_bgra_to_nv12_cpu` (BT.709) và `GdiDesktopCapturer::open_cpu_only` / `capture_bgra_cpu`. |
| **Fanout IDR Flush & UDP Pacing** | `crates/zerocast-media/src/fanout.rs`, `crates/zerocast-net/src/udp.rs` | Duy trì `pending_idr_output` để xả priming frame trên màn hình tĩnh; tách lỗi `VideoProcessor` để chuyển ngay sang GDI và pure-CPU SW fallback; nới pacing keyframe lớn mỗi 8 gói trong ngân sách 12ms. |
| **Diagnostics & UI Clarity** | `crates/zerocast-daemon/src/main.rs`, `crates/zerocast-app/src/{main,session,ui,i18n}.rs` | Log rõ version, `learned client UDP endpoint`, frame đầu tiên trên Host/Client, thống kê `UDP pkt / Frames / Dec / Loss` ngay trên hộp thoại chờ của Client và làm rõ nhãn cổng `27800` (QUIC chính) vs `27801` (UDP tự đồng bộ). |

---

## 4. Kết quả kiểm thử (`cargo test --workspace`)

Chạy toàn bộ workspace sau khi sửa lỗi trên `v0.2.1` — **36/36 test đạt (0 lỗi, 0 bỏ qua)**:

- `zerocast` (`zerocast-app`): **7/7 passed** (`8.79s`)
- `zerocast-daemon`: **1/1 passed**
- `zerocast-input` (`input_codec`): **1/1 passed**
- `zerocast-media` unit tests (gồm test mới `cpu_bgra_to_nv12_bt709_colors_and_odd_truncation`): **2/2 passed**
- `zerocast-media` (`media_pipeline`, gồm test mới `cpu_bgra_nv12_software_encoder_decoder_roundtrip`): **7/7 passed** (`1.17s`)
- `zerocast-net` (`phase1_integration`): **4/4 passed** (`1.13s`)
- `zerocast-obs` (`obs_abi` — xác nhận `d3d_aware=true` trên decoder & `encoded first video frame` trên encoder): **1/1 passed** (`1.02s`)
- `zerocast-protocol`: **8/8 passed** (`0.42s`)
- `zerocast-sync` (`sync_integration`): **5/5 passed** (`5.61s`)

---

## 5. Bộ cài đặt & Gói phát hành `v0.2.1`

Đã build thành công bằng `scripts\build-installer.ps1` (Rust `--release` + Inno Setup 6.7.3):

| Tệp phát hành | Kích thước | SHA-256 |
| :--- | :--- | :--- |
| `dist\ZeroCast-Setup-0.2.1-x64.exe` | `9.73 MB` | `04E4D2E18013C0C32F690859A84CEC1CD57010972042C226685396055F0B71FC` |
| `dist\ZeroCast-0.2.1-win64-portable.zip` | `14.74 MB` | `7399C50F8721F50044AD93944CDA7CA814931EC730DDE8B6D05D44F784426F5B` |

> **Hướng dẫn thử lại sau khi cài `v0.2.1`**:
> 1. Cài/cập nhật bản **`ZeroCast-Setup-0.2.1-x64.exe`** (hoặc bản Portable) trên **cả máy Host (`LAPTOP-LQT6T70V`) và máy Client**.
> 2. Ở máy Client, luôn kết nối tới cổng QUIC **`192.168.9.172:27800`** (không nhập cổng `27801`).
> 3. Nếu vẫn gặp sự cố, gửi kèm tệp log mới tại `%APPDATA%\ZeroCast\ZeroCast\config\logs\` trên cả 2 máy (log đã bổ sung đầy đủ dấu vết từng chặng từ Host encode → UDP send → Client recv/reassemble/decode).
