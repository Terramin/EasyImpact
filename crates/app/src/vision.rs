//! Компьютерное зрение: OCR кадров игры встроенным движком Windows
//! (`Windows.Media.Ocr`) напрямую через WinRT - без внешних процессов.
//! Движок создаётся один раз и переиспользуется на все кадры.
//!
//! Кадры RTMP-потока вытаскивает ffmpeg, если он установлен.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use image::RgbaImage;
use windows::{
    core::HSTRING,
    Graphics::Imaging::{BitmapDecoder, BitmapPixelFormat, SoftwareBitmap},
    Media::Ocr::OcrEngine,
    Storage::{FileAccessMode, StorageFile},
    Storage::Streams::DataWriter,
    Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED},
};

#[derive(Clone, Debug)]
pub struct OcrLine {
    pub text: String,
    /// Левый край строки на кадре (для проверки, что штамп справа от строки).
    pub x: f64,
    /// Вертикальная позиция строки на кадре (для сопоставления строк списка).
    pub y: f64,
    /// Высота строки текста: по ней масштабируется область медали слева.
    pub h: f64,
}

/// OCR-движок Windows, созданный один раз на поток и переиспользуемый.
/// `OcrEngine` не потокобезопасен: каждый рабочий поток создаёт свой.
pub struct Ocr {
    engine: OcrEngine,
}

impl Ocr {
    pub fn new() -> Result<Self> {
        init_winrt();
        let engine = OcrEngine::TryCreateFromUserProfileLanguages().or_else(|_| {
            // Если язык профиля не поддерживается OCR, берём первый доступный.
            let languages = OcrEngine::AvailableRecognizerLanguages()?;
            let first = languages.GetAt(0)?;
            OcrEngine::TryCreateFromLanguage(&first)
        })?;
        Ok(Self { engine })
    }

    /// Языки, доступные движку OCR (BCP-47, например "ru-RU").
    pub fn available_languages() -> Result<Vec<String>> {
        init_winrt();
        let languages = OcrEngine::AvailableRecognizerLanguages()?;
        let mut out = Vec::new();
        for index in 0..languages.Size()? {
            let language = languages.GetAt(index)?;
            out.push(language.LanguageTag()?.to_string_lossy());
        }
        Ok(out)
    }

    /// Распознать текст на изображении из памяти (кадры захвата не пишутся на диск).
    pub fn recognize_image(&self, image: &RgbaImage) -> Result<Vec<OcrLine>> {
        let (width, height) = image.dimensions();
        if width == 0 || height == 0 {
            bail!("пустой кадр");
        }
        // Windows OCR ждёт BGRA8; кадр захвата - RGBA8.
        let mut bgra = Vec::with_capacity((width * height * 4) as usize);
        for pixel in image.pixels() {
            bgra.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
        let writer = DataWriter::new().context("DataWriter")?;
        writer.WriteBytes(&bgra).context("запись пикселей кадра")?;
        let buffer = writer.DetachBuffer().context("буфер кадра")?;
        let bitmap =
            SoftwareBitmap::CreateCopyFromBuffer(&buffer, BitmapPixelFormat::Bgra8, width as i32, height as i32)
                .context("SoftwareBitmap из кадра")?;
        self.recognize_bitmap(&bitmap)
    }

    /// Распознать текст на изображении из файла (скриншоты для тестов и скана папки).
    pub fn recognize_file(&self, path: &Path) -> Result<Vec<OcrLine>> {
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
        let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(path.as_os_str()))
            .context("StorageFile")?
            .join()
            .context("открытие файла кадра")?;
        let stream = file
            .OpenAsync(FileAccessMode::Read)
            .context("поток файла кадра")?
            .join()
            .context("чтение файла кадра")?;
        let decoder = BitmapDecoder::CreateAsync(&stream)
            .context("декодер изображения")?
            .join()
            .context("декодирование изображения")?;
        let bitmap = decoder
            .GetSoftwareBitmapAsync()
            .context("растровое изображение")?
            .join()
            .context("получение SoftwareBitmap")?;
        self.recognize_bitmap(&bitmap)
    }

