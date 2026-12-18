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
    path::PathBuf,
    time::Duration,
};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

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

    // Точки (маркеры). ~22 МБ JSON, кэшируется на диск.
    let bytes = get_cached(
        &client,
        &format!("{STATIC_BASE}/v1/map/point/list?map_id={MAP_ID}&app_sn={APP_SN}&lang=en-us"),
        &dir.join(format!("point_list_{MAP_ID}.json")),
    )?;
    let points: Envelope<PointListData> =
        serde_json::from_slice(&bytes).context("point list: bad JSON")?;
    let points = points.into_data()?.point_list;

    Ok(MapData {
        detail,
        label_trees,
        points,
    })
}

pub fn cache_dir() -> PathBuf {
    if let Some(dirs) = directories::ProjectDirs::from("dev", "EasyImpact", "EasyImpact") {
        dirs.cache_dir().to_path_buf()
    } else {
        std::env::temp_dir().join("easyimpact")
    }
}

/// Каталог с готовым офлайн-набором ассетов (data/offline или assets/offline рядом с exe).
/// Если он есть, данные и картинки читаются оттуда без интернета.
pub fn offline_dir() -> Option<PathBuf> {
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
}

fn get_cached(client: &reqwest::blocking::Client, url: &str, path: &PathBuf) -> Result<Vec<u8>> {
    // Офлайн-набор в приоритете.
    if let Some(offline) = offline_dir() {
        if let Some(name) = path.file_name() {
            if let Ok(bytes) = fs::read(offline.join(name)) {
                return Ok(bytes);
            }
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
