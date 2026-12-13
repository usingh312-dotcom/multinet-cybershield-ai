//! NM-08.UX1: Windows OS integration helpers (system proxy toggle with crash-safe
//! SQLite backup restore, Windows auto-start registry toggle, and persisted user preferences).
//!
//! All registry mutations are hidden behind `RegistryBackend` so unit tests exercise
//! backup/restore/toggle state transitions strictly in-memory without touching the host HKCU hive.

use crate::db::{self, DatabaseState};
use crate::IpcError;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;

pub const INTERNET_SETTINGS_KEY: &str =
    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings";
pub const WINDOWS_RUN_KEY: &str =
    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
pub const AUTOSTART_VALUE_NAME: &str = "MultiNetCyberShieldAI";
pub const SYSTEM_PROXY_BACKUP_KEY: &str = "system_proxy_backup";
pub const SHOW_ADVANCED_TOOLS_KEY: &str = "show_advanced_tools";
pub const UI_LANGUAGE_KEY: &str = "ui_language";
pub const DEFAULT_LOCAL_PROXY_ENDPOINT: &str = "127.0.0.1:10808";
const DEFAULT_PROXY_OVERRIDE: &str = "localhost;127.*;10.*;172.16.*;172.17.*;172.18.*;172.19.*;172.20.*;172.21.*;172.22.*;172.23.*;172.24.*;172.25.*;172.26.*;172.27.*;172.28.*;172.29.*;172.30.*;172.31.*;192.168.*;<local>";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SystemProxyBackup {
    pub had_proxy_enable: bool,
    pub prev_proxy_enable: u32,
    pub prev_proxy_server: Option<String>,
    pub prev_proxy_override: Option<String>,
    pub applied_proxy_server: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SystemProxyStatusDto {
    pub applied: bool,
    pub system_proxy_enabled: bool,
    pub has_pending_backup: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UserPreferencesDto {
    pub show_advanced_tools: bool,
    pub language: String,
}

impl Default for UserPreferencesDto {
    fn default() -> Self {
        Self {
            show_advanced_tools: false,
            language: "en".to_string(),
        }
    }
}

pub trait RegistryBackend: Send + Sync {
    fn query_string(&self, key: &str, name: &str) -> Result<Option<String>, String>;
    fn query_dword(&self, key: &str, name: &str) -> Result<Option<u32>, String>;
    fn set_string(&self, key: &str, name: &str, value: &str) -> Result<(), String>;
    fn set_dword(&self, key: &str, name: &str, value: u32) -> Result<(), String>;
    fn delete_value(&self, key: &str, name: &str) -> Result<(), String>;
    fn notify_proxy_changed(&self);
}

#[derive(Default)]
pub struct WindowsRegistryBackend;

#[cfg(windows)]
fn run_reg_command(args: &[&str]) -> Result<std::process::Output, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("reg.exe")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("failed to run reg.exe: {e}"))
}

#[cfg(not(windows))]
fn run_reg_command(_args: &[&str]) -> Result<std::process::Output, String> {
    Err("Windows registry operations are only supported on Windows".to_string())
}

fn parse_reg_query_output(stdout: &str, value_name: &str) -> Option<(String, String)> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        for reg_type in ["REG_DWORD", "REG_SZ", "REG_EXPAND_SZ"] {
            if let Some(idx) = trimmed.find(reg_type) {
                let left = trimmed[..idx].trim();
                if left.eq_ignore_ascii_case(value_name) {
                    let rest = trimmed[idx + reg_type.len()..].trim();
                    return Some((reg_type.to_string(), rest.to_string()));
                }
            }
        }
    }
    None
}

fn parse_dword_str(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u32::from_str_radix(hex, 16).ok()
    } else {
        trimmed.parse::<u32>().ok()
    }
}

