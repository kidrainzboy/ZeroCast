# ZeroCast Agent Rules

## Quy tắc quản lý phiên bản (Versioning Rule)

Luôn cập nhật số phiên bản mới (theo chuẩn SemVer `MAJOR.MINOR.PATCH`) **sau khi sửa lỗi, thêm tính năng mới, và khi build bản release**:

- **Sửa lỗi (bugfix)**: tăng `PATCH` (ví dụ: `0.3.2` → `0.3.3`).
- **Thêm tính năng (feature)**: tăng `MINOR` và đặt `PATCH` về `0` (ví dụ: `0.3.3` → `0.4.0`).
- **Thay đổi phá vỡ tương thích (breaking change)**: tăng `MAJOR` (ví dụ: `0.4.0` → `1.0.0`).
- **Build bản release**: đảm bảo số phiên bản đã được nâng tương ứng với các thay đổi kể từ bản phát hành trước đó trước khi chạy `cargo build --release` hoặc `scripts/build-installer.ps1`.

### Các tệp phải cập nhật đồng bộ

Mỗi khi thay đổi phiên bản, phải cập nhật đồng bộ toàn bộ các vị trí sau:

1. `Cargo.toml` — trường `version = "X.Y.Z"` trong `[workspace.package]` (tất cả crate thành viên dùng `version.workspace = true`).
2. `installer/zerocast.iss` — `#define MyAppVersion "X.Y.Z"`.
3. `scripts/build-installer.ps1` — `$Version = "X.Y.Z"`.
4. `README.md` — tên gói cài đặt `ZeroCast-Setup-X.Y.Z-x64.exe` và bản portable `ZeroCast-X.Y.Z-win64-portable.zip`.

Sau khi sửa `Cargo.toml`, chạy `cargo check --workspace` (hoặc `cargo build --release`) để đồng bộ `Cargo.lock`.