    fn recognize_bitmap(&self, bitmap: &SoftwareBitmap) -> Result<Vec<OcrLine>> {
        // Движок принимает Bgra8/Gray8; при другом формате конвертируем.
        let format = bitmap.BitmapPixelFormat().context("формат кадра")?;
        let bitmap = if format == BitmapPixelFormat::Bgra8 {
            bitmap.clone()
        } else {
            SoftwareBitmap::Convert(bitmap, BitmapPixelFormat::Bgra8).context("конвертация кадра")?
        };
        let result = self
            .engine
            .RecognizeAsync(&bitmap)
            .context("OCR")?
            .join()
            .context("распознавание текста")?;

        let raw_lines = result.Lines().context("строки OCR")?;
        let mut lines = Vec::with_capacity(raw_lines.Size().unwrap_or(0) as usize);
        for index in 0..raw_lines.Size().unwrap_or(0) {
            let Ok(line) = raw_lines.GetAt(index) else {
                continue;
            };
            let text = line.Text().map(|t| t.to_string_lossy()).unwrap_or_default();
            let mut x = f64::MAX;
            let mut y = f64::MAX;
            let mut bottom = f64::MIN;
            if let Ok(words) = line.Words() {
                for wi in 0..words.Size().unwrap_or(0) {
                    let Ok(word) = words.GetAt(wi) else {
                        continue;
                    };
                    if let Ok(rect) = word.BoundingRect() {
                        x = x.min(rect.X as f64);
                        y = y.min(rect.Y as f64);
                        bottom = bottom.max((rect.Y + rect.Height) as f64);
                    }
                }
            }
            lines.push(OcrLine {
                text,
                x: if x == f64::MAX { 0.0 } else { x },
                y: if y == f64::MAX { 0.0 } else { y },
                h: if y == f64::MAX { 0.0 } else { bottom - y },
            });
        }
        Ok(lines)
    }
}

/// WinRT в потоке должен быть инициализирован; повторный вызов безопасен,
/// а ошибка «другой режим апартамента» не мешает работе WinRT.
fn init_winrt() {
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }
}