impl RegistryBackend for WindowsRegistryBackend {
    fn query_string(&self, key: &str, name: &str) -> Result<Option<String>, String> {
        let out = run_reg_command(&["query", key, "/v", name])?;
        if !out.status.success() {
            return Ok(None);
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        Ok(parse_reg_query_output(&stdout, name).map(|(_, v)| v))
    }

    fn query_dword(&self, key: &str, name: &str) -> Result<Option<u32>, String> {
        let out = run_reg_command(&["query", key, "/v", name])?;
        if !out.status.success() {
            return Ok(None);
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        Ok(parse_reg_query_output(&stdout, name).and_then(|(_, v)| parse_dword_str(&v)))
    }

    fn set_string(&self, key: &str, name: &str, value: &str) -> Result<(), String> {
        let out = run_reg_command(&["add", key, "/v", name, "/t", "REG_SZ", "/d", value, "/f"])?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }

    fn set_dword(&self, key: &str, name: &str, value: u32) -> Result<(), String> {
        let val_str = value.to_string();
        let out = run_reg_command(&[
            "add",
            key,
            "/v",
            name,
            "/t",
            "REG_DWORD",
            "/d",
            &val_str,
            "/f",
        ])?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }

    fn delete_value(&self, key: &str, name: &str) -> Result<(), String> {
        let out = run_reg_command(&["delete", key, "/v", name, "/f"])?;
        if out.status.success() {
            Ok(())
        } else {
            // Missing value is already deleted
            Ok(())
        }
    }

    fn notify_proxy_changed(&self) {
        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::Foundation::FreeLibrary;
            use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};
            const INTERNET_OPTION_REFRESH: u32 = 37;
            const INTERNET_OPTION_SETTINGS_CHANGED: u32 = 39;

            let lib = LoadLibraryA(c"wininet.dll".as_ptr() as *const u8);
            if !lib.is_null() {
                if let Some(sym) =
                    GetProcAddress(lib, c"InternetSetOptionW".as_ptr() as *const u8)
                {
                    type InternetSetOptionFn = unsafe extern "system" fn(
                        *mut core::ffi::c_void,
                        u32,
                        *mut core::ffi::c_void,
                        u32,
                    ) -> i32;
                    let func: InternetSetOptionFn = std::mem::transmute(sym);
                    let _ = func(core::ptr::null_mut(), INTERNET_OPTION_SETTINGS_CHANGED, core::ptr::null_mut(), 0);
                    let _ = func(core::ptr::null_mut(), INTERNET_OPTION_REFRESH, core::ptr::null_mut(), 0);
                }
                let _ = FreeLibrary(lib);
            }
        }
    }
}

pub async fn get_system_proxy_status_with(
    reg: &dyn RegistryBackend,
    db: &DatabaseState,
) -> Result<SystemProxyStatusDto, IpcError> {
    let backup_raw = db::get_app_setting(db, SYSTEM_PROXY_BACKUP_KEY)
        .await
        .map_err(|e| IpcError::database_unavailable(e.to_string()))?;
    let enabled = reg
        .query_dword(INTERNET_SETTINGS_KEY, "ProxyEnable")
        .unwrap_or(None)
        .unwrap_or(0)
        != 0;
    let server = reg
        .query_string(INTERNET_SETTINGS_KEY, "ProxyServer")
        .unwrap_or(None);

    let applied = match backup_raw.as_deref() {
        Some(json) => serde_json::from_str::<SystemProxyBackup>(json)
            .map(|b| enabled && server.as_deref() == Some(b.applied_proxy_server.as_str()))
            .unwrap_or(false),
        None => false,
    };

    Ok(SystemProxyStatusDto {
        applied,
        system_proxy_enabled: enabled,
        has_pending_backup: backup_raw.is_some(),
    })
}

