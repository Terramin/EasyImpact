//! Компьютерное зрение: OCR кадров игры и утилиты сопоставления текста.
//!
//! OCR выполняется встроенным движком Windows (Windows.Media.Ocr) через
//! PowerShell-обвязку `tools/ocr.ps1` — без внешних зависимостей.
//! Кадры RTMP-потока вытаскивает ffmpeg, если он установлен.

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        OnceLock,
    },
    time::Duration,
};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

#[derive(Clone, Debug)]
pub struct OcrLine {
    pub text: String,
    /// Левый край строки на кадре (для проверки, что штамп справа от строки).
    pub x: f64,
    /// Вертикальная позиция строки на кадре (для сопоставления строк списка).
    pub y: f64,
}

#[derive(Deserialize)]
struct OcrOutput {
    lines: Vec<OcrLineRaw>,
}

#[derive(Deserialize)]
struct OcrLineRaw {
    text: String,
    #[serde(default)]
    words: Vec<OcrWord>,
}

#[derive(Deserialize)]
struct OcrWord {
    x: f64,
    y: f64,
}

/// Распознать текст на изображении (PNG/JPG) встроенным OCR Windows.
/// Удобная обёртка без отмены (используется тестами).
#[cfg(test)]
pub fn ocr_image(path: &Path) -> Result<Vec<OcrLine>> {
    ocr_image_with_cancel(path, None)
}

/// То же, но с возможностью прервать: процесс PowerShell убивается, когда
/// флаг отмены выставлен (иначе скан папки ждал бы каждый кадр до конца).
pub fn ocr_image_with_cancel(path: &Path, cancel: Option<&AtomicBool>) -> Result<Vec<OcrLine>> {
    if !path.exists() {
        bail!("файл не найден: {}", path.display());
    }
    // WinRT требует абсолютный нормализованный путь.
    let path = std::fs::canonicalize(path)
        .with_context(|| format!("путь не найден: {}", path.display()))?;
    let path = match path.to_string_lossy().strip_prefix(r"\\?\") {
        Some(stripped) => PathBuf::from(stripped),
        None => path,
    };

    let script = ocr_script()?;
    let mut child = Command::new("powershell")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(script)
        .arg("-Path")
        .arg(&path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("не удалось запустить powershell")?;

    // Читаем вывод в отдельных потоках, чтобы процесс не заблокировался на
    // заполненном буфере, пока мы ждём его завершения.
    let mut stdout = child.stdout.take().context("нет stdout у OCR")?;
    let mut stderr = child.stderr.take().context("нет stderr у OCR")?;
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf
    });

    let mut cancelled = false;
    let status = loop {
        if let Some(flag) = cancel {
            if flag.load(Ordering::Relaxed) {
                cancelled = true;
                let _ = child.kill();
                break child.wait()?;
            }
        }
        match child.try_wait()? {
            Some(status) => break status,
            None => std::thread::sleep(Duration::from_millis(30)),
        }
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();

    if cancelled {
        bail!("OCR отменён");
    }
    if !status.success() {
        bail!(
            "OCR завершился с ошибкой: {}",
            String::from_utf8_lossy(&stderr).trim()
        );
    }
    parse_ocr_output(&stdout)
}

/// PowerShell-обвязка OCR: 5 КБ скрипта пишутся во временный файл один раз за запуск.
fn ocr_script() -> Result<&'static PathBuf> {
    static SCRIPT: OnceLock<Option<PathBuf>> = OnceLock::new();
    SCRIPT
        .get_or_init(|| {
            let path = std::env::temp_dir().join("easyimpact_ocr.ps1");
            fs::write(&path, include_str!("../../../tools/ocr.ps1"))
                .ok()
                .map(|_| path)
        })
        .as_ref()
        .context("не удалось записать OCR-скрипт")
}

fn parse_ocr_output(bytes: &[u8]) -> Result<Vec<OcrLine>> {
    // PowerShell 5.1 пишет вывод перенаправления в UTF-16LE с BOM.
    let text = if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16(&units)?
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };

    let parsed: OcrOutput = serde_json::from_str(text.trim()).context("некорректный JSON от OCR")?;
    Ok(parsed
        .lines
        .into_iter()
        .map(|line| {
            let y = line
                .words
                .iter()
                .map(|w| w.y)
                .fold(f64::MAX, f64::min);
            let x = line
                .words
                .iter()
                .map(|w| w.x)
                .fold(f64::MAX, f64::min);
            OcrLine {
                text: line.text,
                x: if x == f64::MAX { 0.0 } else { x },
                y: if y == f64::MAX { 0.0 } else { y },
            }
        })
        .collect())
}

/// Запустить ffmpeg, который сохраняет кадры RTMP-потока в каталог (1 кадр / 3 с).
#[allow(dead_code)]
pub fn spawn_rtmp_frames(url: &str, dir: &Path) -> Result<std::process::Child> {
    if Command::new("ffmpeg").arg("-version").output().is_err() {
        bail!("ffmpeg не найден: установите ffmpeg для захвата RTMP");
    }
    fs::create_dir_all(dir)?;
    for entry in fs::read_dir(dir)?.flatten() {
        let _ = fs::remove_file(entry.path());
    }

    let pattern = dir.join("frame_%05d.png");
    Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-i",
            url,
            "-vf",
            "fps=1/3",
            "-y",
        ])
        .arg(&pattern)
        .stdin(Stdio::null())
        .spawn()
        .context("не удалось запустить ffmpeg")
}

/// Кадры, появившиеся в каталоге после запуска потока.
#[allow(dead_code)]
pub fn frames_in(dir: &Path) -> Vec<PathBuf> {
    let mut frames: Vec<PathBuf> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().map(|e| e == "png").unwrap_or(false))
                .collect()
        })
        .unwrap_or_default();
    frames.sort();
    frames
}

/// Нормализация текста для сравнения: нижний регистр, только слова.
pub fn normalize(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Похожесть строк 0..1 (нормализованное расстояние Левенштейна).
pub fn similarity(a: &str, b: &str) -> f64 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    let distance = prev[b.len()] as f64;
    1.0 - distance / a.len().max(b.len()) as f64
}

/// Строка OCR достаточно близка к названию достижения.
pub fn text_matches(name: &str, line: &str) -> bool {
    if name.is_empty() || line.is_empty() {
        return false;
    }
    let name_words: Vec<&str> = name.split(' ').collect();
    let line_words: Vec<&str> = line.split(' ').collect();
    if name_words.is_empty() || line_words.is_empty() {
        return false;
    }
    // Слишком длинная строка - это описание, а не название.
    if line_words.len() > name_words.len() + 4 {
        return false;
    }
    if line == name {
        return true;
    }

    fn word_hit(word: &str, pool: &[&str]) -> bool {
        pool.iter()
            .any(|candidate| *candidate == word || similarity(word, candidate) > 0.82)
    }

    // Почти все слова названия должны быть в строке.
    let coverage = name_words
        .iter()
        .filter(|w| word_hit(w, &line_words))
        .count() as f64
        / name_words.len() as f64;

    if name_words.len() >= 2 && coverage >= 0.85 {
        return true;
    }
    if name_words.len() == 1 {
        return coverage == 1.0 && similarity(name, line) > 0.8;
    }
    similarity(name, line) >= 0.9
}
