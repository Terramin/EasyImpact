//! Резервные копии данных приложения: экспорт/импорт JSON и автоматические
//! снимки с ротацией. Токены HoYoLAB в копии не попадают.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::account::{self, Profile};

pub const FORMAT: &str = "easyimpact-backup";
pub const VERSION: u32 = 1;
/// Сколько автоматических копий хранится.
pub const AUTO_KEEP: usize = 10;
/// Минимальный интервал между автоматическими копиями.
const AUTO_INTERVAL: Duration = Duration::from_secs(15);

/// Файлы профиля, которые попадают в копию.
const PROFILE_FILES: [&str; 4] = [
    "collected.json",
    "achievements_progress.json",
    "settings.json",
    "hoyolab_sync.json",
];

#[derive(Debug, Serialize, Deserialize)]
pub struct BackupFile {
    pub format: String,
    pub version: u32,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub profiles: Vec<BackupProfile>,
    #[serde(default)]
    pub ui: serde_json::Value,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BackupProfile {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub uid: String,
    /// Имя файла -> JSON-содержимое.
    #[serde(default)]
    pub files: HashMap<String, serde_json::Value>,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ImportReport {
    pub profiles: usize,
    pub files: usize,
    pub skipped: usize,
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn read_value(path: &Path) -> Option<serde_json::Value> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Собрать копию в памяти.
pub fn build(root: &Path, profiles: &[Profile]) -> BackupFile {
    let mut entries = Vec::new();
    for profile in profiles {
        let dir = root.join("profiles").join(&profile.id);
        let mut files = HashMap::new();
        for name in PROFILE_FILES {
            if let Some(value) = read_value(&dir.join(name)) {
                files.insert(name.to_string(), value);
            }
        }
        entries.push(BackupProfile {
            id: profile.id.clone(),
            name: profile.name.clone(),
            uid: profile.uid.clone(),
            files,
        });
    }

    BackupFile {
        format: FORMAT.to_string(),
        version: VERSION,
        created_at: now_secs(),
        profiles: entries,
        ui: read_value(&root.join("ui.json")).unwrap_or(serde_json::Value::Null),
    }
}

pub fn export(root: &Path, profiles: &[Profile], path: &Path) -> Result<()> {
    let backup = build(root, profiles);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_vec_pretty(&backup)?)
        .with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

/// Импортировать копию. Совпадение профиля: id, затем uid, затем имя.
/// Перед восстановлением создаётся страховочный снимок текущих данных.
pub fn import(root: &Path, profiles: &[Profile], path: &Path) -> Result<ImportReport> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let backup: BackupFile = serde_json::from_slice(&bytes).context("не JSON резервной копии")?;
    if backup.format != FORMAT {
        bail!("неизвестный формат резервной копии: {}", backup.format);
    }

    // Страховка перед перезаписью (без троттлинга).
    let _ = snapshot(root, profiles);

    let mut report = ImportReport::default();
    for entry in &backup.profiles {
        let found = profiles
            .iter()
            .find(|p| p.id == entry.id)
            .or_else(|| {
                (!entry.uid.is_empty())
                    .then(|| profiles.iter().find(|p| !p.uid.is_empty() && p.uid == entry.uid))
                    .flatten()
            })
            .or_else(|| {
                profiles
                    .iter()
                    .find(|p| p.name.eq_ignore_ascii_case(&entry.name))
            });

        let Some(profile) = found else {
            report.skipped += 1;
            continue;
        };

        let dir = root.join("profiles").join(&profile.id);
        fs::create_dir_all(&dir)?;
        let mut restored = 0;
        for (name, value) in &entry.files {
            // Восстанавливаем только известные файлы, без путей.
            if !PROFILE_FILES.contains(&name.as_str()) {
                continue;
            }
            fs::write(dir.join(name), serde_json::to_vec_pretty(value)?)?;
            restored += 1;
        }
        if restored > 0 {
            report.profiles += 1;
            report.files += restored;
        }
    }

    if !backup.ui.is_null() {
        fs::write(root.join("ui.json"), serde_json::to_vec_pretty(&backup.ui)?)?;
    }

    Ok(report)
}

// ── Автоматические снимки ──────────────────────────────────────────────────

fn last_auto() -> &'static Mutex<Option<Instant>> {
    static LAST: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(None))
}

/// Автоматическая копия при изменении данных (не чаще раза в 15 секунд).
pub fn auto_backup() -> Result<Option<PathBuf>> {
    {
        let mut last = last_auto().lock().unwrap();
        if let Some(previous) = *last {
            if previous.elapsed() < AUTO_INTERVAL {
                return Ok(None);
            }
        }
        *last = Some(Instant::now());
    }
    let root = account::base_dir();
    let profiles = account::backup_profiles();
    snapshot(&root, &profiles).map(Some)
}

