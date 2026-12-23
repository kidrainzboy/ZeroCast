<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/zerocast-wordmark-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="assets/zerocast-wordmark-light.svg">
    <img alt="ZeroCast" src="assets/zerocast-wordmark-dark.svg" width="320">
  </picture>
</p>

<p align="center">
  <a href="README.md">English</a> | <strong>Tiếng Việt</strong>
</p>

<p align="center">
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue.svg"></a>
  <img alt="Platform: Windows 10/11 x64" src="https://img.shields.io/badge/platform-Windows%2010%2F11%20x64-0078D4.svg">
  <img alt="Rust 1.95+" src="https://img.shields.io/badge/rust-1.95%2B-orange.svg">
  <a href="https://github.com/kidrainzboy/ZeroCast/releases/latest"><img alt="Latest Release: v0.6.2" src="https://img.shields.io/badge/release-v0.6.2-10B981.svg"></a>
</p>

**ZeroCast** là ứng dụng điều khiển máy tính từ xa độ trễ siêu thấp (LAN Remote Desktop), nguồn thu **OBS Studio** độc lập và đồng bộ thư mục delta — được viết **100% bằng Rust** (`x86_64-pc-windows-msvc`), **không dùng FFmpeg, không WebView2, không JavaScript**.

Giao diện hiện đại bằng `shadcn-egui` với chế độ **Tối / Sáng / Theo hệ thống**, hỗ trợ chuyển đổi tức thì **Tiếng Anh / Tiếng Việt** ngay trong ứng dụng.

---

## Tính năng nổi bật

- **Đường ống hình ảnh GPU Zero-Copy (Windows 10/11)**:
  - **Server**: `IDXGIOutputDuplication` → `ID3D11VideoProcessor` (BGRA → NV12) → `IMFDXGIDeviceManager` → **Media Foundation HW MFT** (H.264 / HEVC).
  - **Client**: Giải mã phần cứng NV12 → Shader HLSL BT.709 trực tiếp trên **Direct D3D11 Flip-Model SwapChain** (`ALLOW_TEARING` + `SetMaximumFrameLatency(1)`), không đọc ngược GPU → CPU.
  - Tự động phục hồi khi gặp `DXGI_ERROR_ACCESS_LOST`, đổi độ phân giải, vào game toàn màn hình, hoặc chập chờn mạng LAN/Wi-Fi (**Auto-Reconnect**).
- **1-Encode-to-N-Subscribers**:
  - Máy Server chỉ mã hoá mỗi màn hình **1 lần**, sau đó phát song song tới nhiều máy Client và plugin OBS Studio cùng lúc.
- **Âm thanh & Điều khiển chuẩn game 3D**:
  - Âm thanh hệ thống **WASAPI Loopback → Opus (48kHz stereo, khung 10ms)**.
  - Chuột tương đối (`WM_INPUT` Raw Input), chuột tuyệt đối ánh xạ chuẩn hoá đa màn hình, bàn phím scancode (`SendInput`), đồng bộ Clipboard 2 chiều.
- **Plugin OBS Studio độc lập (`zerocast-obs.dll`)**:
  - Hỗ trợ OBS Studio 30+/31+ 64-bit (`ZeroCast Screen`), kéo video & âm thanh trực tiếp qua LAN mà không cần mở app ZeroCast Client.
  - Tuỳ chọn **Zero-Copy GPU Shared Texture** (`gs_texture_open_shared`) khi dùng cùng GPU adapter, tự động fallback về NV12 staging nếu khác adapter.
- **Truyền tệp & Đồng bộ thư mục độc lập đa thiết bị (BLAKE3 Delta + Dynamic QoS)**:
  - Hoạt động độc lập ở mục **Tệp & Đồng bộ** mà **không cần bật chế độ phát màn hình**; tự động khôi phục khi mở ứng dụng và chạy ngầm dưới khay hệ thống.
  - Hỗ trợ đăng ký **nhiều thư mục đồng bộ (Folder ID)** và kết nối **nhiều máy đích cùng lúc** (baseline theo từng máy).
  - Kéo thả nhiều tệp trực tiếp vào cửa sổ ZeroCast hoặc màn hình điều khiển từ xa — hỗ trợ **thả tệp từ xa vào tab File Explorer đang mở hoặc Desktop** — cùng tuỳ chỉnh thư mục nhận tệp trực tiếp trên Server (áp dụng ngay).
  - Đồng bộ thư mục liên tục (`Two-Way`, `Send-Only`, `Receive-Only`), hỗ trợ `.zerocastignore`, tạo bản sao xung đột `.sync-conflict-*` an toàn, và **Dynamic QoS Yield** tự nhường băng thông khi đang stream 60–144Hz.
