//! Захват экрана или окна приложения (для CV и записи кадров).

use anyhow::{Context, Result};
use image::RgbaImage;

/// Ключевые слова, по которым ищем окно игры.
const GAME_HINTS: [&str; 5] = ["genshin", "геншин", "原神", "yuanshen", "gi.exe"];

pub struct CapturedFrame {
    pub image: RgbaImage,
    pub source: String,
}

/// Захватить основной экран.
pub fn capture_screen() -> Result<CapturedFrame> {
    let monitors = xcap::Monitor::all().context("не удалось получить список экранов")?;
    let monitor = monitors.first().context("экран не найден")?;
    let image = monitor.capture_image().context("захват экрана")?;
    let source = format!(
        "экран {}x{}",
        monitor.width().unwrap_or(0),
        monitor.height().unwrap_or(0)
    );
    Ok(CapturedFrame { image, source })
}

/// Захватить окно игры (или самое крупное видимое окно, если игра не найдена).
pub fn capture_game_window() -> Result<CapturedFrame> {
    let windows = xcap::Window::all().context("не удалось получить список окон")?;
    let visible: Vec<_> = windows
        .into_iter()
        .filter(|w| !w.is_minimized().unwrap_or(false))
        .collect();

    let game = visible.iter().find(|w| {
        let name = format!(
            "{} {}",
            w.app_name().unwrap_or_default(),
            w.title().unwrap_or_default()
        )
        .to_lowercase();
        GAME_HINTS.iter().any(|hint| name.contains(hint))
    });

    let window = game
        .or_else(|| {
            visible
                .iter()
                .filter(|w| !w.title().unwrap_or_default().trim().is_empty())
                .max_by_key(|w| w.width().unwrap_or(0) * w.height().unwrap_or(0))
        })
        .context("подходящее окно не найдено")?;

    let image = window.capture_image().context("захват окна")?;
    let source = format!(
        "окно «{}» {}x{}",
        window.title().unwrap_or_default(),
        window.width().unwrap_or(0),
        window.height().unwrap_or(0)
    );
    Ok(CapturedFrame { image, source })
}
