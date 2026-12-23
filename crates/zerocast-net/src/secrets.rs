use std::{
    ffi::{OsStr, c_void},
    fs::{self, File, OpenOptions},
    io::Write,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle},
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use rand::RngCore;
use serde::{Deserialize, Serialize};
use windows::Win32::{
    Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_EXISTS, ERROR_SHARING_VIOLATION, HANDLE,
        HLOCAL, INVALID_HANDLE_VALUE, LocalFree,
    },
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SDDL_REVISION_1,
        },
        Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_LOCAL_MACHINE, CRYPTPROTECT_UI_FORBIDDEN,
            CryptProtectData, CryptUnprotectData,
        },
        GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_ELEVATION,
        TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenUser,
    },
    Storage::FileSystem::{
        CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_WRITE, FILE_SHARE_NONE,
        LOCKFILE_EXCLUSIVE_LOCK, LockFileEx, UnlockFileEx,
    },
    System::{
        IO::OVERLAPPED,
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};
use windows_core::{PCWSTR, PWSTR};

use crate::NetError;

const USER_DPAPI_PREFIX: &str = "dpapi:u1:";
const MACHINE_DPAPI_PREFIX: &str = "dpapi:m1:";
const DPAPI_ENTROPY: &[u8] = b"ZeroCast-DPAPI-v1";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DaemonSecrets {
    pub screen_password: String,
    pub sync_password: String,
}

impl std::fmt::Debug for DaemonSecrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonSecrets")
            .field("screen_password", &"<redacted>")
            .field("sync_password", &"<redacted>")
            .finish()
    }
}

unsafe fn zero_bytes(ptr: *mut u8, len: usize) {
    if !ptr.is_null() && len > 0 {
        for i in 0..len {
            unsafe { std::ptr::write_volatile(ptr.add(i), 0) };
        }
        std::sync::atomic::compiler_fence(Ordering::SeqCst);
    }
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// Returns `true` if the current process token is elevated (Administrator or LocalSystem).
pub fn is_process_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        );
        let _ = CloseHandle(token);
        ok.is_ok() && elevation.TokenIsElevated != 0
    }
}

/// Returns the string SID (e.g. `S-1-5-21-...`) of the current process token user.
pub fn current_user_sid_string() -> std::io::Result<String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e.to_string()))?;

        let mut needed = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        if needed == 0 {
            let _ = CloseHandle(token);
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "failed to query TokenUser size",
            ));
        }

        let mut buf = vec![0u64; (needed as usize).div_ceil(std::mem::size_of::<u64>())];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            needed,
            &mut needed,
        );
        let _ = CloseHandle(token);
        ok.map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e.to_string()))?;

        let token_user = &*(buf.as_ptr().cast::<TOKEN_USER>());
        let mut sid_str = PWSTR::null();
        ConvertSidToStringSidW(token_user.User.Sid, &mut sid_str)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e.to_string()))?;
        if sid_str.0.is_null() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "ConvertSidToStringSidW returned null",
            ));
        }

        let mut len = 0usize;
        while *sid_str.0.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(sid_str.0, len);
        let result = String::from_utf16_lossy(slice);
        let _ = LocalFree(HLOCAL(sid_str.0.cast::<c_void>()));
        Ok(result)
    }
}

/// Builds a protected NTFS file SDDL granting full access only to SYSTEM, Administrators,
/// and optionally the current user SID (when `admin_only` is `false`).
pub fn build_restricted_file_sddl(admin_only: bool) -> std::io::Result<String> {
    if admin_only {
        Ok("D:P(A;;FA;;;SY)(A;;FA;;;BA)".to_string())
    } else {
        Ok(format!(
            "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;{})",
            current_user_sid_string()?
        ))
    }
}