- **Dịch vụ Windows Session-0 + Desktop Agent Session-1 & Tự khởi động**:
  - Hỗ trợ chạy `zerocast-daemon` ở chế độ user, cài thành **Windows Service** để điều khiển cả màn hình khoá / hộp thoại UAC, hoặc tự khởi động qua **Task Scheduler** khi đăng nhập (tuỳ chọn nâng quyền).
- **Bảo mật đầu cuối**:
  - Tìm thiết bị tự động qua mDNS-SD (`_zerocast._udp.local.`), bắt tay **QUIC TLS 1.3** + ghim chứng chỉ **Ed25519 TOFU** (`known_servers.json`).
  - Xác thực **Argon2id + HMAC-SHA256** ràng buộc kênh TLS 1.3 hai chiều với **2 mật khẩu tách biệt** cho Phát màn hình (`Control` / `ObsViewOnly`) và Đồng bộ tệp (`FileSync`) — hỗ trợ cập nhật mật khẩu live qua IPC và cô lập quyền theo từng vai trò.
  - Lưu trữ bí mật mã hoá bằng **DPAPI** kèm phân quyền NTFS chặt chẽ và tự động ẩn mật khẩu trong log.
  - Mã hoá gói UDP bằng **ChaCha20-Poly1305 AEAD** (xuất từ TLS 1.3 `export_keying_material`) + tuỳ chọn **XOR FEC** chống mất gói Wi-Fi.

---

## Kiến trúc Workspace

| Crate | Vai trò |
| :--- | :--- |
| `zerocast-protocol` | Hợp đồng gói tin wire (`postcard`), UDP AEAD header, XOR FEC, PSK Argon2id/HMAC, Named Pipe IPC |
| `zerocast-net` | Khám phá mDNS-SD (`_zerocast._udp.local.`), QUIC TLS 1.3 + TOFU, lưu bí mật DPAPI, Raw UDP AEAD, `BandwidthGovernor` (QoS) |
| `zerocast-media` | DXGI Desktop Duplication, D3D11 BGRA↔NV12, Shared GPU Texture, MF HW MFT enc/dec, WASAPI + Opus, Fan-out 1→N |
| `zerocast-input` | Bắt `WM_INPUT` Raw Input, inject `SendInput` scancode/chuột, ánh xạ đa màn hình, đồng bộ Clipboard |
| `zerocast-sync` | Truyền tệp nối lại + đồng bộ thư mục (`notify` + `rusqlite` + BLAKE3 delta + `.zerocastignore`) |
| `zerocast-daemon` | Daemon nền (Server QUIC/UDP, Fan-out, Sync engine, drop-target resolver, Named Pipe IPC, Windows Service Session-0 + Session-1 Worker) |
| `zerocast-app` | Ứng dụng GUI `zerocast.exe` (`winit` + Direct D3D11 SwapChain + `shadcn-egui` Tiếng Việt/Anh + System Tray + Task Scheduler autostart) |
| `zerocast-obs` | Plugin `zerocast_obs.dll` (`cdylib` C-ABI cho OBS Studio 64-bit) |

---

## Cài đặt (Windows 10/11 64-bit)