pub async fn apply_system_proxy_with(
    reg: &dyn RegistryBackend,
    db: &DatabaseState,
    endpoint: &str,
    updated_at: &str,
) -> Result<SystemProxyStatusDto, IpcError> {
    let existing_backup = db::get_app_setting(db, SYSTEM_PROXY_BACKUP_KEY)
        .await
        .map_err(|e| IpcError::database_unavailable(e.to_string()))?;

    if existing_backup.is_none() {
        let prev_enable = reg
            .query_dword(INTERNET_SETTINGS_KEY, "ProxyEnable")
            .map_err(IpcError::internal)?;
        let prev_server = reg
            .query_string(INTERNET_SETTINGS_KEY, "ProxyServer")
            .map_err(IpcError::internal)?;
        let prev_override = reg
            .query_string(INTERNET_SETTINGS_KEY, "ProxyOverride")
            .map_err(IpcError::internal)?;

        let backup = SystemProxyBackup {
            had_proxy_enable: prev_enable.is_some(),
            prev_proxy_enable: prev_enable.unwrap_or(0),
            prev_proxy_server: prev_server,
            prev_proxy_override: prev_override,
            applied_proxy_server: endpoint.to_string(),
        };
        let json = serde_json::to_string(&backup).map_err(|e| IpcError::internal(e.to_string()))?;
        db::set_app_setting(db, SYSTEM_PROXY_BACKUP_KEY, &json, updated_at)
            .await
            .map_err(|e| IpcError::database_unavailable(e.to_string()))?;
    }

    reg.set_string(INTERNET_SETTINGS_KEY, "ProxyServer", endpoint)
        .map_err(IpcError::internal)?;
    reg.set_string(INTERNET_SETTINGS_KEY, "ProxyOverride", DEFAULT_PROXY_OVERRIDE)
        .map_err(IpcError::internal)?;
    reg.set_dword(INTERNET_SETTINGS_KEY, "ProxyEnable", 1)
        .map_err(IpcError::internal)?;
    reg.notify_proxy_changed();

    get_system_proxy_status_with(reg, db).await
}

pub async fn restore_system_proxy_with(
    reg: &dyn RegistryBackend,
    db: &DatabaseState,
) -> Result<SystemProxyStatusDto, IpcError> {
    let backup_raw = db::get_app_setting(db, SYSTEM_PROXY_BACKUP_KEY)
        .await
        .map_err(|e| IpcError::database_unavailable(e.to_string()))?;

    if let Some(json) = backup_raw {
        if let Ok(backup) = serde_json::from_str::<SystemProxyBackup>(&json) {
            if backup.had_proxy_enable {
                reg.set_dword(
                    INTERNET_SETTINGS_KEY,
                    "ProxyEnable",
                    backup.prev_proxy_enable,
                )
                .map_err(IpcError::internal)?;
            } else {
                reg.set_dword(INTERNET_SETTINGS_KEY, "ProxyEnable", 0)
                    .map_err(IpcError::internal)?;
            }
            match backup.prev_proxy_server.as_deref() {
                Some(prev) => reg
                    .set_string(INTERNET_SETTINGS_KEY, "ProxyServer", prev)
                    .map_err(IpcError::internal)?,
                None => reg
                    .delete_value(INTERNET_SETTINGS_KEY, "ProxyServer")
                    .map_err(IpcError::internal)?,
            }
            match backup.prev_proxy_override.as_deref() {
                Some(prev) => reg
                    .set_string(INTERNET_SETTINGS_KEY, "ProxyOverride", prev)
                    .map_err(IpcError::internal)?,
                None => reg
                    .delete_value(INTERNET_SETTINGS_KEY, "ProxyOverride")
                    .map_err(IpcError::internal)?,
            }
            reg.notify_proxy_changed();
        }
        db::delete_app_setting(db, SYSTEM_PROXY_BACKUP_KEY)
            .await
            .map_err(|e| IpcError::database_unavailable(e.to_string()))?;
    } else if let Ok(Some(cur_server)) = reg.query_string(INTERNET_SETTINGS_KEY, "ProxyServer") {
        if cur_server == DEFAULT_LOCAL_PROXY_ENDPOINT {
            let _ = reg.set_dword(INTERNET_SETTINGS_KEY, "ProxyEnable", 0);
            let _ = reg.delete_value(INTERNET_SETTINGS_KEY, "ProxyServer");
            reg.notify_proxy_changed();
        }
    }

    get_system_proxy_status_with(reg, db).await
}

pub fn get_windows_autostart_with(reg: &dyn RegistryBackend) -> Result<bool, IpcError> {
    let val = reg
        .query_string(WINDOWS_RUN_KEY, AUTOSTART_VALUE_NAME)
        .map_err(IpcError::internal)?;
    Ok(val.is_some_and(|s| !s.trim().is_empty()))
}