/// Запустить ffmpeg, который сохраняет кадры RTMP-потока в каталог (1 кадр / 3 с).
#[allow(dead_code)]
pub fn spawn_rtmp_frames(url: &str, dir: &Path) -> Result<std::process::Child> {
    use std::process::{Command, Stdio};
    if Command::new("ffmpeg").arg("-version").output().is_err() {
        bail!("ffmpeg не найден: установите ffmpeg для захвата RTMP");
    }
    std::fs::create_dir_all(dir)?;
    for entry in std::fs::read_dir(dir)?.flatten() {
        let _ = std::fs::remove_file(entry.path());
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
    let mut frames: Vec<PathBuf> = std::fs::read_dir(dir)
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

// ── Сравнение кадров ─────────────────────────────────────────────────────────

const SIG_W: u32 = 40;
const SIG_H: u32 = 24;

/// Подпись кадра: сетка средних яркостей. Дешёвая проверка «экран изменился?»,
/// чтобы не гонять OCR на статичном кадре по 10 раз в секунду.
pub fn frame_signature(image: &RgbaImage) -> Vec<u8> {
    let (iw, ih) = image.dimensions();
    if iw == 0 || ih == 0 {
        return Vec::new();
    }
    let mut sig = vec![0u8; (SIG_W * SIG_H) as usize];
    for gy in 0..SIG_H {
        let y0 = gy * ih / SIG_H;
        let y1 = ((gy + 1) * ih / SIG_H).max(y0 + 1);
        for gx in 0..SIG_W {
            let x0 = gx * iw / SIG_W;
            let x1 = ((gx + 1) * iw / SIG_W).max(x0 + 1);
            let step_x = ((x1 - x0) / 8).max(1);
            let step_y = ((y1 - y0) / 8).max(1);
            let mut sum = 0u64;
            let mut count = 0u64;
            let mut y = y0;
            while y < y1 {
                let mut x = x0;
                while x < x1 {
                    let p = image.get_pixel(x, y);
                    sum += (p[0] as u64 + p[1] as u64 + p[2] as u64) / 3;
                    count += 1;
                    x += step_x;
                }
                y += step_y;
            }
            if count > 0 {
                sig[(gy * SIG_W + gx) as usize] = (sum / count) as u8;
            }
        }
    }
    sig
}

/// Кадр заметно отличается от подписи предыдущего. Порог намеренно чуткий:
/// лучше лишний раз прогнать OCR, чем пропустить новое достижение.
pub fn frames_differ(previous: &[u8], current: &[u8]) -> bool {
    if previous.len() != current.len() || current.is_empty() {
        return true;
    }
    let mut total = 0u64;
    let mut strong = 0u32;
    for (a, b) in previous.iter().zip(current) {
        let diff = a.abs_diff(*b);
        total += diff as u64;
        if diff > 24 {
            strong += 1;
        }
    }
    let mean = total as f64 / current.len() as f64;
    // Любая контрастная перемена (штамп, всплывашка, новая строка) или общий
    // сдвиг картинки (прокрутка) - повод прогнать OCR. Мелкая анимация фона
    // кадр «не меняет».
    mean > 2.0 || strong >= 1
}

// ── Звёзды на медали достижения ────────────────────────────────────────────

/// Сколько ярких звёзд на медали слева от строки названия.
///
/// Медаль достижения: золотые лавры, внутри ромба - белые звёзды. У
/// выполненных достижений звёзды яркие (по одной на пройденный этап), у
/// невыполненных - тусклые. Лавры и блёстки отсекаются порогом яркости
/// и площадью компоненты.
///
/// `pitch` - шаг строк списка достижений в пикселях: по нему масштабируется
/// область медали (интерфейс игры растёт вместе с разрешением кадра).
pub fn bright_stars(image: &RgbaImage, x: f64, y: f64, pitch: f64) -> u32 {
    if pitch < 20.0 {
        return 0;
    }
    // Область медали относительно левого верхнего угла строки названия.
    let (iw, ih) = image.dimensions();
    let x0 = ((x - 1.0 * pitch).max(0.0) as u32).min(iw);
    let x1 = ((x - 0.05 * pitch).max(0.0) as u32).min(iw);
    let y0 = ((y - 0.3 * pitch).max(0.0) as u32).min(ih);
    let y1 = ((y + 0.55 * pitch).max(0.0) as u32).min(ih);
    if x1 <= x0 || y1 <= y0 {
        return 0;
    }

    let w = (x1 - x0) as usize;
    let ht = (y1 - y0) as usize;
    // Маска очень ярких (белых) пикселей: звёзды почти белые, лавры золотые.
    let mut mask = vec![false; w * ht];
    for yy in 0..ht {
        for xx in 0..w {
            let p = image.get_pixel(x0 + xx as u32, y0 + yy as u32);
            mask[yy * w + xx] = p[0].min(p[1]).min(p[2]) > 210;
        }
    }

    // Размер звезды растёт с разрешением кадра (квадратично от шага строк).
    let min_area = (pitch * pitch * 0.001) as usize;
    let max_area = (pitch * pitch * 0.12) as usize;

    let mut visited = vec![false; w * ht];
    let mut stack: Vec<usize> = Vec::new();
    let mut count = 0;
    for start in 0..mask.len() {
        if !mask[start] || visited[start] {
            continue;
        }
        visited[start] = true;
        stack.push(start);
        let mut area = 0usize;
        let (mut min_x, mut max_x, mut min_y, mut max_y) = (usize::MAX, 0, usize::MAX, 0);
        while let Some(index) = stack.pop() {
            area += 1;
            let cx = index % w;
            let cy = index / w;
            min_x = min_x.min(cx);
            max_x = max_x.max(cx);
            min_y = min_y.min(cy);
            max_y = max_y.max(cy);
            // 8-соседство: тонкие лучи звезды не распадаются на куски.
            for dy in -1i32..=1 {
                for dx in -1i32..=1 {
                    if dx == 0 && dy == 0 {
                        continue;
                    }
                    let nx = cx as i32 + dx;
                    let ny = cy as i32 + dy;
                    if nx < 0 || ny < 0 || nx >= w as i32 || ny >= ht as i32 {
                        continue;
                    }
                    let next = ny as usize * w + nx as usize;
                    if mask[next] && !visited[next] {
                        visited[next] = true;
                        stack.push(next);
                    }
                }
            }
        }
        let bw = (max_x - min_x + 1) as f64;
        let bh = (max_y - min_y + 1) as f64;
        let aspect = bw / bh;
        let filled = area as f64 / (bw * bh);
        // Компонента, касающаяся границы области, - это рамка медали или
        // обрезанное свечение, а не звезда внутри ромба.
        let on_border = min_x == 0 || min_y == 0 || max_x == w - 1 || max_y == ht - 1;
        // Звезда - компактная клякса; свечение снизу - рыхлое и огромное,
        // блёстки - мелкие.
        if !on_border
            && area >= min_area
            && area <= max_area
            && (0.45..=2.2).contains(&aspect)
            && filled > 0.2
        {
            count += 1;
        }
    }
    count.min(6)
}

// ── Сопоставление текста ────────────────────────────────────────────────────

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

/// Римские цифры в названиях этапов (I/II/III/...): главный различитель
/// соседних достижений одной серии.
fn is_roman_numeral(word: &str) -> bool {
    matches!(
        word,
        "i" | "ii"
            | "iii"
            | "iv"
            | "v"
            | "vi"
            | "vii"
            | "viii"
            | "ix"
            | "x"
            | "xi"
            | "xii"
            | "xiii"
            | "xiv"
            | "xv"
    )
}

/// Оценка совпадения названия достижения со строкой OCR (0..1).
/// `None` - строка не является этим названием.
pub fn match_score(name: &str, line: &str) -> Option<f64> {
    if name.is_empty() || line.is_empty() {
        return None;
    }
    let name_words: Vec<&str> = name.split(' ').collect();
    let line_words: Vec<&str> = line.split(' ').collect();
    if name_words.is_empty() || line_words.is_empty() {
        return None;
    }
    // Слишком длинная строка - это описание, а не название.
    if line_words.len() > name_words.len() + 4 {
        return None;
    }
    if line == name {
        return Some(1.0);
    }

    fn word_hit(word: &str, pool: &[&str]) -> bool {
        pool.iter().any(|candidate| {
            *candidate == word || (word.len() >= 4 && similarity(word, candidate) > 0.82)
        })
    }

    // Номера этапов (I/II/III, 1/9) должны совпадать точно: иначе строка
    // «Маниту укажут путь домой III» засчитает ещё I и II.
    for word in &name_words {
        let numbered = is_roman_numeral(word) || word.chars().any(|c| c.is_ascii_digit());
        if numbered && !line_words.contains(word) {
            return None;
        }
    }

    let coverage = name_words
        .iter()
        .filter(|w| word_hit(w, &line_words))
        .count() as f64
        / name_words.len() as f64;
    let sim = similarity(name, line);

    let close = if name_words.len() >= 2 {
        coverage >= 0.8
    } else {
        coverage == 1.0 && sim > 0.75
    };
    if !close && sim < 0.86 {
        return None;
    }
    // Похожесть, но с бонусом за полное покрытие слов названия.
    Some(sim.max(coverage * 0.9))
}

/// Строка OCR достаточно близка к названию достижения.
pub fn text_matches(name: &str, line: &str) -> bool {
    match_score(name, line).is_some()
}