fn dpapi_protect(plaintext: &str, machine_scope: bool) -> std::io::Result<String> {
    if plaintext.is_empty() {
        return Ok(String::new());
    }
    let mut data_bytes = plaintext.as_bytes().to_vec();
    let mut entropy_bytes = DPAPI_ENTROPY.to_vec();
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: data_bytes.len() as u32,
        pbData: data_bytes.as_mut_ptr(),
    };
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: entropy_bytes.len() as u32,
        pbData: entropy_bytes.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();
    let flags = CRYPTPROTECT_UI_FORBIDDEN
        | if machine_scope {
            CRYPTPROTECT_LOCAL_MACHINE
        } else {
            0
        };

    let protect_res = unsafe {
        CryptProtectData(
            &in_blob,
            PCWSTR::null(),
            Some(&entropy_blob),
            None,
            None,
            flags,
            &mut out_blob,
        )
    };
    unsafe {
        zero_bytes(data_bytes.as_mut_ptr(), data_bytes.len());
    }
    protect_res.map_err(|e| std::io::Error::other(format!("CryptProtectData failed: {e}")))?;

    unsafe {
        let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
        let encoded = hex::encode(slice);
        zero_bytes(out_blob.pbData, out_blob.cbData as usize);
        let _ = LocalFree(HLOCAL(out_blob.pbData.cast::<c_void>()));
        let prefix = if machine_scope {
            MACHINE_DPAPI_PREFIX
        } else {
            USER_DPAPI_PREFIX
        };
        Ok(format!("{prefix}{encoded}"))
    }
}

/// Encrypts a secret bound to the current Windows user profile via DPAPI.
pub fn protect_secret_user(plaintext: &str) -> std::io::Result<String> {
    dpapi_protect(plaintext, false)
}

/// Encrypts a secret bound to the local Windows machine via DPAPI (readable by SYSTEM & elevated worker).
pub fn protect_secret_machine(plaintext: &str) -> std::io::Result<String> {
    dpapi_protect(plaintext, true)
}

/// Decrypts a DPAPI-protected secret, or passes through legacy plaintext unchanged.
pub fn unprotect_secret(stored: &str) -> std::io::Result<String> {
    let hex_payload = if let Some(rest) = stored.strip_prefix(USER_DPAPI_PREFIX) {
        rest
    } else if let Some(rest) = stored.strip_prefix(MACHINE_DPAPI_PREFIX) {
        rest
    } else {
        return Ok(stored.to_string());
    };

    let mut cipher_bytes = hex::decode(hex_payload)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    let mut entropy_bytes = DPAPI_ENTROPY.to_vec();
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: cipher_bytes.len() as u32,
        pbData: cipher_bytes.as_mut_ptr(),
    };
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: entropy_bytes.len() as u32,
        pbData: entropy_bytes.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();

    unsafe {
        CryptUnprotectData(
            &in_blob,
            None,
            Some(&entropy_blob),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
        .map_err(|e| std::io::Error::other(format!("CryptUnprotectData failed: {e}")))?;
        let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
        let decoded = String::from_utf8(slice.to_vec());
        zero_bytes(out_blob.pbData, out_blob.cbData as usize);
        let _ = LocalFree(HLOCAL(out_blob.pbData.cast::<c_void>()));
        decoded.map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))
    }
}

/// Generates a cryptographically random 128-bit hex secret (32 chars).
pub fn generate_random_secret() -> String {
    let mut buf = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

fn temp_sibling_path(path: &Path) -> PathBuf {
    let pid = std::process::id();
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let rnd: u64 = rand::random();
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tmpfile");
    path.with_file_name(format!("{file_name}.{pid}.{seq}.{rnd:016x}.tmp"))
}

fn rename_with_retry(tmp_path: &Path, dst_path: &Path) -> std::io::Result<()> {
    let mut last_err = None;
    for attempt in 0..3 {
        match fs::rename(tmp_path, dst_path) {
            Ok(()) => return Ok(()),
            Err(err) => {
                let code = err.raw_os_error();
                let retryable = code == Some(ERROR_ACCESS_DENIED.0 as i32)
                    || code == Some(ERROR_SHARING_VIOLATION.0 as i32);
                last_err = Some(err);
                if retryable && attempt < 2 {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                break;
            }
        }
    }
    let _ = fs::remove_file(tmp_path);
    Err(last_err.unwrap_or_else(|| std::io::Error::other("atomic rename failed")))
}

/// Atomically writes `bytes` to `path` via a sibling temp file + `sync_all` + rename.
pub fn atomic_write_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let mut tmp_path = PathBuf::new();
    let mut file = None;
    for attempt in 0..16 {
        let candidate = temp_sibling_path(path);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => {
                tmp_path = candidate;
                file = Some(f);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && attempt < 15 => {
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    let mut file = file.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "failed to create unique temp file",
        )
    })?;
    let write_res = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    rename_with_retry(&tmp_path, path)
}

/// Atomically writes `bytes` to `path` with a fail-closed restricted NTFS DACL.
pub fn atomic_write_restricted_file(
    path: &Path,
    bytes: &[u8],
    admin_only: bool,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let sddl = build_restricted_file_sddl(admin_only)?;
    let sddl_wide = to_wide_null(OsStr::new(&sddl));
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_wide.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("ConvertStringSecurityDescriptorToSecurityDescriptorW failed: {e}"),
            )
        })?;
        if sd.0.is_null() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "security descriptor conversion returned null",
            ));
        }
    }

    struct SdGuard(*mut c_void);
    impl Drop for SdGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = LocalFree(HLOCAL(self.0));
                }
            }
        }
    }
    let _sd_guard = SdGuard(sd.0);

    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };

    let mut tmp_path = PathBuf::new();
    let mut file = None;
    for attempt in 0..16 {
        let candidate = temp_sibling_path(path);
        let tmp_wide = to_wide_null(candidate.as_os_str());
        let handle_res = unsafe {
            CreateFileW(
                PCWSTR(tmp_wide.as_ptr()),
                FILE_GENERIC_WRITE.0,
                FILE_SHARE_NONE,
                Some(&sa),
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        };
        match handle_res {
            Ok(handle) if handle != INVALID_HANDLE_VALUE => {
                tmp_path = candidate;
                file = Some(unsafe { File::from_raw_handle(handle.0) });
                break;
            }
            Ok(_) => return Err(std::io::Error::last_os_error()),
            Err(e) if e.code() == ERROR_FILE_EXISTS.to_hresult() && attempt < 15 => continue,
            Err(e) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("CreateFileW failed for restricted file: {e}"),
                ));
            }
        }
    }
    let mut file = file.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "failed to create unique restricted temp file",
        )
    })?;
    drop(_sd_guard);

    let write_res = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    rename_with_retry(&tmp_path, path)
}

