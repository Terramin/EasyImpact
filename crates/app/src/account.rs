//! Профили HoYoLAB: cookie-токены (шифрование Windows DPAPI), активный профиль
//! и каталоги данных. Пароли не используются: авторизация идёт cookie-строкой
//! или парой ltoken/ltuid, как на act.hoyolab.com.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{OnceLock, RwLock},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{LocalFree, HLOCAL},
        Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPT_INTEGER_BLOB},
    },
};

use crate::hoyolab_user::UserInfo;

const PROFILES_FILE: &str = "hoyolab_profiles.json";
const SESSION_FILE: &str = "session.json";

// ── Каталоги ────────────────────────────────────────────────────────────────

fn active_slot() -> &'static RwLock<Option<PathBuf>> {
    static SLOT: OnceLock<RwLock<Option<PathBuf>>> = OnceLock::new();
    SLOT.get_or_init(|| RwLock::new(None))
}

/// Корень данных приложения (`%LOCALAPPDATA%\EasyImpact\EasyImpact\data`).
/// Переменная окружения `EASYIMPACT_DATA_DIR` подменяет каталог (тесты, скриншоты).
pub fn base_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("EASYIMPACT_DATA_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dirs) = directories::ProjectDirs::from("dev", "EasyImpact", "EasyImpact") {
        dirs.data_dir().to_path_buf()
    } else {
        std::env::temp_dir().join("easyimpact-data")
    }
}

pub fn guest_dir() -> PathBuf {
    base_dir().join("guest")
}

/// Каталог данных активного профиля (или гостевой, пока никто не вошёл).
/// Сюда пишутся collected.json, achievements_progress.json и настройки.
pub fn user_data_dir() -> PathBuf {
    let dir = active_slot()
        .read()
        .ok()
        .and_then(|slot| slot.clone())
        .unwrap_or_else(guest_dir);
    let _ = fs::create_dir_all(&dir);
    dir
}

fn set_active_dir(dir: Option<PathBuf>) {
    if let Some(dir) = &dir {
        let _ = fs::create_dir_all(dir);
    }
    if let Ok(mut slot) = active_slot().write() {
        *slot = dir;
    }
}

pub fn backups_dir() -> PathBuf {
    base_dir().join("backups")
}

// ── Профили ────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Profile {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub uid: String,
    /// Зашифрованный DPAPI cookie-заголовок в hex. В открытом виде не хранится.
    #[serde(default)]
    pub cookie_enc: String,
    #[serde(default)]
    pub created_at: u64,
}

impl Profile {
    /// Первая буква имени для аватара.
    pub fn initial(&self) -> String {
        self.name
            .chars()
            .find(|c| c.is_alphanumeric())
            .map(|c| c.to_uppercase().to_string())
            .unwrap_or_else(|| "?".to_string())
    }
}

#[derive(Default, Serialize, Deserialize)]
struct ProfilesFile {
    #[serde(default)]
    profiles: Vec<Profile>,
}

#[derive(Default, Serialize, Deserialize)]
struct SessionFile {
    #[serde(default)]
    profile_id: Option<String>,
}

fn read_json<T: Default + for<'de> Deserialize<'de>>(path: &Path) -> T {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_vec_pretty(value)?)
        .with_context(|| format!("write {}", path.display()))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Менеджер профилей: список, активный профиль и сессия между запусками.
pub struct AccountManager {
    root: PathBuf,
    profiles: Vec<Profile>,
    active: Option<String>,
}

impl AccountManager {
    pub fn load() -> Self {
        Self::load_from(base_dir())
    }

    pub fn load_from(root: PathBuf) -> Self {
        let _ = fs::create_dir_all(root.join("profiles"));
        let _ = fs::create_dir_all(guest_dir());

        let profiles = read_json::<ProfilesFile>(&root.join(PROFILES_FILE)).profiles;
        let session = read_json::<SessionFile>(&root.join(SESSION_FILE));
        let active = session
            .profile_id
            .filter(|id| profiles.iter().any(|p| &p.id == id));

        let dir = active
            .as_ref()
            .map(|id| root.join("profiles").join(id));
        set_active_dir(dir);

        Self {
            root,
            profiles,
            active,
        }
    }

    pub fn profiles(&self) -> &[Profile] {
        &self.profiles
    }

    pub fn active_profile(&self) -> Option<&Profile> {
        let id = self.active.as_ref()?;
        self.profiles.iter().find(|p| &p.id == id)
    }

    pub fn profile_dir(&self, id: &str) -> PathBuf {
        self.root.join("profiles").join(id)
    }

    pub fn is_active(&self, id: &str) -> bool {
        self.active.as_deref() == Some(id)
    }

    /// Расшифровать cookie активного профиля (только в памяти).
    pub fn active_cookie(&self) -> Result<String, String> {
        let profile = self
            .active_profile()
            .ok_or_else(|| "Профиль не выбран".to_string())?;
        unprotect(&profile.cookie_enc)
    }

    pub fn activate(&mut self, id: &str) -> Result<(), String> {
        if !self.profiles.iter().any(|p| p.id == id) {
            return Err("Профиль не найден".to_string());
        }
        self.active = Some(id.to_string());
        set_active_dir(Some(self.profile_dir(id)));
        self.save_session().map_err(|e| e.to_string())
    }

    pub fn logout(&mut self) {
        self.active = None;
        set_active_dir(None);
        let _ = self.save_session();
    }