pub fn set_windows_autostart_with(
    reg: &dyn RegistryBackend,
    enabled: bool,
    exe_path: &str,
) -> Result<bool, IpcError> {
    if enabled {
        let quoted = format!("\"{}\"", exe_path.trim().trim_matches('"'));
        reg.set_string(WINDOWS_RUN_KEY, AUTOSTART_VALUE_NAME, &quoted)
            .map_err(IpcError::internal)?;
    } else {
        reg.delete_value(WINDOWS_RUN_KEY, AUTOSTART_VALUE_NAME)
            .map_err(IpcError::internal)?;
    }
    get_windows_autostart_with(reg)
}

pub async fn get_user_preferences(db: &DatabaseState) -> Result<UserPreferencesDto, IpcError> {
    let show_adv = db::get_app_setting(db, SHOW_ADVANCED_TOOLS_KEY)
        .await
        .map_err(|e| IpcError::database_unavailable(e.to_string()))?
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
    let lang = db::get_app_setting(db, UI_LANGUAGE_KEY)
        .await
        .map_err(|e| IpcError::database_unavailable(e.to_string()))?
        .map(|v| {
            if v.trim().eq_ignore_ascii_case("hi") {
                "hi".to_string()
            } else {
                "en".to_string()
            }
        })
        .unwrap_or_else(|| "en".to_string());

    Ok(UserPreferencesDto {
        show_advanced_tools: show_adv,
        language: lang,
    })
}

pub async fn set_user_preferences(
    db: &DatabaseState,
    prefs: UserPreferencesDto,
    updated_at: &str,
) -> Result<UserPreferencesDto, IpcError> {
    let normalized_lang = if prefs.language.trim().eq_ignore_ascii_case("hi") {
        "hi".to_string()
    } else {
        "en".to_string()
    };
    db::set_app_setting(
        db,
        SHOW_ADVANCED_TOOLS_KEY,
        if prefs.show_advanced_tools {
            "true"
        } else {
            "false"
        },
        updated_at,
    )
    .await
    .map_err(|e| IpcError::database_unavailable(e.to_string()))?;
    db::set_app_setting(db, UI_LANGUAGE_KEY, &normalized_lang, updated_at)
        .await
        .map_err(|e| IpcError::database_unavailable(e.to_string()))?;

    Ok(UserPreferencesDto {
        show_advanced_tools: prefs.show_advanced_tools,
        language: normalized_lang,
    })
}

#[derive(Default)]
pub struct InMemoryRegistry {
    strings: Mutex<HashMap<(String, String), String>>,
    dwords: Mutex<HashMap<(String, String), u32>>,
    pub notifications: Mutex<u32>,
}

impl RegistryBackend for InMemoryRegistry {
    fn query_string(&self, key: &str, name: &str) -> Result<Option<String>, String> {
        Ok(self
            .strings
            .lock()
            .unwrap()
            .get(&(key.to_string(), name.to_string()))
            .cloned())
    }

    fn query_dword(&self, key: &str, name: &str) -> Result<Option<u32>, String> {
        Ok(self
            .dwords
            .lock()
            .unwrap()
            .get(&(key.to_string(), name.to_string()))
            .copied())
    }

    fn set_string(&self, key: &str, name: &str, value: &str) -> Result<(), String> {
        self.strings
            .lock()
            .unwrap()
            .insert((key.to_string(), name.to_string()), value.to_string());
        Ok(())
    }

    fn set_dword(&self, key: &str, name: &str, value: u32) -> Result<(), String> {
        self.dwords
            .lock()
            .unwrap()
            .insert((key.to_string(), name.to_string()), value);
        Ok(())
    }

    fn delete_value(&self, key: &str, name: &str) -> Result<(), String> {
        self.strings
            .lock()
            .unwrap()
            .remove(&(key.to_string(), name.to_string()));
        self.dwords
            .lock()
            .unwrap()
            .remove(&(key.to_string(), name.to_string()));
        Ok(())
    }