struct FileLockGuard {
    file: File,
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let mut overlapped = OVERLAPPED::default();
        unsafe {
            let _ = UnlockFileEx(
                HANDLE(self.file.as_raw_handle()),
                0,
                u32::MAX,
                u32::MAX,
                &mut overlapped,
            );
        }
    }
}

/// Runs `f` while holding an exclusive cross-process Win32 byte-range lock on `lock_path`.
pub fn with_file_lock<T>(
    lock_path: &Path,
    f: impl FnOnce() -> Result<T, NetError>,
) -> Result<T, NetError> {
    if let Some(parent) = lock_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    let mut overlapped = OVERLAPPED::default();
    unsafe {
        LockFileEx(
            HANDLE(file.as_raw_handle()),
            LOCKFILE_EXCLUSIVE_LOCK,
            0,
            u32::MAX,
            u32::MAX,
            &mut overlapped,
        )
        .map_err(|e| NetError::Io(std::io::Error::other(format!("LockFileEx failed: {e}"))))?;
    }
    let _guard = FileLockGuard { file };
    f()
}

/// Returns `%ProgramData%\ZeroCast\service_secrets.json` (fallback `C:\ProgramData\ZeroCast\service_secrets.json`).
pub fn service_secrets_path() -> PathBuf {
    std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
        .join("ZeroCast")
        .join("service_secrets.json")
}

/// Persists daemon screen & sync passwords encrypted with machine-scope DPAPI and a restricted DACL.
pub fn save_daemon_secrets(
    path: &Path,
    screen_password: &str,
    sync_password: &str,
    admin_only: bool,
) -> std::io::Result<()> {
    let payload = DaemonSecrets {
        screen_password: protect_secret_machine(screen_password)?,
        sync_password: protect_secret_machine(sync_password)?,
    };
    let bytes = serde_json::to_vec_pretty(&payload)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    atomic_write_restricted_file(path, &bytes, admin_only)
}

