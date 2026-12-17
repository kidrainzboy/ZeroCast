# ZeroCast — Bộ Quy Chuẩn Nhận Diện Thương Hiệu (Option 2A)

Tài liệu này quy chuẩn bộ nhận diện thương hiệu **ZeroCast** theo phương án đã chốt **Option 2A: Zero-Frame (`0+Z` Monogram) × Pure Signal**.

> **Nguyên tắc hiển thị trong ứng dụng:** Toàn bộ giao diện desktop (`zerocast.exe`) và trình cài đặt Windows sử dụng biểu tượng **Zero-Frame** và wordmark **`ZeroCast`** tối giản, **không chèn tagline** vào giao diện người dùng.

---

## 1. Biểu tượng Logo (Zero-Frame `0+Z` Monogram)

* **Ý nghĩa hình khối:** Khung màn hình chữ nhật bo góc tỷ lệ ngang (`0` — *Zero*) được cắt chéo 45° bởi tia tín hiệu trung tâm để hình thành chữ `Z` qua khoảng hở kỹ thuật (*negative space*), biểu trưng cho đường ống hình ảnh GPU Zero-Copy từ Host sang Client và OBS.
* **Lưới chuẩn (`128 × 128` viewBox):**
  * **Nền Squircle (App Icon):** `x: 4..124`, `y: 4..124`, bo góc `rx = 28`, viền trong `1.5px`.
  * **Khung `0` ngoài:** `x: 24..104` (`80px`), `y: 26..102` (`76px`), bo góc ngoài `rx = 16`, độ dày nét đồng nhất `14px` (đọc rõ xuống tới `16 × 16 px` ở System Tray).
  * **Khoảng cách an toàn tối thiểu:** Giữ lề trống tối thiểu `16%` quanh khối `0+Z` khi đặt trên nền tự do.
* **Trạng thái System Tray:**
  * Bình thường: Icon Dark Tile chuẩn `32 × 32 px`.
  * Host đang bật (`Host Live`): Chấm tròn xanh lục `#10B981` ở góc dưới-phải kèm viền cắt nền `#12213D` để phân biệt ngay trạng thái phát.

---

## 2. Wordmark & Hệ sinh thái đặt tên

* **Wordmark chuẩn:** **`ZeroCast`** — viết liền CamelCase, không dấu cách.
  * **`Zero`**: trọng lượng `Semibold (600)`, màu chữ chính (`Foreground`).
  * **`Cast`**: trọng lượng `Medium (500)`, màu nhấn chính (`Primary`).
* **Quy ước đặt tên thành phần:**

| Thành phần | Tên chuẩn | Vai trò |
| :--- | :--- | :--- |
| Ứng dụng giao diện | **ZeroCast** | Desktop app điều khiển & quản lý (`zerocast.exe`) |
| Dịch vụ nền | **ZeroCast Host** | Daemon / Windows Service phát màn hình (`zerocast-daemon.exe`) |
| Nguồn thu OBS | **ZeroCast Screen** | Plugin OBS Studio 64-bit (`zerocast_obs.dll`) |
| Đồng bộ thư mục | **ZeroCast Sync** | Engine truyền tệp nối lại & đồng bộ delta BLAKE3 |

---

## 3. Bảng màu Pure Signal (Zinc + Electric Sky & Zero Cyan)

Hệ màu dựa trên `BaseColor::Zinc` kết hợp `ThemeColor::Sky` và màu nhấn phụ **Zero Cyan** cho chỉ số đo lường (FPS, RTT, Decode latency).