### Cách 1: Dùng bộ cài `.exe` hoặc bản Portable ZIP
Tải bản phát hành mới nhất (`v0.6.2`) từ [GitHub Releases](https://github.com/kidrainzboy/ZeroCast/releases/latest):
- **Bộ cài đặt**: `ZeroCast-Setup-0.6.2-x64.exe` (tự tạo shortcut, tuỳ chọn cài sẵn plugin OBS `zerocast-obs.dll`, mở cổng Windows Firewall và đăng ký tự khởi động).
- **Bản Portable**: giải nén `ZeroCast-0.6.2-win64-portable.zip` và chạy `zerocast.exe`.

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

### 1. Bật máy phát (Server Mode)
- **Qua giao diện**: Mở `zerocast.exe` → mục **Phát màn hình (Server)** → đặt **Mật khẩu phát màn hình** (mặc định `zerocast`, áp dụng live cho Remote Desktop & OBS) và chọn **Thư mục nhận tệp** → nhấn **Bật phát màn hình**.
- **Qua dòng lệnh**:
  ```powershell
  # Dùng riêng mật khẩu phát màn hình và mật khẩu đồng bộ tệp (nếu bỏ --sync-password, CLI dùng chung giá trị --password)
  zerocast-daemon.exe server --password "mat-khau-man-hinh" --sync-password "mat-khau-dong-bo"
  ```
- **Chạy như Windows Service (hỗ trợ màn hình khoá & UAC)** — mở PowerShell với quyền **Administrator**:
  ```powershell
  zerocast-daemon.exe install-service --password "mat-khau-man-hinh" --sync-password "mat-khau-dong-bo"
  sc.exe start ZeroCastService
  ```

### 2. Đồng bộ thư mục & Gửi tệp nhanh (Không cần bật phát màn hình)
- Mở `zerocast.exe` → mục **Tệp & Đồng bộ** → đặt **Mật khẩu đồng bộ (máy này)** (tách biệt hoàn toàn với mật khẩu phát màn hình, áp dụng live ngay khi rời ô nhập) → nhấn **Bật Đồng bộ** (có thể giữ **Phát màn hình** tắt).
- Trong tab **Đồng bộ thư mục**, thêm một hoặc nhiều Folder ID và ghép nối tới các máy Server đích cùng **Mật khẩu đồng bộ máy đích** riêng cho từng máy.
- Trong tab **Gửi tệp nhanh**, chọn máy Server nhận từ danh sách LAN/Đã lưu, nhập **Mật khẩu đồng bộ máy nhận**, chọn nhiều tệp hoặc kéo thả trực tiếp vào cửa sổ.

### 3. Điều khiển từ xa (Remote Desktop Client)
- Mở `zerocast.exe` → chọn máy Server tìm thấy qua mDNS (hoặc nhập `ip:27800`) + **Mật khẩu phát màn hình** → **Kết nối ngay**.
- **Phím tắt khi đang điều khiển**:
  - `Ctrl + Alt + Shift`: Khoá / Mở khoá chuột tương đối (dành cho game 3D / FPS).
  - `Ctrl + Alt + H`: Ẩn / Hiện thanh công cụ nổi (HUD) phía trên.
  - Kéo thả tệp bất kỳ vào cửa sổ đang điều khiển để gửi trực tiếp vào tab File Explorer đang mở, Desktop, hoặc thư mục nhận đã cấu hình trên Server (mặc định `%USERPROFILE%\Downloads\ZeroCast`).

### 4. Dùng Plugin OBS Studio (`ZeroCast Screen`)
1. Trong `zerocast.exe`, vào mục **Plugin OBS** → nhấn **Cài đặt / Cập nhật Plugin OBS** (hoặc chạy `scripts\install-obs-plugin.ps1 -Release`).
2. Khởi động lại OBS Studio → tại khung **Sources** bấm `+` → chọn **ZeroCast Screen**.
3. Chọn máy Server từ danh sách mDNS (hoặc nhập `ip:27800`), nhập **Mật khẩu phát màn hình** và chọn màn hình.

### 5. Đổi ngôn ngữ & Giao diện
- Nhấn nút **VI / EN** hoặc biểu tượng **Mặt trời / Mặt trăng** ở góc dưới thanh điều hướng bên trái, hoặc vào mục **Cài đặt** để chọn **Tiếng Việt / English** và **Tối / Sáng / Theo hệ thống**.

---

## Cổng mạng & Bảo mật

| Cổng / Giao thức | Mục đích | Mã hoá / Xác thực |
| :--- | :--- | :--- |
| `27800 / UDP` | Kênh điều khiển QUIC, xác thực, clipboard, truyền tệp & đồng bộ | TLS 1.3 + Ed25519 TOFU + Argon2id PSK hai chiều (tách riêng mật khẩu Phát màn hình & Đồng bộ) |
| `27801 / UDP` | Video H.264/HEVC, âm thanh Opus, chuột/phím độ trễ thấp | ChaCha20-Poly1305 AEAD + tuỳ chọn XOR FEC |
| `5353 / UDP` | Khám phá thiết bị trong mạng nội bộ | mDNS-SD (`_zerocast._udp.local.`) |

---

## Giấy phép

Phát hành theo [Giấy phép MIT](LICENSE).