/// Loads and decrypts daemon screen & sync passwords from a secrets JSON file.
pub fn load_daemon_secrets(path: &Path) -> std::io::Result<DaemonSecrets> {
    let bytes = fs::read(path)?;
    let raw: DaemonSecrets = serde_json::from_slice(&bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(DaemonSecrets {
        screen_password: unprotect_secret(&raw.screen_password)?,
        sync_password: unprotect_secret(&raw.sync_password)?,
    })
}

/// Quotes a single command-line argument according to Windows `CommandLineToArgvW` rules.
pub fn quote_win32_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => {
                backslashes += 1;
            }
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            c => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(c);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpapi_user_and_machine_roundtrip() {
        let secret = "p@ss\"w0rd\\with$unicode-việt";
        let u = protect_secret_user(secret).unwrap();
        assert!(u.starts_with(USER_DPAPI_PREFIX));
        assert!(!u.contains(secret));
        assert_eq!(unprotect_secret(&u).unwrap(), secret);

        let m = protect_secret_machine(secret).unwrap();
        assert!(m.starts_with(MACHINE_DPAPI_PREFIX));
        assert!(!m.contains(secret));
        assert_eq!(unprotect_secret(&m).unwrap(), secret);

        // Legacy plaintext passthrough.
        assert_eq!(unprotect_secret("legacy-plain").unwrap(), "legacy-plain");

        // Empty string stays empty.
        assert_eq!(protect_secret_user("").unwrap(), "");
        assert_eq!(protect_secret_machine("").unwrap(), "");
    }

    #[test]
    fn daemon_secrets_debug_redacts_passwords() {
        let secrets = DaemonSecrets {
            screen_password: "super-secret-screen-pw".into(),
            sync_password: "super-secret-sync-pw".into(),
        };
        let dbg = format!("{secrets:?}");
        assert!(!dbg.contains("super-secret-screen-pw"));
        assert!(!dbg.contains("super-secret-sync-pw"));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn dpapi_decrypt_failure_returns_error_on_corrupt_or_tampered_ciphertext() {
        assert!(unprotect_secret("dpapi:u1:not-hex!!").is_err());
        assert!(unprotect_secret("dpapi:u1:deadbeef").is_err());

        let valid = protect_secret_user("sensitive-value").unwrap();
        let mut chars: Vec<char> = valid.chars().collect();
        let last = chars.last_mut().unwrap();
        *last = if *last == '0' { '1' } else { '0' };
        let tampered: String = chars.into_iter().collect();
        assert!(unprotect_secret(&tampered).is_err());

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("daemon_secrets.json");
        fs::write(
            &path,
            r#"{"screen_password":"dpapi:m1:deadbeef","sync_password":"ok"}"#,
        )
        .unwrap();
        assert!(load_daemon_secrets(&path).is_err());
    }

    #[test]
    fn daemon_secrets_file_encrypts_on_disk_and_roundtrips() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("daemon_secrets.json");
        save_daemon_secrets(&path, "screen-pw-123", "sync-pw-456", false).unwrap();

        let disk = fs::read_to_string(&path).unwrap();
        assert!(!disk.contains("screen-pw-123"));
        assert!(!disk.contains("sync-pw-456"));
        assert!(disk.contains(MACHINE_DPAPI_PREFIX));

        let loaded = load_daemon_secrets(&path).unwrap();
        assert_eq!(loaded.screen_password, "screen-pw-123");
        assert_eq!(loaded.sync_password, "sync-pw-456");
    }

    #[test]
    fn quote_win32_arg_handles_quotes_and_trailing_backslashes() {
        assert_eq!(quote_win32_arg(""), r#""""#);
        assert_eq!(quote_win32_arg("plain"), "plain");
        assert_eq!(quote_win32_arg(r#"a"b"#), r#""a\"b""#);
        assert_eq!(quote_win32_arg(r#"trail\"#), r#"trail\"#);
        assert_eq!(quote_win32_arg(r#"a\"b"#), r#""a\\\"b""#);
        assert_eq!(quote_win32_arg("with space"), r#""with space""#);
        assert_eq!(
            quote_win32_arg(r#"C:\dir with space\"#),
            r#""C:\dir with space\\""#
        );
    }

    #[test]
    fn temp_sibling_path_and_random_secret_are_unpredictable() {
        let p = Path::new(r"C:\tmp\service_secrets.json");
        let t1 = temp_sibling_path(p);
        let t2 = temp_sibling_path(p);
        assert_ne!(t1, t2);
        let name1 = t1.file_name().unwrap().to_str().unwrap();
        assert!(name1.ends_with(".tmp"));
        // Includes random 16-hex-char suffix segment before .tmp.
        assert!(name1.split('.').count() >= 5);

        let s1 = generate_random_secret();
        let s2 = generate_random_secret();
        assert_eq!(s1.len(), 32);
        assert_ne!(s1, s2);
    }

    #[test]
    fn atomic_write_restricted_file_creates_and_overwrites_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("restricted.bin");
        atomic_write_restricted_file(&path, b"first", false).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"first");
        atomic_write_restricted_file(&path, b"second-payload", false).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second-payload");
    }
}
