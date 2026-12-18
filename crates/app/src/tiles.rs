//! Пул фоновой загрузки тайлов карты с дисковым кэшем.
//!
//! UI-поток только кладёт запросы в канал и забирает готовые результаты,
//! поэтому Slint никогда не блокируется сетью. Режим Prefetch сохраняет
//! тайлы на диск без декодирования (офлайн-загрузка карты).

use std::{
    collections::HashSet,
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
};

use crossbeam_channel::{Receiver, Sender};

const TILE_BASE: &str = "https://act-webstatic.hoyoverse.com/map_manage/map";
const WORKERS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TileKey {
    /// Уровень тайлов (отрицательный: -4..=0).
    pub z: i32,
    pub x: i32,
    pub y: i32,
}

impl TileKey {
    pub fn file_name(&self) -> String {
        let prefix = if self.z < 0 { "N" } else { "P" };
        format!("{}_{}_{}{}.png", self.x, self.y, prefix, self.z.abs())
    }
}

enum TileRequest {
    View(TileKey),
    Prefetch(TileKey),
}

pub struct TileResult {
    pub key: TileKey,
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

#[derive(Default)]
pub struct TileShared {
    pub results: Mutex<Vec<TileResult>>,
    requested: Mutex<HashSet<TileKey>>,
    prefetch_total: AtomicUsize,
    prefetch_done: AtomicUsize,
    prefetch_cancel: AtomicBool,
}

pub struct TileService {
    shared: Arc<TileShared>,
    tx: Sender<TileRequest>,
}

impl TileService {
    pub fn new(map_id: i64, map_version: String) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        let shared = Arc::new(TileShared::default());
        let dir = crate::hoyolab::cache_dir()
            .join("tiles")
            .join(map_id.to_string());

        for _ in 0..WORKERS {
            let rx = rx.clone();
            let shared = shared.clone();
            let dir = dir.clone();
            let map_version = map_version.clone();
            thread::spawn(move || worker(rx, shared, dir, map_version, map_id));
        }

        Self { shared, tx }
    }

    /// Запросить тайл для отображения, если он ещё не запрашивался.
    pub fn request(&self, key: TileKey) {
        let mut requested = self.shared.requested.lock().unwrap();
        if requested.insert(key) {
            let _ = self.tx.send(TileRequest::View(key));
        }
    }

    /// Тайл вытеснен из кэша картинок: разрешаем запросить его снова.
    pub fn release(&self, key: TileKey) {
        self.shared.requested.lock().unwrap().remove(&key);
    }

    /// Начать офлайн-загрузку: сбрасывает счётчики прогресса.
    pub fn begin_prefetch(&self) {
        self.shared.prefetch_total.store(0, Ordering::SeqCst);
        self.shared.prefetch_done.store(0, Ordering::SeqCst);
        self.shared.prefetch_cancel.store(false, Ordering::SeqCst);
    }

    /// Сохранить тайл на диск (без декодирования).
    pub fn prefetch(&self, key: TileKey) {
        let mut requested = self.shared.requested.lock().unwrap();
        if requested.insert(key) {
            self.shared.prefetch_total.fetch_add(1, Ordering::SeqCst);
            let _ = self.tx.send(TileRequest::Prefetch(key));
        }
    }

    pub fn prefetch_progress(&self) -> (usize, usize) {
        (
            self.shared.prefetch_done.load(Ordering::SeqCst),
            self.shared.prefetch_total.load(Ordering::SeqCst),
        )
    }

    pub fn cancel_prefetch(&self) {
        self.shared.prefetch_cancel.store(true, Ordering::SeqCst);
    }

    /// Забрать все готовые тайлы (вызывается из UI-потока).
    pub fn drain_results(&self) -> Vec<TileResult> {
        std::mem::take(&mut *self.shared.results.lock().unwrap())
    }
}

fn worker(
    rx: Receiver<TileRequest>,
    shared: Arc<TileShared>,
    dir: PathBuf,
    map_version: String,
    map_id: i64,
) {
    let client = match reqwest::blocking::Client::builder()
        .user_agent("EasyImpact/0.1")
        .timeout(std::time::Duration::from_secs(60))
        .build()
    {
        Ok(c) => c,
        Err(err) => {
            eprintln!("tile worker: cannot create HTTP client: {err}");
            return;
        }
    };

    for request in rx {
        let (key, prefetch) = match request {
            TileRequest::View(key) => (key, false),
            TileRequest::Prefetch(key) => (key, true),
        };
        if prefetch && shared.prefetch_cancel.load(Ordering::SeqCst) {
            continue;
        }

        let file = dir.join(&map_version).join(key.file_name());
        let offline = crate::hoyolab::offline_dir()
            .map(|d| d.join("tiles").join(&map_version).join(key.file_name()));
        let bytes = if let Some(bytes) = offline.and_then(|f| fs::read(f).ok()) {
            bytes
        } else if let Ok(bytes) = fs::read(&file) {
            bytes
        } else {
            let url = format!("{TILE_BASE}/{map_id}/{map_version}/{}", key.file_name());
            match client
                .get(&url)
                .send()
                .and_then(|r| r.error_for_status())
                .and_then(|r| r.bytes())
            {
                Ok(bytes) => {
                    if let Some(parent) = file.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    let _ = fs::write(&file, &bytes);
                    bytes.to_vec()
                }
                Err(err) => {
                    eprintln!("tile {:?}: {err}", key);
                    if prefetch {
                        shared.prefetch_done.fetch_add(1, Ordering::SeqCst);
                    }
                    continue;
                }
            }
        };

        if prefetch {
            shared.prefetch_done.fetch_add(1, Ordering::SeqCst);
            continue;
        }

        match image::load_from_memory(&bytes) {
            Ok(img) => {
                let rgba = img.to_rgba8();
                // Полностью прозрачные тайлы не держим в памяти.
                if rgba.pixels().all(|p| p.0[3] == 0) {
                    continue;
                }
                let (width, height) = rgba.dimensions();
                shared.results.lock().unwrap().push(TileResult {
                    key,
                    rgba: rgba.into_raw(),
                    width,
                    height,
                });
            }
            Err(err) => eprintln!("tile {:?}: decode failed: {err}", key),
        }
    }
}