/// Сделать снимок и выполнить ротацию (оставить последние [`AUTO_KEEP`]).
pub fn snapshot(root: &Path, profiles: &[Profile]) -> Result<PathBuf> {
    let dir = root.join("backups");
    fs::create_dir_all(&dir)?;
    let backup = build(root, profiles);
    let path = dir.join(format!("auto-{:013}.json", now_millis()));
    fs::write(&path, serde_json::to_vec(&backup)?)?;
    rotate(&dir, AUTO_KEEP)?;
    Ok(path)
}

fn rotate(dir: &Path, keep: usize) -> Result<usize> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("auto-") && n.ends_with(".json"))
                .unwrap_or(false)
        })
        .collect();
    files.sort();
    let mut removed = 0;
    while files.len() > keep {
        let oldest = files.remove(0);
        if fs::remove_file(&oldest).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Сколько автоматических копий сейчас лежит на диске.
pub fn count() -> usize {
    fs::read_dir(account::backups_dir())
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| {
                    e.file_name()
                        .to_str()
                        .map(|n| n.starts_with("auto-") && n.ends_with(".json"))
                        .unwrap_or(false)
                })
                .count()
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "easyimpact-test-{name}-{}-{}",
            std::process::id(),
            now_millis()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn profile(id: &str, name: &str, uid: &str) -> Profile {
        Profile {
            id: id.to_string(),
            name: name.to_string(),
            uid: uid.to_string(),
            cookie_enc: "deadbeef".to_string(),
            created_at: 1,
        }
    }

    #[test]
    fn export_import_roundtrip() {
        let root = temp_root("backup-roundtrip");
        let profiles = vec![profile("p1", "Traveler", "111")];
        let dir = root.join("profiles").join("p1");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("collected.json"), b"[1,2,3]").unwrap();
        fs::write(dir.join("settings.json"), br#"{"theme":2,"ru":false}"#).unwrap();
        fs::write(root.join("ui.json"), br#"{"theme":2,"ru":false}"#).unwrap();

        let backup_path = root.join("export.json");
        export(&root, &profiles, &backup_path).unwrap();

        // Токены не должны попасть в копию.
        let text = fs::read_to_string(&backup_path).unwrap();
        assert!(!text.contains("cookie"));
        assert!(!text.contains("deadbeef"));
        assert!(text.contains("Traveler"));

        // Портим данные и восстанавливаем.
        fs::write(dir.join("collected.json"), b"[9]").unwrap();
        let report = import(&root, &profiles, &backup_path).unwrap();
        assert_eq!(report.profiles, 1);
        assert_eq!(report.files, 2);
        let restored: Vec<i64> =
            serde_json::from_str(&fs::read_to_string(dir.join("collected.json")).unwrap()).unwrap();
        assert_eq!(restored, vec![1, 2, 3]);
        assert!(fs::read_to_string(dir.join("settings.json"))
            .unwrap()
            .contains("\"theme\": 2"));

        // Появился страховочный снимок.
        let backups = fs::read_dir(root.join("backups")).unwrap().count();
        assert!(backups >= 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn import_skips_unknown_profiles() {
        let root = temp_root("backup-skip");
        let profiles = vec![profile("p1", "Traveler", "111")];
        let backup = BackupFile {
            format: FORMAT.to_string(),
            version: VERSION,
            created_at: 0,
            profiles: vec![BackupProfile {
                id: "other".into(),
                name: "Nobody".into(),
                uid: "999".into(),
                files: HashMap::new(),
            }],
            ui: serde_json::Value::Null,
        };
        let path = root.join("b.json");
        fs::write(&path, serde_json::to_vec(&backup).unwrap()).unwrap();
        let report = import(&root, &profiles, &path).unwrap();
        assert_eq!(report.skipped, 1);
        assert_eq!(report.profiles, 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rotation_keeps_latest() {
        let root = temp_root("backup-rotate");
        let dir = root.join("backups");
        fs::create_dir_all(&dir).unwrap();
        for i in 0..14 {
            fs::write(dir.join(format!("auto-{i:013}.json")), b"{}").unwrap();
        }
        let removed = rotate(&dir, AUTO_KEEP).unwrap();
        assert_eq!(removed, 4);
        let left: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(left.len(), AUTO_KEEP);
        // Самые новые (13) на месте, старые удалены.
        assert!(left.iter().any(|n| n.contains("0000000000013")));
        assert!(!left.iter().any(|n| n.contains("0000000000000")));
        let _ = fs::remove_dir_all(&root);
    }
}