    fn notify_proxy_changed(&self) {
        *self.notifications.lock().unwrap() += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn system_proxy_backup_apply_and_crash_restore_preserve_previous_settings() {
        let data_dir =
            std::env::temp_dir().join(format!("multinet-os-settings-{}", uuid::Uuid::new_v4()));
        let db = db::initialize_database(&data_dir).await.unwrap();
        let reg = InMemoryRegistry::default();

        // Pre-existing corporate proxy on host
        reg.set_dword(INTERNET_SETTINGS_KEY, "ProxyEnable", 1)
            .unwrap();
        reg.set_string(INTERNET_SETTINGS_KEY, "ProxyServer", "corp-proxy:8080")
            .unwrap();

        let status = apply_system_proxy_with(
            &reg,
            &db,
            "127.0.0.1:10808",
            "2026-12-13T17:00:00Z",
        )
        .await
        .unwrap();
        assert!(status.applied);
        assert!(status.has_pending_backup);
        assert_eq!(
            reg.query_string(INTERNET_SETTINGS_KEY, "ProxyServer")
                .unwrap()
                .as_deref(),
            Some("127.0.0.1:10808")
        );

        // Simulate crash recovery on next boot calling restore_system_proxy_with
        let restored = restore_system_proxy_with(&reg, &db).await.unwrap();
        assert!(!restored.applied);
        assert!(!restored.has_pending_backup);
        assert_eq!(
            reg.query_dword(INTERNET_SETTINGS_KEY, "ProxyEnable").unwrap(),
            Some(1)
        );
        assert_eq!(
            reg.query_string(INTERNET_SETTINGS_KEY, "ProxyServer")
                .unwrap()
                .as_deref(),
            Some("corp-proxy:8080")
        );
        assert_eq!(*reg.notifications.lock().unwrap(), 2);

        db.pool.close().await;
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn system_proxy_restore_clears_values_when_none_existed_before() {
        let data_dir =
            std::env::temp_dir().join(format!("multinet-os-clean-{}", uuid::Uuid::new_v4()));
        let db = db::initialize_database(&data_dir).await.unwrap();
        let reg = InMemoryRegistry::default();

        apply_system_proxy_with(&reg, &db, "127.0.0.1:10808", "2026-12-13T17:00:00Z")
            .await
            .unwrap();
        let restored = restore_system_proxy_with(&reg, &db).await.unwrap();
        assert!(!restored.applied);
        assert!(!restored.system_proxy_enabled);
        assert_eq!(
            reg.query_dword(INTERNET_SETTINGS_KEY, "ProxyEnable").unwrap(),
            Some(0)
        );
        assert_eq!(
            reg.query_string(INTERNET_SETTINGS_KEY, "ProxyServer").unwrap(),
            None
        );

        db.pool.close().await;
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn windows_autostart_toggles_cleanly_in_mock_registry() {
        let reg = InMemoryRegistry::default();
        assert!(!get_windows_autostart_with(&reg).unwrap());
        assert!(
            set_windows_autostart_with(&reg, true, r"C:\Program Files\MultiNet\multinet.exe")
                .unwrap()
        );
        assert_eq!(
            reg.query_string(WINDOWS_RUN_KEY, AUTOSTART_VALUE_NAME)
                .unwrap()
                .as_deref(),
            Some(r#""C:\Program Files\MultiNet\multinet.exe""#)
        );
        assert!(!set_windows_autostart_with(&reg, false, "").unwrap());
        assert!(!get_windows_autostart_with(&reg).unwrap());
    }

    #[test]
    fn parses_reg_exe_query_output() {
        let sample = "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings\r\n    ProxyEnable    REG_DWORD    0x1\r\n    ProxyServer    REG_SZ    127.0.0.1:10808\r\n";
        let (t1, v1) = parse_reg_query_output(sample, "ProxyEnable").unwrap();
        assert_eq!(t1, "REG_DWORD");
        assert_eq!(parse_dword_str(&v1), Some(1));
        let (t2, v2) = parse_reg_query_output(sample, "ProxyServer").unwrap();
        assert_eq!(t2, "REG_SZ");
        assert_eq!(v2, "127.0.0.1:10808");
    }
}