    /// Добавить профиль по данным HoYoLAB или обновить существующий (по uid).
    pub fn upsert_from_user(&mut self, info: &UserInfo, cookie: &str) -> Result<Profile, String> {
        let cookie_enc = protect(cookie)?;
        let name = if !info.nickname.trim().is_empty() {
            info.nickname.trim().to_string()
        } else if !info.uid.trim().is_empty() {
            format!("HoYoLAB {}", info.uid)
        } else {
            "HoYoLAB".to_string()
        };

        let existing = if info.uid.is_empty() {
            None
        } else {
            self.profiles.iter().position(|p| p.uid == info.uid)
        };

        let profile = if let Some(index) = existing {
            let profile = &mut self.profiles[index];
            profile.name = name;
            profile.cookie_enc = cookie_enc;
            profile.clone()
        } else {
            let first_profile = self.profiles.is_empty();
            let profile = Profile {
                id: self.new_id(),
                name,
                uid: info.uid.clone(),
                cookie_enc,
                created_at: now_secs(),
            };
            self.profiles.push(profile.clone());
            if first_profile {
                migrate_legacy_data(&self.profile_dir(&profile.id));
            }
            profile
        };

        self.active = Some(profile.id.clone());
        set_active_dir(Some(self.profile_dir(&profile.id)));
        self.save().map_err(|e| e.to_string())?;
        self.save_session().map_err(|e| e.to_string())?;
        Ok(profile)
    }

    pub fn update_active_name(&mut self, name: &str) -> Result<(), String> {
        let Some(id) = self.active.clone() else {
            return Ok(());
        };
        if let Some(profile) = self.profiles.iter_mut().find(|p| p.id == id) {
            if profile.name != name && !name.trim().is_empty() {
                profile.name = name.trim().to_string();
                self.save().map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    fn new_id(&self) -> String {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let mut id = format!("hl-{millis:x}");
        let mut n = 1;
        while self.profiles.iter().any(|p| p.id == id) {
            id = format!("hl-{millis:x}-{n}");
            n += 1;
        }
        id
    }

    fn save(&self) -> Result<()> {
        write_json(
            &self.root.join(PROFILES_FILE),
            &ProfilesFile {
                profiles: self.profiles.clone(),
            },
        )
    }

    fn save_session(&self) -> Result<()> {
        write_json(
            &self.root.join(SESSION_FILE),
            &SessionFile {
                profile_id: self.active.clone(),
            },
        )
    }
}

/// Снимок профилей с диска для автоматических резервных копий.
pub fn backup_profiles() -> Vec<Profile> {
    read_json::<ProfilesFile>(&base_dir().join(PROFILES_FILE)).profiles
}

/// Перенести старые локальные данные (до появления профилей) в первый профиль.
fn migrate_legacy_data(profile_dir: &Path) {
    let legacy = crate::hoyolab::cache_dir();
    for name in ["collected.json", "achievements_progress.json"] {
        let target = profile_dir.join(name);
        if target.exists() {
            continue;
        }
        if let Ok(bytes) = fs::read(legacy.join(name)) {
            let _ = fs::create_dir_all(profile_dir);
            let _ = fs::write(target, bytes);
        }
    }
}

// ── DPAPI ──────────────────────────────────────────────────────────────────

/// Зашифровать строку текущим пользователем Windows (hex-строка на выходе).
pub fn protect(plain: &str) -> Result<String, String> {
    let bytes = plain.as_bytes();
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptProtectData(
            &input,
            PCWSTR::null(),
            None,
            None,
            None,
            0,
            &mut output,
        )
        .map_err(|e| format!("DPAPI protect: {e}"))?;
    }
    let encrypted =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec() };
    unsafe {
        LocalFree(Some(HLOCAL(output.pbData as *mut core::ffi::c_void)));
    }
    Ok(to_hex(&encrypted))
}

/// Расшифровать hex-строку, созданную [`protect`].
pub fn unprotect(hex: &str) -> Result<String, String> {
    let encrypted = from_hex(hex)?;
    if encrypted.is_empty() {
        return Ok(String::new());
    }
    let input = CRYPT_INTEGER_BLOB {
        cbData: encrypted.len() as u32,
        pbData: encrypted.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptUnprotectData(
            &input,
            None,
            None,
            None,
            None,
            0,
            &mut output,
        )
        .map_err(|e| format!("DPAPI unprotect: {e}"))?;
    }
    let plain = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec() };
    unsafe {
        LocalFree(Some(HLOCAL(output.pbData as *mut core::ffi::c_void)));
    }
    String::from_utf8(plain).map_err(|_| "DPAPI: некорректный UTF-8".to_string())
}

fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn from_hex(hex: &str) -> Result<Vec<u8>, String> {
    if hex.len() % 2 != 0 {
        return Err("hex: нечётная длина".to_string());
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    let bytes = hex.as_bytes();
    for pair in bytes.chunks(2) {
        let s = std::str::from_utf8(pair).map_err(|_| "hex: не UTF-8".to_string())?;
        out.push(u8::from_str_radix(s, 16).map_err(|_| "hex: неверный символ".to_string())?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip() {
        let data = [0u8, 1, 15, 16, 255, 42];
        assert_eq!(from_hex(&to_hex(&data)).unwrap(), data);
        assert!(from_hex("zz").is_err());
        assert!(from_hex("123").is_err());
    }

    #[test]
    fn dpapi_roundtrip() {
        let secret = "ltoken_v2=secret-value; ltuid_v2=123456";
        let encrypted = protect(secret).expect("protect");
        assert_ne!(encrypted, secret);
        assert!(!encrypted.contains("secret"));
        let decrypted = unprotect(&encrypted).expect("unprotect");
        assert_eq!(decrypted, secret);
    }

    #[test]
    fn initial_from_name() {
        let profile = Profile {
            id: "x".into(),
            name: "Ваня".into(),
            uid: "1".into(),
            cookie_enc: String::new(),
            created_at: 0,
        };
        assert_eq!(profile.initial(), "В");
    }
}
