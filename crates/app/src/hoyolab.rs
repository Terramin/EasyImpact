//! Клиент официального interactive map API Hoyolab + локальный кэш.
//!
//! Данные полностью публичные (не требуют авторизации):
//! - список карт: `/v1/map/list`
//! - метаданные карты: `/v3/map/info`
//! - дерево категорий: `/v1/map/label/tree`
//! - точки: `/v1/map/point/list`

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::cache::{self, Reader, Stamp, Writer};

pub const MAP_ID: i64 = 2;
pub const APP_SN: &str = "ys_obc";

const API_BASE: &str = "https://sg-public-api.hoyolab.com/common/map_user/ys_obc";
const STATIC_BASE: &str = "https://sg-public-api-static.hoyolab.com/common/map_user/ys_obc";

const LANGS: [&str; 2] = ["ru-ru", "en-us"];

// ── API-модели ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
pub struct DetailV2 {
    pub total_size: [f64; 2],
    #[allow(dead_code)]
    pub padding: [f64; 2],
    pub origin: [f64; 2],
    pub map_version: String,
    pub min_zoom: i32,
    pub max_zoom: i32,
    #[allow(dead_code)]
    #[serde(default)]
    pub original_map_size: [f64; 2],
}

#[derive(Debug, Clone, Deserialize)]
pub struct LabelNode {
    pub id: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub icon: String,
    #[serde(default)]
    pub children: Vec<LabelNode>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ApiPoint {
    pub id: i64,
    pub label_id: i64,
    pub x_pos: f64,
    pub y_pos: f64,
    #[serde(default)]
    pub display_state: i32,
}

#[derive(Deserialize)]
struct Envelope<T> {
    retcode: i32,
    message: String,
    data: Option<T>,
}

impl<T> Envelope<T> {
    fn into_data(self) -> Result<T> {
        if self.retcode != 0 {
            bail!("Hoyolab API error {}: {}", self.retcode, self.message);
        }
        self.data.context("Hoyolab API returned no data")
    }
}

#[derive(Deserialize)]
struct MapListData {
    #[serde(default)]
    all_map_list: Vec<MapListEntry>,
}

#[derive(Deserialize)]
struct MapListEntry {
    id: i64,
    #[serde(default)]
    detail_v2: serde_json::Value,
}

#[derive(Deserialize)]
struct LabelTreeData {
    tree: Vec<LabelNode>,
}

#[derive(Deserialize)]
struct PointListData {
    point_list: Vec<ApiPoint>,
}

// ── Загруженный набор данных ───────────────────────────────────────────────

pub struct MapData {
    pub detail: DetailV2,
    /// Дерево категорий по языкам: "ru-ru" / "en-us".
    pub label_trees: HashMap<String, Vec<LabelNode>>,
    pub points: Vec<ApiPoint>,
}

// ── Загрузка ───────────────────────────────────────────────────────────────

const POINTS_MAGIC: &[u8; 8] = b"EIPTS\0\x01\0";

pub fn load() -> Result<MapData> {
    let client = reqwest::blocking::Client::builder()
        .user_agent("EasyImpact/0.1 (fan-made Genshin map companion)")
        .timeout(Duration::from_secs(120))
        .build()?;
    let dir = cache_dir();

    // Метаданные карты (origin, total_size, версия тайлов, зум-диапазон).
    let bytes = get_cached(
        &client,
        &format!("{API_BASE}/v1/map/list?app_sn={APP_SN}&lang=en-us"),
        &dir.join("map_list.json"),
    )?;
    let list: Envelope<MapListData> = serde_json::from_slice(&bytes).context("map list: bad JSON")?;
    let list = list.into_data()?;
    let entry = list
        .all_map_list
        .iter()
        .find(|e| e.id == MAP_ID)
        .context("map 2 (Teyvat) not found in map list")?;
    let detail: DetailV2 =
        serde_json::from_value(entry.detail_v2.clone()).context("map 2 has no detail_v2")?;

    // Дерево категорий на обоих языках.
    let mut label_trees = HashMap::new();
    for lang in LANGS {
        let bytes = get_cached(
            &client,
            &format!("{STATIC_BASE}/v1/map/label/tree?map_id={MAP_ID}&app_sn={APP_SN}&lang={lang}"),
            &dir.join(format!("label_tree_{MAP_ID}_{lang}.json")),
        )?;
        let tree: Envelope<LabelTreeData> =
            serde_json::from_slice(&bytes).context("label tree: bad JSON")?;
        label_trees.insert(lang.to_string(), tree.into_data()?.tree);
    }

    // Точки (маркеры). ~22 МБ JSON: при первом запуске разбираем и кладём
    // компактный бинарный кэш, дальше читаем только его.
    let point_path = dir.join(format!("point_list_{MAP_ID}.json"));
    let bytes = get_cached(
        &client,
        &format!("{STATIC_BASE}/v1/map/point/list?map_id={MAP_ID}&app_sn={APP_SN}&lang=en-us"),
        &point_path,
    )?;
    let source = source_path(&point_path);
    let points = load_points(&bytes, &source)?;

    Ok(MapData {
        detail,
        label_trees,
        points,
    })
}

/// Разбор списка точек через бинарный кэш; при любой проблеме — обычный JSON.
fn load_points(bytes: &[u8], source: &Path) -> Result<Vec<ApiPoint>> {
    let timing = std::env::var_os("EASYIMPACT_TIMING").is_some();
    let t0 = std::time::Instant::now();
    let stamp = Stamp::for_file(source);
    let cache_path = cache_dir().join(format!("point_list_{MAP_ID}.bin"));

    if let Some(stamp) = stamp {
        if let Some(points) = cache::load(&cache_path, POINTS_MAGIC, stamp, read_points) {
            if timing {
                eprintln!(
                    "[timing] point_list: binary cache hit, {:?}, points {}",
                    t0.elapsed(),
                    points.len()
                );
            }
            return Ok(points);
        }
    }

    let t1 = std::time::Instant::now();
    let envelope: Envelope<PointListData> =
        serde_json::from_slice(bytes).context("point list: bad JSON")?;
    let points = envelope.into_data()?.point_list;
    if timing {
        eprintln!(
            "[timing] point_list: JSON parse {:?}, points {}",
            t1.elapsed(),
            points.len()
        );
    }
    if let Some(stamp) = stamp {
        cache::save(&cache_path, POINTS_MAGIC, stamp, |w| write_points(w, &points));
        if timing {
            if let Ok(meta) = fs::metadata(&cache_path) {
                eprintln!(
                    "[timing] point_list: binary cache written, {} bytes, total {:?}",
                    meta.len(),
                    t0.elapsed()
                );
            }
        }
    }
    Ok(points)
}

fn read_points(r: &mut Reader<'_>) -> Option<Vec<ApiPoint>> {
    let count = r.u32()? as usize;
    let mut points = Vec::with_capacity(count);
    for _ in 0..count {
        points.push(ApiPoint {
            id: r.i64()?,
            label_id: r.i64()?,
            x_pos: r.f64()?,
            y_pos: r.f64()?,
            display_state: r.u8()? as i32,
        });
    }
    Some(points)
}

fn write_points(w: &mut Writer, points: &[ApiPoint]) {
    w.u32(points.len() as u32);
    for p in points {
        w.i64(p.id);
        w.i64(p.label_id);
        w.f64(p.x_pos);
        w.f64(p.y_pos);
        w.u8(p.display_state as u8);
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, Deserialize)]
pub struct PointInfo {
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub img: String,
    #[serde(default, rename = "author_name")]
    pub author: String,
    #[serde(default)]
    pub ctime: String,
}

#[derive(Deserialize)]
struct PointInfoData {
    info: PointInfo,
}

/// Описание и картинка конкретной метки (кэшируется на диск).
pub fn fetch_point_info(point_id: i64, lang: &str) -> Result<PointInfo> {
    let dir = cache_dir().join("point_info");
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{point_id}_{lang}.json"));
    if let Ok(bytes) = fs::read(&path) {
        if let Ok(info) = serde_json::from_slice::<PointInfo>(&bytes) {
            return Ok(info);
        }
    }

    let client = reqwest::blocking::Client::builder()
        .user_agent("EasyImpact/0.1")
        .timeout(Duration::from_secs(30))
        .build()?;
    let url = format!(
        "{STATIC_BASE}/v1/map/point/info?map_id={MAP_ID}&point_id={point_id}&app_sn={APP_SN}&lang={lang}"
    );
    let envelope: Envelope<PointInfoData> = client.get(&url).send()?.error_for_status()?.json()?;
    let info = envelope.into_data()?.info;
    fs::write(&path, serde_json::to_vec(&info)?)?;
    Ok(info)
}

/// Скачать картинку и раскодировать в RGBA.
pub fn fetch_image_rgba(url: &str) -> Result<(Vec<u8>, u32, u32)> {
    let client = reqwest::blocking::Client::builder()
        .user_agent("EasyImpact/0.1")
        .timeout(Duration::from_secs(60))
        .build()?;
    let bytes = client.get(url).send()?.error_for_status()?.bytes()?;
    let image = image::load_from_memory(&bytes)?.to_rgba8();
    let (width, height) = image.dimensions();
    Ok((image.into_raw(), width, height))
}

pub fn cache_dir() -> PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        if let Some(dirs) = directories::ProjectDirs::from("dev", "EasyImpact", "EasyImpact") {
            dirs.cache_dir().to_path_buf()
        } else {
            std::env::temp_dir().join("easyimpact")
        }
    })
    .clone()
}