| Vai trò | Dark Mode (HEX) | Light Mode (HEX) | OKLCH (`theme.rs`) |
| :--- | :--- | :--- | :--- |
| **Background** | `#09090B` | `#FAFAFA` | Zinc 950 / Zinc 50 |
| **Card / Sidebar** | `#111114` | `#FFFFFF` | Zinc surface |
| **Border** | `#27272A` | `#E4E4E7` | Zinc 800 / Zinc 200 |
| **Primary (Electric Sky)** | `#38BDF8` | `#0284C7` | `oklch(0.75 0.14 232)` / `oklch(0.58 0.15 236)` |
| **Accent (Zero Cyan)** | `#22D3EE` | `#06B6D4` | `oklch(0.80 0.13 206)` / `oklch(0.68 0.13 206)` |
| **Host Online (Success)** | `#10B981` | `#059669` | `oklch(0.70 0.16 148)` / `oklch(0.54 0.16 148)` |
| **Warning** | `#F59E0B` | `#D97706` | `oklch(0.76 0.15 72)` / `oklch(0.60 0.16 72)` |
| **Icon Tile Gradient** | `#0A101D → #12213D` | `#F0F9FF → #E0F2FE` | Nền biểu tượng app |

---

## 4. Typography (Hỗ trợ đầy đủ Tiếng Việt)

* **Giao diện desktop (`zerocast-app`):**
  * **Chữ chính (Proportional):** `Segoe UI Variable` (`SegUIVar.ttf`, Windows 11) → fallback `Segoe UI` (`segoeui.ttf`, Windows 10).
  * **Số liệu & địa chỉ mạng (Monospace):** `Cascadia Mono` (`CascadiaMono.ttf`) → fallback `Consolas` (`consola.ttf`) cho IP, Port, FPS, RTT, và mã băm BLAKE3.
* **Tài liệu & Web (tùy chọn mở rộng):** `Be Vietnam Pro` / `Inter` + `JetBrains Mono`.

---

## 5. Danh mục tài nguyên & Điểm tích hợp trong mã nguồn

| Tệp tài nguyên / mã nguồn | Mục đích |
| :--- | :--- |
| [assets/zerocast.svg](../assets/zerocast.svg) | Icon vector chính thức (Dark Tile) |
| [assets/zerocast-light.svg](../assets/zerocast-light.svg) | Icon vector nền sáng (Light Tile) |
| [assets/zerocast-mark.svg](../assets/zerocast-mark.svg) | Logomark vector tách nền |
| [assets/zerocast-wordmark-dark.svg](../assets/zerocast-wordmark-dark.svg) | Lockup ngang nền tối |
| [assets/zerocast-wordmark-light.svg](../assets/zerocast-wordmark-light.svg) | Lockup ngang nền sáng |
| [assets/zerocast.ico](../assets/zerocast.ico) | Icon đa độ phân giải (`16, 24, 32, 48, 64, 128, 256 px`) cho `.exe` & installer |
| [assets/installer-wizard.bmp](../assets/installer-wizard.bmp) | Banner dọc Inno Setup (`164 × 314`, 24-bit BMP) |
| [assets/installer-small.bmp](../assets/installer-small.bmp) | Icon góc trên Inno Setup (`55 × 58`, 24-bit BMP) |
| [scripts/gen-icon.ps1](../scripts/gen-icon.ps1) | Script tự động tạo `.ico` và `.bmp` theo chuẩn Option 2A |
| [crates/zerocast-app/src/brand.rs](../crates/zerocast-app/src/brand.rs) | Vẽ vector `draw_logo_mark`, `draw_wordmark` và rasterizer SDF `render_app_icon_rgba` |
| [crates/zerocast-app/src/theme.rs](../crates/zerocast-app/src/theme.rs) | Preset `Zinc` + `Sky`, role `ROLE_BRAND_ACCENT`, `BADGE_TELEMETRY`, font fallback |
| [crates/zerocast-app/src/tray.rs](../crates/zerocast-app/src/tray.rs) | System Tray icon đồng bộ & chấm trạng thái `Host Live` |
| [crates/zerocast-app/src/ui.rs](../crates/zerocast-app/src/ui.rs) | Logo & wordmark tại Sidebar, Connected HUD và thẻ About |
