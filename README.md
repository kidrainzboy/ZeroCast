# ZeroCast

**ZeroCast** là ứng dụng điều khiển máy tính từ xa độ trễ siêu thấp (LAN Remote Desktop), nguồn thu **OBS Studio** độc lập và đồng bộ thư mục delta — được viết **100% bằng Rust** (`x86_64-pc-windows-msvc`), **không dùng FFmpeg, không WebView2, không JavaScript**.

Giao diện mặc định **Tiếng Việt** (có thể chuyển **Tiếng Anh** ngay trong ứng dụng), thiết kế hiện đại bằng `shadcn-egui` với chế độ **Tối / Sáng / Theo hệ thống**.

> *English summary:* ZeroCast is a pure-Rust, zero-FFmpeg, zero-WebView2 ultra-low-latency Windows LAN Remote Desktop, standalone OBS Studio Source plugin (`zerocast_obs.dll`), and BLAKE3 delta folder sync suite with Dynamic QoS yield. Default UI language is Vietnamese with instant English switching.

---

## Tính năng nổi bật

- **Đường ống hình ảnh GPU Zero-Copy (Windows 10/11)**:
  - Host: `IDXGIOutputDuplication` → `ID3D11VideoProcessor` (BGRA → NV12) → `IMFDXGIDeviceManager` → **Media Foundation HW MFT** (H.264 / HEVC).
  - Client: Giải mã phần cứng NV12 → Shader HLSL BT.709 trực tiếp trên **Direct D3D11 Flip-Model SwapChain** (`ALLOW_TEARING` + `SetMaximumFrameLatency(1)`), không đọc ngược GPU → CPU.
  - Tự động phục hồi khi gặp `DXGI_ERROR_ACCESS_LOST`, đổi độ phân giải, vào game toàn màn hình, hoặc chập chờn mạng LAN/Wi-Fi (**Auto-Reconnect**).
- **1-Encode-to-N-Subscribers**:
  - Máy Host chỉ mã hoá mỗi màn hình **1 lần**, sau đó phát song song tới nhiều máy Client và plugin OBS Studio cùng lúc.
- **Âm thanh & Điều khiển chuẩn game 3D**:
  - Âm thanh hệ thống **WASAPI Loopback → Opus (48kHz stereo, khung 10ms)**.
  - Chuột tương đối (`WM_INPUT` Raw Input), chuột tuyệt đối, bàn phím scancode (`SendInput`), đồng bộ Clipboard 2 chiều.
- **Plugin OBS Studio độc lập (`zerocast_obs.dll`)**:
  - Hỗ trợ OBS Studio 30+/31+ 64-bit (`ZeroCast Screen`), kéo video & âm thanh trực tiếp qua LAN mà không cần mở app ZeroCast Client.
  - Tuỳ chọn **Zero-Copy GPU Shared Texture** (`gs_texture_open_shared`) khi dùng cùng GPU adapter, tự động fallback về NV12 staging nếu khác adapter.
- **Truyền tệp & Đồng bộ thư mục tự động (BLAKE3 Delta + Dynamic QoS)**:
  - Kéo thả tệp trực tiếp vào màn hình điều khiển từ xa hoặc chọn tệp qua hộp thoại Windows để gửi với khả năng **nối lại theo chunk 512 KB** và kiểm tra mã băm **BLAKE3**.
  - Đồng bộ thư mục liên tục (`Two-Way`, `Send-Only`, `Receive-Only`), hỗ trợ `.zerocastignore`, tạo bản sao xung đột `.sync-conflict-*` an toàn, và **Dynamic QoS Yield** tự nhường băng thông khi đang stream 60–144Hz.
- **Dịch vụ Windows Session-0 + Desktop Agent Session-1**:
  - Hỗ trợ chạy `zerocast-daemon` ở chế độ user hoặc cài thành **Windows Service** để điều khiển cả màn hình khoá / hộp thoại UAC.
- **Bảo mật đầu cuối**:
  - Tìm thiết bị tự động qua mDNS (`_zerocast._udp.local.`), bắt tay **QUIC TLS 1.3** + ghim chứng chỉ **TOFU** (`known_hosts.json`), xác thực mật khẩu **Argon2id + HMAC-SHA256**, mã hoá gói UDP bằng **ChaCha20-Poly1305 AEAD** (kháỏ xuất từ TLS 1.3 `export_keying_material`) + tuỳ chọn **XOR FEC** chống mất gói Wi-Fi.

---

## Kiến trúc Workspace