/// Каталог с готовым офлайн-набором ассетов (data/offline или assets/offline рядом с exe).
/// Если он есть, данные и картинки читаются оттуда без интернета.
pub fn offline_dir() -> Option<PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        let mut candidates = Vec::new();
        if let Ok(dir) = std::env::current_dir() {
            candidates.push(dir.join("data").join("offline"));
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(parent) = exe.parent() {
                candidates.push(parent.join("assets").join("offline"));
                candidates.push(parent.join("data").join("offline"));
            }
        }
        candidates.into_iter().find(|p| p.is_dir())
    })
    .clone()
}

/// Файл, из которого реально будут прочитаны данные: офлайн-набор в приоритете.
fn source_path(path: &Path) -> PathBuf {
    if let Some(offline) = offline_dir() {
        if let Some(name) = path.file_name() {
            let candidate = offline.join(name);
            if candidate.exists() {
                return candidate;
            }
        }
    }
    path.to_path_buf()
}

fn get_cached(client: &reqwest::blocking::Client, url: &str, path: &Path) -> Result<Vec<u8>> {
    // Офлайн-набор в приоритете.
    let source = source_path(path);
    if source.as_path() != path {
        if let Ok(bytes) = fs::read(&source) {
            return Ok(bytes);
        }
    }
    if let Ok(bytes) = fs::read(path) {
        if bytes.len() > 64 {
            return Ok(bytes);
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = client
        .get(url)
        .send()
        .with_context(|| format!("GET {url}"))?
        .error_for_status()
        .with_context(|| format!("GET {url} (status)"))?
        .bytes()?
        .to_vec();
    fs::write(path, &bytes)?;
    Ok(bytes)
}
