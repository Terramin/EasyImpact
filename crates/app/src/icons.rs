//! Фоновая загрузка иконок меток (по id категории) с дисковым кэшем.

use std::{
    collections::HashSet,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
};

use crossbeam_channel::{Receiver, Sender};

const ICON_WORKERS: usize = 3;

pub struct IconResult {
    pub label_id: i64,
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

#[derive(Default)]
struct IconShared {
    results: Mutex<Vec<IconResult>>,
    requested: Mutex<HashSet<i64>>,
}

pub struct IconService {
    shared: Arc<IconShared>,
    tx: Sender<(i64, String)>,
}

impl IconService {
    pub fn new() -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        let shared = Arc::new(IconShared::default());
        let dir = crate::hoyolab::cache_dir().join("icons");

        for _ in 0..ICON_WORKERS {
            let rx = rx.clone();
            let shared = shared.clone();
            let dir = dir.clone();
            thread::spawn(move || worker(rx, shared, dir));
        }

        Self { shared, tx }
    }

    /// Запросить иконку категории, если она ещё не запрашивалась.
    pub fn request(&self, label_id: i64, url: &str) {
        let mut requested = self.shared.requested.lock().unwrap();
        if requested.insert(label_id) {
            let _ = self.tx.send((label_id, url.to_string()));
        }
    }

    /// Иконка вытеснена из кэша картинок: разрешаем запросить её снова.
    pub fn release(&self, label_id: i64) {
        self.shared.requested.lock().unwrap().remove(&label_id);
    }

    pub fn drain_results(&self) -> Vec<IconResult> {
        std::mem::take(&mut *self.shared.results.lock().unwrap())
    }
}

fn worker(rx: Receiver<(i64, String)>, shared: Arc<IconShared>, dir: PathBuf) {
    let client = match reqwest::blocking::Client::builder()
        .user_agent("EasyImpact/0.1")
        .timeout(std::time::Duration::from_secs(60))
        .build()
    {
        Ok(c) => c,
        Err(err) => {
            eprintln!("icon worker: cannot create HTTP client: {err}");
            return;
        }
    };

    for (label_id, url) in rx {
        let path = dir.join(format!("{label_id}.png"));
        let offline = crate::hoyolab::offline_dir()
            .map(|d| d.join("icons").join(format!("{label_id}.png")));
        let bytes = if let Some(bytes) = offline.and_then(|f| fs::read(f).ok()) {
            bytes
        } else if let Ok(bytes) = fs::read(&path) {
            bytes
        } else {
            match client
                .get(&url)
                .send()
                .and_then(|r| r.error_for_status())
                .and_then(|r| r.bytes())
            {
                Ok(bytes) => {
                    let _ = fs::create_dir_all(&dir);
                    let _ = fs::write(&path, &bytes);
                    bytes.to_vec()
                }
                Err(err) => {
                    eprintln!("icon {label_id}: {err}");
                    continue;
                }
            }
        };

        match image::load_from_memory(&bytes) {
            Ok(img) => {
                let rgba = img.to_rgba8();
                let (width, height) = rgba.dimensions();
                shared.results.lock().unwrap().push(IconResult {
                    label_id,
                    rgba: rgba.into_raw(),
                    width,
                    height,
                });
            }
            Err(err) => eprintln!("icon {label_id}: decode failed: {err}"),
        }
    }
}
