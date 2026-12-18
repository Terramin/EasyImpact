//! Полная офлайн-загрузка ассетов карты в `data/offline/`.
//!
//! Скачивает:
//! - JSON-данные Hoyolab (список карт, деревья категорий RU/EN, точки)
//! - все иконки категорий
//! - все тайлы карты Тейвата (зумы min..max)
//!
//! Запуск из корня проекта: `cargo run --release --example offline_assets`
//! Загрузка возобновляемая: уже скачанные файлы пропускаются.

use std::{
    collections::VecDeque,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

use serde_json::Value;

const MAP_ID: i64 = 2;
const APP_SN: &str = "ys_obc";
const API_BASE: &str = "https://sg-public-api.hoyolab.com/common/map_user/ys_obc";
const STATIC_BASE: &str = "https://sg-public-api-static.hoyolab.com/common/map_user/ys_obc";
const TILE_BASE: &str = "https://act-webstatic.hoyoverse.com/map_manage/map";
const WORKERS: usize = 8;

fn main() -> anyhow::Result<()> {
    let root = PathBuf::from("data").join("offline");
    fs::create_dir_all(&root)?;

    let client = reqwest::blocking::Client::builder()
        .user_agent("EasyImpact/0.1")
        .timeout(Duration::from_secs(120))
        .build()?;

    // ── 1. JSON-данные ──────────────────────────────────────────────────
    let map_list = root.join("map_list.json");
    ensure_json(
        &client,
        &map_list,
        &format!("{API_BASE}/v1/map/list?app_sn={APP_SN}&lang=en-us"),
    )?;
    for lang in ["ru-ru", "en-us"] {
        ensure_json(
            &client,
            &root.join(format!("label_tree_{MAP_ID}_{lang}.json")),
            &format!("{STATIC_BASE}/v1/map/label/tree?map_id={MAP_ID}&app_sn={APP_SN}&lang={lang}"),
        )?;
    }
    ensure_json(
        &client,
        &root.join(format!("point_list_{MAP_ID}.json")),
        &format!("{STATIC_BASE}/v1/map/point/list?map_id={MAP_ID}&app_sn={APP_SN}&lang=en-us"),
    )?;

    // ── 2. Иконки категорий ────────────────────────────────────────────
    let tree: Value = serde_json::from_slice(&fs::read(
        root.join(format!("label_tree_{MAP_ID}_ru-ru.json")),
    )?)?;
    let mut icons: Vec<(PathBuf, String)> = Vec::new();
    if let Some(nodes) = tree["data"]["tree"].as_array() {
        walk_icons(nodes, &root.join("icons"), &mut icons);
    }
    println!("icons to fetch: {}", icons.len());
    download_many(icons, "icons");

    // ── 3. Тайлы карты ────────────────────────────────────────────────
    let map_list_data: Value = serde_json::from_slice(&fs::read(&map_list)?)?;
    let entry = map_list_data["data"]["all_map_list"]
        .as_array()
        .and_then(|list| list.iter().find(|e| e["id"].as_i64() == Some(MAP_ID)))
        .ok_or_else(|| anyhow::anyhow!("map {MAP_ID} not found"))?;
    let detail = &entry["detail_v2"];
    let version = detail["map_version"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("no map_version"))?
        .to_string();
    let total = [
        detail["total_size"][0].as_f64().unwrap_or(0.0),
        detail["total_size"][1].as_f64().unwrap_or(0.0),
    ];
    let min_zoom = detail["min_zoom"].as_i64().unwrap_or(-4) as i32;
    let max_zoom = detail["max_zoom"].as_i64().unwrap_or(0) as i32;

    let mut tiles: Vec<(PathBuf, String)> = Vec::new();
    let tile_dir = root.join("tiles").join(&version);
    for z in min_zoom..=max_zoom {
        let level = 2f64.powi(z);
        let nx = (total[0] * level / 256.0).ceil() as i64;
        let ny = (total[1] * level / 256.0).ceil() as i64;
        let prefix = if z < 0 { "N" } else { "P" };
        for y in 0..ny {
            for x in 0..nx {
                let name = format!("{x}_{y}_{prefix}{}.png", z.abs());
                let url = format!("{TILE_BASE}/{MAP_ID}/{version}/{name}");
                tiles.push((tile_dir.join(&name), url));
            }
        }
        println!("zoom {z}: {nx}x{ny} tiles");
    }
    println!("tiles to fetch: {}", tiles.len());
    download_many(tiles, "tiles");

    println!("offline assets ready in {}", root.display());
    Ok(())
}

fn ensure_json(client: &reqwest::blocking::Client, path: &Path, url: &str) -> anyhow::Result<()> {
    if path.exists() && fs::metadata(path)?.len() > 64 {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = client.get(url).send()?.error_for_status()?.bytes()?;
    fs::write(path, &bytes)?;
    println!("saved {}", path.display());
    Ok(())
}

fn walk_icons(nodes: &[Value], dir: &Path, out: &mut Vec<(PathBuf, String)>) {
    for node in nodes {
        let id = node["id"].as_i64().unwrap_or(0);
        let icon = node["icon"].as_str().unwrap_or("");
        if !icon.is_empty() {
            out.push((dir.join(format!("{id}.png")), icon.to_string()));
        }
        if let Some(children) = node["children"].as_array() {
            walk_icons(children, dir, out);
        }
    }
}

/// Параллельно скачивает пары (путь, url), пропуская уже существующие файлы.
fn download_many(items: Vec<(PathBuf, String)>, label: &str) {
    let total = items.len();
    let queue = Arc::new(Mutex::new(items.into_iter().collect::<VecDeque<_>>()));
    let done = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();

    for _ in 0..WORKERS {
        let queue = queue.clone();
        let done = done.clone();
        let label = label.to_string();
        handles.push(thread::spawn(move || {
            let client = reqwest::blocking::Client::builder()
                .user_agent("EasyImpact/0.1")
                .timeout(Duration::from_secs(60))
                .build()
                .expect("http client");
            loop {
                let next = { queue.lock().unwrap().pop_front() };
                let Some((path, url)) = next else { break };
                if !path.exists() {
                    if let Some(parent) = path.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    match client
                        .get(&url)
                        .send()
                        .and_then(|r| r.error_for_status())
                        .and_then(|r| r.bytes())
                    {
                        Ok(bytes) => {
                            let _ = fs::write(&path, &bytes);
                            // Вежливая пауза, чтобы сервер не отдал 429.
                            thread::sleep(Duration::from_millis(200));
                        }
                        Err(err) => eprintln!("{url}: {err}"),
                    }
                }
                let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                if n % 500 == 0 || n == total {
                    println!("{label}: {n}/{total}");
                }
            }
        }));
    }
    for handle in handles {
        let _ = handle.join();
    }
}