| Crate | Vai trò |
| :--- | :--- |
| `zerocast-protocol` | Hợp đồng gói tin wire (`postcard`), UDP AEAD header, XOR FEC, PSK Argon2id/HMAC, Named Pipe IPC |
| `zerocast-net` | Khám phá mDNS-SD (`_zerocast._udp.local.`), QUIC TLS 1.3 + TOFU, Raw UDP AEAD, `BandwidthGovernor` (QoS) |
| `zerocast-media` | DXGI Desktop Duplication, D3D11 BGRA↔NV12, Shared GPU Texture, MF HW MFT enc/dec, WASAPI + Opus, Fan-out 1→N |
| `zerocast-input` | Bắt `WM_INPUT` Raw Input, inject `SendInput` scancode/chuột, đồng bộ Clipboard |
| `zerocast-sync` | Truyền tệp nối lại + đồng bộ thư mục (`notify` + `rusqlite` + BLAKE3 delta + `.zerocastignore`) |
| `zerocast-daemon` | Daemon nền (Host QUIC/UDP, Fan-out, Sync engine, Named Pipe IPC, Windows Service Session-0 + Session-1 Agent) |
| `zerocast-app` | Ứng dụng GUI `zerocast.exe` (`winit` + Direct D3D11 SwapChain + `shadcn-egui` Tiếng Việt/Anh + System Tray) |
| `zerocast-obs` | Plugin `zerocast_obs.dll` (`cdylib` C-ABI cho OBS Studio 64-bit) |

---

## Cài đặt (Windows 10/11 64-bit)

### Cách 1: Dùng bộ cài `.exe` hoặc bản Portable ZIP
1. Tải hoặc build thư mục `dist/`:
   - **Bộ cài đặt**: `ZeroCast-Setup-0.2.0-x64.exe` (tự tạo shortcut, tuỳ chọn cài sẵn plugin OBS `zerocast_obs.dll` và mở cổng Windows Firewall).
   - **Bản Portable**: giải nén `ZeroCast-0.2.0-win64-portable.zip` và chạy `zerocast.exe`.

### Cách 2: Tự biên dịch từ mã nguồn
Yêu cầu: **Rust 1.95+ (`x86_64-pc-windows-msvc`)**, Windows 10/11 SDK, và (nếu đóng gói `.exe`) **Inno Setup 6**.

```powershell
# Chạy toàn bộ test tích hợp
cargo test --workspace

# Build bản Release cho app, daemon và plugin OBS
cargo build --release -p zerocast-app -p zerocast-daemon -p zerocast-obs

# Hoặc build trọn bộ Portable ZIP + bộ cài .exe (dist/)
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\build-installer.ps1
```

---

## Hướng dẫn sử dụng nhanh

### 1. Bật máy phát (Host Mode)
- **Qua giao diện**: Mở `zerocast.exe` → mục **Phát màn hình (Host)** → đặt mật khẩu (mặc định `zerocast`) → nhấn **Bật chế độ Host**.
- **Qua dòng lệnh**:
  ```powershell
  zerocast-daemon.exe host --password "mat-khau-cua-ban"
  ```
- **Chạy như Windows Service (hỗ trợ màn hình khoá & UAC)** — mở PowerShell với quyền **Administrator**:
  ```powershell
  zerocast-daemon.exe install-service --password "mat-khau-cua-ban"
  sc.exe start ZeroCastService
  ```

### 2. Điều khiển từ xa (Remote Desktop Client)
- Mở `zerocast.exe` → chọn máy Host tìm thấy qua mDNS (hoặc nhập `ip:27800`) + mật khẩu → **Kết nối ngay**.
- **Phím tắt khi đang điều khiển**:
  - `Ctrl + Alt + Shift`: Khoá / Mở khoá chuột tương đối (dành cho game 3D / FPS).
  - `Ctrl + Alt + H`: Ẩn / Hiện thanh công cụ nổi (HUD) phía trên.
  - Kéo thả tệp bất kỳ vào cửa sổ đang điều khiển để gửi nhanh sang máy Host (lưu tại `%USERPROFILE%\Downloads\ZeroCast`).

### 3. Dùng Plugin OBS Studio (`ZeroCast Screen`)
1. Trong `zerocast.exe`, vào mục **Plugin OBS** → nhấn **Cài đặt / Cập nhật Plugin OBS** (hoặc chạy `scripts\install-obs-plugin.ps1 -Release`).
2. Khởi động lại OBS Studio → tại khung **Sources** bấm `+` → chọn **ZeroCast Screen**.
3. Chọn máy Host từ danh sách mDNS (hoặc nhập `ip:27800`), nhập mật khẩu và chọn màn hình.

### 4. Đổi ngôn ngữ & Giao diện
- Nhấn nút **VI / EN** hoặc biểu tượng **Mặt trời / Mặt trăng** ở góc dưới thanh điều hướng bên trái, hoặc vào mục **Cài đặt** để chọn **Tiếng Việt / English** và **Tối / Sáng / Theo hệ thống**.

---

## Cổng mạng & Bảo mật

| Cổng / Giao thức | Mục đích | Mã hoá / Xác thực |
| :--- | :--- | :--- |
| `27800 / UDP` | Kênh điều khiển QUIC, xác thực, clipboard, truyền tệp & đồng bộ | TLS 1.3 + TOFU Ed25519 + Argon2id PSK |
| `27801 / UDP` | Video H.264/HEVC, âm thanh Opus, chuột/phím độ trễ thấp | ChaCha20-Poly1305 AEAD + XOR FEC |
| `5353 / UDP` | Khám phá thiết bị trong mạng nội bộ | mDNS-SD (`_zerocast._udp.local.`) |

---

## Giấy phép

Phát hành theo giấy phép kép **MIT OR Apache-2.0**.
