//! Достижения: данные, прогресс, фильтры, карточка достижения и распознавание
//! по кадрам игры.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

use crossbeam_channel::{Receiver, Sender};
use serde::Deserialize;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::{
    cache, capture, hoyolab, vision, AchievementCategory, AchievementItem, AchievementStageItem,
    AchievementsApi, AppWindow, RecIndicator,
};

/// База достижений вшита в бинарник; рядом с приложением можно положить
/// более свежий `achievements.json` в офлайн-каталог.
const EMBEDDED_DATA: &str = include_str!("../assets/achievements.json");

#[derive(Deserialize)]
struct RawData {
    categories: Vec<RawCategory>,
    achievements: Vec<RawAchievement>,
}

#[derive(Deserialize)]
struct RawCategory {
    id: i64,
    name_en: String,
    name_ru: String,
}

#[derive(Deserialize)]
struct RawAchievement {
    id: i64,
    category_id: i64,
    name_en: String,
    name_ru: String,
    stages: Vec<RawStage>,
}

#[derive(Deserialize)]
struct RawStage {
    id: i64,
    desc_en: String,
    desc_ru: String,
    primo: i64,
    tier: i64,
}

fn load_data() -> RawData {
    let timing = std::env::var_os("EASYIMPACT_TIMING").is_some();
    let t0 = std::time::Instant::now();
    let cache_path = hoyolab::cache_dir().join("achievements.bin");
    const MAGIC: &[u8; 8] = b"EIPA\0\0\x01\0";

    // Рядом с приложением может лежать более свежий achievements.json.
    let offline = hoyolab::offline_dir()
        .map(|dir| dir.join("achievements.json"))
        .filter(|path| path.is_file());

    let data = if let Some(path) = offline {
        if let Ok(bytes) = fs::read(&path) {
            if let Some(stamp) = cache::Stamp::for_file(&path) {
                if let Some(data) = cache::load(&cache_path, MAGIC, stamp, read_data) {
                    if timing {
                        eprintln!("[timing] achievements: binary cache hit, {:?}", t0.elapsed());
                    }
                    return data;
                }
            }
            match serde_json::from_slice::<RawData>(&bytes) {
                Ok(data) => {
                    if let Some(stamp) = cache::Stamp::for_file(&path) {
                        cache::save(&cache_path, MAGIC, stamp, |w| write_data(w, &data));
                    }
                    data
                }
                Err(_) => embedded_data(&cache_path),
            }
        } else {
            embedded_data(&cache_path)
        }
    } else {
        embedded_data(&cache_path)
    };
    if timing {
        eprintln!("[timing] achievements: parsed in {:?}", t0.elapsed());
    }
    data
}

fn embedded_data(cache_path: &Path) -> RawData {
    let stamp = cache::Stamp::for_bytes(cache::KIND_EMBEDDED, EMBEDDED_DATA.as_bytes());
    const MAGIC: &[u8; 8] = b"EIPA\0\0\x01\0";
    if let Some(data) = cache::load(cache_path, MAGIC, stamp, read_data) {
        return data;
    }
    let data = serde_json::from_str(EMBEDDED_DATA).expect("embedded achievements.json");
    cache::save(cache_path, MAGIC, stamp, |w| write_data(w, &data));
    data
}

fn read_data(r: &mut cache::Reader<'_>) -> Option<RawData> {
    let categories_len = r.u32()? as usize;
    let mut categories = Vec::with_capacity(categories_len);
    for _ in 0..categories_len {
        categories.push(RawCategory {
            id: r.i64()?,
            name_en: r.str()?,
            name_ru: r.str()?,
        });
    }
    let achievements_len = r.u32()? as usize;
    let mut achievements = Vec::with_capacity(achievements_len);
    for _ in 0..achievements_len {
        let id = r.i64()?;
        let category_id = r.i64()?;
        let name_en = r.str()?;
        let name_ru = r.str()?;
        let stages_len = r.u32()? as usize;
        let mut stages = Vec::with_capacity(stages_len);
        for _ in 0..stages_len {
            stages.push(RawStage {
                id: r.i64()?,
                desc_en: r.str()?,
                desc_ru: r.str()?,
                primo: r.i64()?,
                tier: r.i64()?,
            });
        }
        achievements.push(RawAchievement {
            id,
            category_id,
            name_en,
            name_ru,
            stages,
        });
    }
    Some(RawData {
        categories,
        achievements,
    })
}

fn write_data(w: &mut cache::Writer, data: &RawData) {
    w.u32(data.categories.len() as u32);
    for c in &data.categories {
        w.i64(c.id);
        w.str(&c.name_en);
        w.str(&c.name_ru);
    }
    w.u32(data.achievements.len() as u32);
    for a in &data.achievements {
        w.i64(a.id);
        w.i64(a.category_id);
        w.str(&a.name_en);
        w.str(&a.name_ru);
        w.u32(a.stages.len() as u32);
        for s in &a.stages {
            w.i64(s.id);
            w.str(&s.desc_en);
            w.str(&s.desc_ru);
            w.i64(s.primo);
            w.i64(s.tier);
        }
    }
}

/// Нормализованный текст достижения для поиска: название и описания этапов
/// на обоих языках, разделённые переводом строки (запрос не может «склеить»
/// конец одного поля с началом другого).
fn search_text(achievement: &RawAchievement) -> String {
    let mut text = String::new();
    let parts = [&achievement.name_ru, &achievement.name_en].into_iter().chain(
        achievement
            .stages
            .iter()
            .flat_map(|stage| [&stage.desc_ru, &stage.desc_en]),
    );
    for part in parts {
        let normalized = vision::normalize(part);
        if !normalized.is_empty() {
            text.push_str(&normalized);
            text.push('\n');
        }
    }
    text
}

// ── События фонового распознавания ──────────────────────────────────────────

enum CvEvent {
    Status(String),
    /// Номер обработанного кадра; total = 0, если кадров бесконечно (захват).
    Frame { index: u32, total: u32 },
    /// Реально выполненное достижение (базовый id). `stages` - сколько первых
    /// этапов пройдено по звёздам на медали; None - отметить следующий
    /// невыполненный этап (штамп без звёзд или всплывашка).
    Found { id: i64, stages: Option<u32> },
    Finished { cancelled: bool, frames: u32 },
}

// ── Разбор кадра (чистая логика, без UI) ────────────────────────────────────

/// Результат разбора одного кадра.
#[derive(Debug, Default, PartialEq)]
pub struct FrameScan {
    /// Кадр похож на экран достижений или на всплывашку о достижении.
    pub recognized: bool,
    /// На кадре есть «якоря» интерфейса достижений (шапка, категория,
    /// штамп или всплывашка), а не только похожие названия строк. Только
    /// по таким кадрам звёзды медали считаются прогрессом.
    pub anchored: bool,
    /// Базовые id достижений, которые реально выполнены на кадре.
    pub completed: Vec<i64>,
    /// Сколько названий достижений вообще нашлось в тексте кадра.
    pub matched: usize,
    /// Найденные строки списка (для подсчёта звёзд по картинке).
    pub rows: Vec<RowMatch>,
}

/// Сопоставленная строка списка достижений.
#[derive(Debug, Clone, PartialEq)]
pub struct RowMatch {
    pub id: i64,
    /// Позиция строки названия на кадре (область медали слева).
    pub x: f64,
    pub y: f64,
    pub h: f64,
    /// Выполнено по штампу «Выполнено» справа от строки.
    pub by_stamp: bool,
    /// Выполнено по всплывашке «Достижение достигнуто».
    pub by_toast: bool,
}

fn is_achievements_header(line: &str) -> bool {
    line == "достижения"
        || line == "achievements"
        || line.starts_with("достижения ")
        || line.starts_with("achievements ")
        || line.starts_with("достижений выполнено")
        || line.starts_with("achievements completed")
}

/// Всплывашка «Достижение достигнуто» / «Achievement unlocked».
fn is_toast(line: &str) -> bool {
    if line.chars().any(|c| c.is_ascii_digit()) {
        return false;
    }
    (line.contains("достижение")
        && (line.contains("достигнут") || line.contains("выполнен") || line.contains("получен")))
        || (line.contains("achievement")
            && (line.contains("unlocked")
                || line.contains("complete")
                || line.contains("earned")))
}

/// Штамп выполненного достижения справа от строки списка. OCR часто путает
/// одну букву, поэтому кроме точного начала слова сравниваем первое слово
/// нечётко: «Выполненo» с латинской «o» - всё ещё штамп.
fn is_completion_stamp(line: &str) -> bool {
    const STEMS: [&str; 7] = [
        "выполнено",
        "получено",
        "получить",
        "completed",
        "complete",
        "claimed",
        "claim",
    ];
    if STEMS.iter().any(|stem| line.starts_with(stem)) {
        return true;
    }
    let first = line.split(' ').next().unwrap_or("");
    // Нечётко сравниваем только с «состояниями»: «Получите...» из описания
    // слишком похоже на «получить», но штампом не является.
    const STATE_STEMS: [&str; 4] = ["выполнено", "получено", "completed", "claimed"];
    first.chars().count() >= 5
        && STATE_STEMS
            .iter()
            .any(|stem| vision::similarity(first, stem) >= 0.82)
}

/// Вертикальные позиции всплывашек «Достижение достигнуто».
/// Заголовок может распознаться одной строкой или двумя.
fn toast_positions(normalized: &[(String, f64, f64, f64)]) -> Vec<f64> {
    let mut positions: Vec<f64> = normalized
        .iter()
        .filter(|(n, ..)| is_toast(n))
        .map(|(_, _, y, _)| *y)
        .collect();

    let titles: Vec<(f64, f64)> = normalized
        .iter()
        .filter(|(n, ..)| {
            !n.chars().any(|c| c.is_ascii_digit())
                && (n == "достижение" || n == "achievement")
        })
        .map(|(_, _, y, h)| (*y, *h))
        .collect();
    let verbs: Vec<(f64, f64)> = normalized
        .iter()
        .filter(|(n, ..)| {
            n.contains("достигнуто") || n.contains("unlocked") || n.contains("получено достижение")
        })
        .map(|(_, _, y, h)| (*y, *h))
        .collect();
    for (title, title_h) in titles {
        // Порог между заголовком и глаголом масштабируется вместе с текстом.
        let tolerance = title_h.max(10.0);
        if verbs
            .iter()
            .any(|(verb, verb_h)| (verb - title).abs() <= tolerance.max(*verb_h) * 2.0)
        {
            positions.push(title);
        }
    }
    positions
}

/// Первые 4 символа слова - ключ предфильтра сопоставления названий.
fn word_prefix(word: &str) -> &str {
    match word.char_indices().nth(4) {
        Some((i, _)) => &word[..i],
        None => word,
    }
}

/// Последние 4 символа слова - второй ключ предфильтра: он ловит случай,
/// когда OCR испортил начало слова.
fn word_suffix(word: &str) -> &str {
    let skip = word.chars().count().saturating_sub(4);
    match word.char_indices().nth(skip) {
        Some((i, _)) => &word[i..],
        None => word,
    }
}

/// Масштаб интерфейса относительно 1080p: строка списка достижений там
/// высотой около 28 px, и пиксельные пороги растут вместе с ней.
fn ui_scale(line_height: f64) -> f64 {
    if line_height <= 0.0 {
        1.0
    } else {
        (line_height / 28.0).clamp(0.6, 3.0)
    }
}

/// Медианная высота непустых OCR-строк кадра.
fn median_line_height(lines: &[(String, f64, f64, f64)]) -> f64 {
    let mut heights: Vec<f64> = lines
        .iter()
        .map(|(_, _, _, h)| *h)
        .filter(|h| *h > 0.0)
        .collect();
    heights.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    heights.get(heights.len() / 2).copied().unwrap_or(0.0)
}

/// Разобрать строки OCR: проверить, что кадр - экран достижений, и собрать
/// только реально выполненные достижения: штамп «Выполнено» рядом со строкой
/// названия или всплывашка «Достижение достигнуто».
pub fn analyze_lines(
    lines: &[vision::OcrLine],
    names: &[(i64, String)],
    categories: &[String],
) -> FrameScan {
    let normalized: Vec<(String, f64, f64, f64)> = lines
        .iter()
        .map(|l| (vision::normalize(&l.text), l.x, l.y, l.h))
        .filter(|(n, ..)| !n.is_empty())
        .collect();

    let has_header = normalized.iter().any(|(n, ..)| is_achievements_header(n));
    let toasts = toast_positions(&normalized);
    let category_hits = categories
        .iter()
        .filter(|c| normalized.iter().any(|(n, ..)| vision::text_matches(c, n)))
        .count();

    // Все пары «название - строка» с оценкой совпадения. Полный перебор
    // 3200 названий на каждую строку слишком дорог для реального времени,
    // поэтому сначала индекс по словам: кандидатом становится название, у
    // которого есть слово с тем же началом (или концом), что у слова строки.
    let mut word_index: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut short_names: Vec<usize> = Vec::new();
    for (ni, (_, name)) in names.iter().enumerate() {
        let mut indexed = false;
        for word in name.split(' ') {
            let length = word.chars().count();
            if length >= 3 {
                word_index.entry(word_prefix(word)).or_default().push(ni);
                if length >= 5 {
                    word_index.entry(word_suffix(word)).or_default().push(ni);
                }
                indexed = true;
            }
        }
        if !indexed {
            short_names.push(ni);
        }
    }

    let mut pairs: Vec<(usize, i64, f64)> = Vec::new();
    for (index, (line, ..)) in normalized.iter().enumerate() {
        let mut candidates: Vec<usize> = short_names.clone();
        for word in line.split(' ') {
            let length = word.chars().count();
            if length >= 3 {
                if let Some(ids) = word_index.get(word_prefix(word)) {
                    candidates.extend_from_slice(ids);
                }
                if length >= 5 {
                    if let Some(ids) = word_index.get(word_suffix(word)) {
                        candidates.extend_from_slice(ids);
                    }
                }
            }
        }
        candidates.sort_unstable();
        candidates.dedup();
        for ni in candidates {
            let (id, name) = &names[ni];
            if let Some(score) = vision::match_score(name, line) {
                pairs.push((index, *id, score));
            }
        }
    }
    // В строке остаются только лучшие названия: строка «... III» не должна
    // отмечать ещё и достижения I и II из той же серии.
    let mut best_per_line = vec![0.0f64; normalized.len()];
    for (index, _, score) in &pairs {
        best_per_line[*index] = best_per_line[*index].max(*score);
    }
    pairs.retain(|(index, _, score)| *score >= best_per_line[*index] - 0.05);

    // Каждому достижению - одна, самая похожая строка.
    let mut best_by_id: HashMap<i64, (usize, f64)> = HashMap::new();
    for (index, id, score) in &pairs {
        let entry = best_by_id.entry(*id).or_insert((*index, *score));
        if *score > entry.1 {
            *entry = (*index, *score);
        }
    }
    // Одна строка списка - одно достижение. У достижений-тёзок из разных
    // категорий иначе обе отметки пришли бы с одной и той же медали.
    let mut best_by_line: HashMap<usize, (i64, f64)> = HashMap::new();
    for (id, (index, score)) in best_by_id {
        let entry = best_by_line.entry(index).or_insert((id, score));
        // При равной похожести - стабильный выбор по id.
        if score > entry.1 || (score == entry.1 && id < entry.0) {
            *entry = (id, score);
        }
    }
    let matches: Vec<(i64, usize)> = best_by_line
        .into_iter()
        .map(|(index, (id, _))| (id, index))
        .collect();
    let mut matched_ids: Vec<i64> = matches.iter().map(|(id, _)| *id).collect();
    matched_ids.sort_unstable();
    matched_ids.dedup();

    // Штампы «Выполнено»/«Получить» (обычно справа от строки списка).
    let stamps: Vec<(f64, f64)> = normalized
        .iter()
        .filter(|(n, ..)| is_completion_stamp(n))
        .map(|(_, x, y, _)| (*x, *y))
        .collect();

    // «Якоря» экрана достижений: шапка, категория, штамп или всплывашка.
    // Похожие названия строк сами по себе якорем не считаются - иначе звёзды
    // медали читались бы с чужого экрана, где просто встречаются те же слова.
    let anchored = has_header || !toasts.is_empty() || category_hits >= 1 || !stamps.is_empty();
    let mut recognized =
        has_header || !toasts.is_empty() || category_hits >= 2 || matched_ids.len() >= 2;

    let mut completed: Vec<i64> = Vec::new();
    let mut rows: Vec<RowMatch> = Vec::new();
    // Кадр может быть без шапки и категорий, но со штампом/всплывашкой рядом
    // с названием - этого достаточно, чтобы считать его экраном достижений.
    if !recognized && !matches.is_empty() && (!stamps.is_empty() || !toasts.is_empty()) {
        recognized = true;
    }
    if recognized {
        // Пороги расстояний масштабируются вместе с интерфейсом игры:
        // на 4K строка и штамп втрое дальше, чем на 1080p.
        let scale = ui_scale(median_line_height(&normalized));
        // Штамп привязывается к ближайшему по вертикали названию, каждый
        // штамп и каждое достижение - не больше одного раза.
        let mut links: Vec<(f64, i64, usize)> = Vec::new();
        for (id, index) in &matches {
            let (_, x, y, _) = &normalized[*index];
            for (si, (sx, sy)) in stamps.iter().enumerate() {
                let dy = (sy - y).abs();
                if dy <= 56.0 * scale && *sx > *x + 10.0 * scale {
                    links.push((dy, *id, si));
                }
            }
        }
        links.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let mut used_ids: HashSet<i64> = HashSet::new();
        let mut used_stamps: HashSet<usize> = HashSet::new();
        for (_, id, si) in links {
            if used_ids.contains(&id) || used_stamps.contains(&si) {
                continue;
            }
            used_ids.insert(id);
            used_stamps.insert(si);
            completed.push(id);
        }
        for (id, index) in &matches {
            let (line, x, y, h) = &normalized[*index];
            // Штамп мог слипнуться со строкой названия: «Мелодия прошлого Выполнено».
            let merged = line
                .split(' ')
                .any(|w| matches!(w, "выполнено" | "получено" | "completed" | "claimed"));
            if merged {
                completed.push(*id);
            }
            // Всплывашка «Достижение достигнуто» с названием рядом.
            let by_toast = toasts.iter().any(|ty| (ty - y).abs() <= 140.0 * scale);
            if by_toast {
                completed.push(*id);
            }
            rows.push(RowMatch {
                id: *id,
                x: *x,
                y: *y,
                h: *h,
                by_stamp: used_ids.contains(id) || merged,
                by_toast,
            });
        }
    }
    completed.sort_unstable();
    completed.dedup();

    FrameScan {
        recognized,
        anchored,
        completed,
        matched: matched_ids.len(),
        rows,
    }
}

// ── Прогресс по этапам (чистая логика) ─────────────────────────────────────

/// Отметить следующий невыполненный этап; если все выполнены - снять всё.
fn mark_next_stage(done: &mut HashSet<i64>, stages: &[i64]) {
    if stages.is_empty() {
        return;
    }
    if stages.iter().all(|s| done.contains(s)) {
        for stage in stages {
            done.remove(stage);
        }
    } else if let Some(next) = stages.iter().find(|s| !done.contains(s)) {
        done.insert(*next);
    }
}

/// Отметить следующий невыполненный этап, ничего не снимая (для CV).
fn mark_next_incomplete(done: &mut HashSet<i64>, stages: &[i64]) -> bool {
    if let Some(next) = stages.iter().find(|s| !done.contains(s)) {
        done.insert(*next);
        true
    } else {
        false
    }
}

/// Переключить один этап.
fn toggle_stage(done: &mut HashSet<i64>, stage: i64) {
    if !done.remove(&stage) {
        done.insert(stage);
    }
}

/// Обновить модель списка без сброса прокрутки: если набор строк тот же
/// (совпадают ключи), меняем только изменившиеся строки. Возвращает true,
/// если модель пришлось заменить целиком.
fn apply_model<T: Clone + PartialEq + 'static>(
    model: &mut ModelRc<T>,
    rows: Vec<T>,
    key: impl Fn(&T) -> i64,
) -> bool {
    let same_shape = match model.as_any().downcast_ref::<VecModel<T>>() {
        Some(vec) => {
            vec.row_count() == rows.len()
                && rows.iter().enumerate().all(|(index, row)| {
                    vec.row_data(index)
                        .map(|old| key(&old) == key(row))
                        .unwrap_or(false)
                })
        }
        None => false,
    };
    if same_shape {
        if let Some(vec) = model.as_any().downcast_ref::<VecModel<T>>() {
            for (index, row) in rows.into_iter().enumerate() {
                if vec.row_data(index).as_ref() != Some(&row) {
                    vec.set_row_data(index, row);
                }
            }
        }
        false
    } else {
        *model = ModelRc::new(VecModel::from(rows));
        true
    }
}

// ── Контроллер ──────────────────────────────────────────────────────────────

pub struct AchievementsController {
    ui: slint::Weak<AppWindow>,
    data: RawData,
    by_category: HashMap<i64, Vec<usize>>,
    /// base_id -> id этапов по порядку.
    base_stages: HashMap<i64, Vec<i64>>,
    /// Нормализованный поисковый текст каждого достижения (строится один раз).
    search_index: Vec<String>,
    done: HashSet<i64>,
    active_category: i64,
    search: String,
    /// Когда запрос перестанет меняться — отложенная пересборка списка.
    search_pending_at: Option<std::time::Instant>,
    filter_mode: i32,
    /// Открытая карточка достижения (базовый id).
    detail: Option<i64>,
    /// Модели списков: переиспользуем их, чтобы не сбрасывать прокрутку
    /// при отметке этапов.
    categories_model: ModelRc<AchievementCategory>,
    items_model: ModelRc<AchievementItem>,
    detail_model: ModelRc<AchievementStageItem>,
    cv_running: bool,
    cv_cancel: Arc<AtomicBool>,
    cv_rx: Option<Receiver<CvEvent>>,
    /// Найденные за текущий прогон CV достижения (базовые id, без повторов).
    cv_found: Vec<i64>,
    cv_frame: u32,
    cv_total: u32,
    /// Троттлинг пересборки UI от событий CV.
    last_cv_rebuild: Option<std::time::Instant>,
    cv_rebuild_pending: bool,
    last_cv_status: String,
    last_cv_progress: f32,
    rec_overlay: Option<RecIndicator>,
    rec_timer: Option<slint::Timer>,
}

/// Пауза перед пересборкой списка после ввода в поиск.
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(150);
/// Не чаще одной пересборки UI на поток распознанных кадров.
const CV_REBUILD_INTERVAL: Duration = Duration::from_millis(250);

impl AchievementsController {
    pub fn new(ui: slint::Weak<AppWindow>) -> Self {
        let data = load_data();
        let mut by_category: HashMap<i64, Vec<usize>> = HashMap::new();
        let mut base_stages: HashMap<i64, Vec<i64>> = HashMap::new();
        for (index, achievement) in data.achievements.iter().enumerate() {
            by_category
                .entry(achievement.category_id)
                .or_default()
                .push(index);
            base_stages.insert(
                achievement.id,
                achievement.stages.iter().map(|s| s.id).collect(),
            );
        }
        let active_category = data
            .categories
            .iter()
            .find(|c| by_category.contains_key(&c.id))
            .map(|c| c.id)
            .unwrap_or(0);
        let search_index: Vec<String> = data.achievements.iter().map(search_text).collect();

        let mut controller = Self {
            ui,
            data,
            by_category,
            base_stages,
            search_index,
            done: load_progress(),
            active_category,
            search: String::new(),
            search_pending_at: None,
            filter_mode: 0,
            detail: None,
            categories_model: ModelRc::default(),
            items_model: ModelRc::default(),
            detail_model: ModelRc::default(),
            cv_running: false,
            cv_cancel: Arc::new(AtomicBool::new(false)),
            cv_rx: None,
            cv_found: Vec::new(),
            cv_frame: 0,
            cv_total: 0,
            last_cv_rebuild: None,
            cv_rebuild_pending: false,
            last_cv_status: String::new(),
            last_cv_progress: -1.0,
            rec_overlay: None,
            rec_timer: None,
        };
        controller.rebuild_all();
        controller
    }

    fn ru(&self) -> bool {
        self.ui.upgrade().map(|ui| ui.get_ru()).unwrap_or(true)
    }

    fn tr(&self, ru_text: &str, en_text: &str) -> String {
        if self.ru() {
            ru_text.to_string()
        } else {
            en_text.to_string()
        }
    }

    fn rebuild_all(&mut self) {
        self.rebuild_summary();
        self.rebuild_categories();
        self.rebuild_items();
        if self.detail.is_some() {
            self.rebuild_detail();
        }
    }

    fn rebuild_summary(&mut self) {
        let total = self.data.achievements.len();
        let fully_done = self
            .data
            .achievements
            .iter()
            .filter(|a| a.stages.iter().all(|s| self.done.contains(&s.id)))
            .count();

        let stage_total: usize = self.data.achievements.iter().map(|a| a.stages.len()).sum();
        let stage_done = self
            .data
            .achievements
            .iter()
            .flat_map(|a| a.stages.iter())
            .filter(|s| self.done.contains(&s.id))
            .count();
        let primo: i64 = self
            .data
            .achievements
            .iter()
            .flat_map(|a| a.stages.iter())
            .filter(|s| self.done.contains(&s.id))
            .map(|s| s.primo)
            .sum();
        let overall = if stage_total > 0 {
            stage_done as f32 / stage_total as f32
        } else {
            0.0
        };

        let text = if self.ru() {
            format!("{fully_done} / {total} · {primo} прим.")
        } else {
            format!("{fully_done} / {total} · {primo} primogems")
        };
        if let Some(ui) = self.ui.upgrade() {
            let api = ui.global::<AchievementsApi>();
            api.set_summary(SharedString::from(text));
            api.set_overall_progress(overall);
        }
    }

    fn rebuild_categories(&mut self) {
        let ru = self.ru();
        let categories: Vec<AchievementCategory> = self
            .data
            .categories
            .iter()
            .filter_map(|category| {
                let indices = self.by_category.get(&category.id)?;
                let total = indices.len();
                if total == 0 {
                    return None;
                }
                let done = indices
                    .iter()
                    .filter(|i| {
                        let a = &self.data.achievements[**i];
                        a.stages.iter().all(|s| self.done.contains(&s.id))
                    })
                    .count();
                // Процент — по этапам, чтобы полоса совпадала с общим прогрессом.
                let stage_total: usize = indices
                    .iter()
                    .map(|i| self.data.achievements[*i].stages.len())
                    .sum();
                let stage_done: usize = indices
                    .iter()
                    .map(|i| {
                        self.data.achievements[*i]
                            .stages
                            .iter()
                            .filter(|s| self.done.contains(&s.id))
                            .count()
                    })
                    .sum();
                Some(AchievementCategory {
                    id: category.id as i32,
                    name: SharedString::from(if ru {
                        category.name_ru.clone()
                    } else {
                        category.name_en.clone()
                    }),
                    done: done as i32,
                    total: total as i32,
                    percent: if stage_total > 0 {
                        stage_done as f32 / stage_total as f32
                    } else {
                        0.0
                    },
                })
            })
            .collect();

        if let Some(ui) = self.ui.upgrade() {
            let replaced =
                apply_model(&mut self.categories_model, categories, |category| {
                    category.id as i64
                });
            if replaced {
                ui.global::<AchievementsApi>()
                    .set_categories(self.categories_model.clone());
            }
        }
    }

    fn category_name(&self, id: i64, ru: bool) -> String {
        self.data
            .categories
            .iter()
            .find(|c| c.id == id)
            .map(|c| {
                if ru {
                    c.name_ru.clone()
                } else {
                    c.name_en.clone()
                }
            })
            .unwrap_or_default()
    }

    fn rebuild_items(&mut self) {
        self.search_pending_at = None;
        let ru = self.ru();
        let needle = vision::normalize(&self.search);
        let searching = !needle.is_empty();
        let mut items = Vec::new();

        // При поиске смотрим все категории, иначе - только активную.
        let indices: Vec<usize> = if searching {
            (0..self.data.achievements.len()).collect()
        } else {
            self.by_category
                .get(&self.active_category)
                .cloned()
                .unwrap_or_default()
        };

        for index in indices {
            let achievement = &self.data.achievements[index];
            let name = if ru {
                &achievement.name_ru
            } else {
                &achievement.name_en
            };

            if searching && !self.search_index[index].contains(&needle) {
                continue;
            }

            let done_count = achievement
                .stages
                .iter()
                .filter(|s| self.done.contains(&s.id))
                .count();
            let all_done = done_count == achievement.stages.len();
            let partial = done_count > 0 && !all_done;

            if (self.filter_mode == 1 && all_done) || (self.filter_mode == 2 && !all_done) {
                continue;
            }

            let next = achievement
                .stages
                .iter()
                .find(|s| !self.done.contains(&s.id))
                .or_else(|| achievement.stages.last());
            let (description, primo, _tier) = match next {
                Some(stage) => (
                    if ru {
                        stage.desc_ru.clone()
                    } else {
                        stage.desc_en.clone()
                    },
                    stage.primo,
                    stage.tier,
                ),
                None => (String::new(), 0, 0),
            };

            items.push(AchievementItem {
                id: achievement.id as i32,
                name: SharedString::from(name),
                description: SharedString::from(description),
                primo: SharedString::from(primo.to_string()),
                stages_total: achievement.stages.len() as i32,
                stages_done: done_count as i32,
                progress: if achievement.stages.len() > 1 {
                    SharedString::from(format!("{done_count}/{}", achievement.stages.len()))
                } else {
                    SharedString::default()
                },
                done: all_done,
                partial,
                category: SharedString::from(self.category_name(achievement.category_id, ru)),
            });
        }

        let category_name = if searching {
            format!(
                "{} · {}",
                if ru { "Результаты поиска" } else { "Search results" },
                items.len()
            )
        } else {
            self.category_name(self.active_category, ru)
        };

        if let Some(ui) = self.ui.upgrade() {
            let api = ui.global::<AchievementsApi>();
            if apply_model(&mut self.items_model, items, |item| item.id as i64) {
                api.set_items(self.items_model.clone());
            }
            api.set_category_name(SharedString::from(category_name));
            api.set_active_category(self.active_category as i32);
            api.set_searching(searching);
            // Фильтр мог быть переключён и из Rust — чипы всегда показывают актуальный режим.
            api.set_filter_mode(self.filter_mode);
        }
    }

    fn rebuild_detail(&mut self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let api = ui.global::<AchievementsApi>();
        let Some(base) = self.detail else {
            api.set_detail_open(false);
            if apply_model(&mut self.detail_model, Vec::new(), |stage| stage.id as i64) {
                api.set_detail_stages(self.detail_model.clone());
            }
            return;
        };
        let Some(achievement) = self.data.achievements.iter().find(|a| a.id == base) else {
            api.set_detail_open(false);
            return;
        };
        let ru = ui.get_ru();

        let done_count = achievement
            .stages
            .iter()
            .filter(|s| self.done.contains(&s.id))
            .count();
        let total = achievement.stages.len();
        let total_primo: i64 = achievement.stages.iter().map(|s| s.primo).sum();
        let got_primo: i64 = achievement
            .stages
            .iter()
            .filter(|s| self.done.contains(&s.id))
            .map(|s| s.primo)
            .sum();

        let summary = if ru {
            format!("{done_count} из {total} этапов · {got_primo} из {total_primo} примогемов")
        } else {
            format!("{done_count} of {total} stages · {got_primo} of {total_primo} primogems")
        };

        let stages: Vec<AchievementStageItem> = achievement
            .stages
            .iter()
            .map(|s| AchievementStageItem {
                id: s.id as i32,
                desc: SharedString::from(if ru { &s.desc_ru } else { &s.desc_en }),
                primo: s.primo as i32,
                tier: s.tier as i32,
                done: self.done.contains(&s.id),
            })
            .collect();

        api.set_detail_open(true);
        api.set_detail_name(SharedString::from(if ru {
            &achievement.name_ru
        } else {
            &achievement.name_en
        }));
        api.set_detail_category(SharedString::from(self.category_name(achievement.category_id, ru)));
        api.set_detail_summary(SharedString::from(summary));
        api.set_detail_progress(if total > 0 {
            done_count as f32 / total as f32
        } else {
            0.0
        });
        if apply_model(&mut self.detail_model, stages, |stage| stage.id as i64) {
            api.set_detail_stages(self.detail_model.clone());
        }
    }

    // ── Действия UI ────────────────────────────────────────────────────

    pub fn select_category(&mut self, id: i32) {
        self.active_category = id as i64;
        self.rebuild_items();
    }

    /// Отмечает следующий этап; если все этапы собраны - снимает отметки.
    pub fn toggle_done(&mut self, id: i32) {
        let Some(stages) = self.base_stages.get(&(id as i64)).cloned() else {
            return;
        };
        mark_next_stage(&mut self.done, &stages);
        save_progress(&self.done);
        self.rebuild_all();
    }

    pub fn search(&mut self, text: String) {
        // Список пересобирается не на каждую букву, а после паузы в наборе.
        self.search = text;
        self.search_pending_at = Some(std::time::Instant::now());
    }

    /// Вставить текст из буфера обмена в поиск (Ctrl+V и кнопка «Вставить»).
    /// Встроенный шорткат вставки в TextInput на Windows не срабатывает,
    /// поэтому читаем буфер сами.
    pub fn paste_search(&mut self) {
        // Буфер обмена может быть на миг занят другим процессом - пробуем несколько раз.
        let mut text = None;
        for _ in 0..5 {
            if let Ok(mut clipboard) = arboard::Clipboard::new() {
                if let Ok(value) = clipboard.get_text() {
                    text = Some(value);
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let Some(text) = text else { return };
        // Поиск однострочный: переводы строк заменяем пробелами.
        let text: String = text
            .chars()
            .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
            .collect();
        let text = text.trim().to_string();
        if text.is_empty() {
            return;
        }
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<AchievementsApi>()
                .set_search_text(SharedString::from(&text));
        }
        self.search(text);
    }

    /// Применить отложенный поиск, если пауза уже выдержана.
    fn flush_search(&mut self) {
        if let Some(at) = self.search_pending_at {
            if at.elapsed() >= SEARCH_DEBOUNCE {
                self.rebuild_items();
            }
        }
    }

    pub fn set_filter(&mut self, mode: i32) {
        self.filter_mode = mode;
        self.rebuild_items();
    }

    pub fn toggle_language(&mut self) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_ru(!ui.get_ru());
        }
        self.rebuild_all();
    }

    /// Применить язык из настроек (без переключения).
    pub fn set_language(&mut self, ru: bool) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_ru(ru);
        }
        self.rebuild_all();
    }

    /// Перечитать прогресс после входа или смены профиля.
    pub fn reload_account_data(&mut self) {
        self.done = load_progress();
        self.detail = None;
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<AchievementsApi>().set_detail_open(false);
        }
        self.rebuild_all();
    }

    // ── Карточка достижения ────────────────────────────────────────────

    pub fn open_detail(&mut self, id: i32) {
        self.detail = Some(id as i64);
        self.rebuild_detail();
    }

    pub fn close_detail(&mut self) {
        self.detail = None;
        self.rebuild_detail();
    }

    pub fn toggle_stage(&mut self, stage_id: i32) {
        toggle_stage(&mut self.done, stage_id as i64);
        save_progress(&self.done);
        self.rebuild_all();
    }

    // ── Распознавание ───────────────────────────────────────────────────

    pub fn toggle_cv_panel(&mut self) {
        if let Some(ui) = self.ui.upgrade() {
            let api = ui.global::<AchievementsApi>();
            api.set_cv_open(!api.get_cv_open());
        }
    }

    fn begin_cv(&mut self) -> Option<(Sender<CvEvent>, Receiver<CvEvent>, Arc<AtomicBool>)> {
        if self.cv_running {
            return None;
        }
        let (tx, rx) = crossbeam_channel::unbounded();
        let cancel = Arc::new(AtomicBool::new(false));
        self.cv_cancel = cancel.clone();
        self.cv_found.clear();
        self.cv_frame = 0;
        self.cv_total = 0;
        self.last_cv_status.clear();
        self.last_cv_progress = -1.0;
        self.cv_rebuild_pending = false;
        self.cv_running = true;
        self.set_cv_running(true);
        self.set_cv_progress(0.0);
        Some((tx, rx, cancel))
    }

    /// Захват экрана (kind = 0) или окна игры (kind = 1) с индикатором REC.
    pub fn start_capture(&mut self, kind: i32) {
        let Some((tx, rx, cancel)) = self.begin_cv() else {
            return;
        };
        let names = self.matching_names();
        let categories = self.category_names();
        let ru = self.ru();
        self.cv_rx = Some(rx);
        self.set_cv_status(&self.tr(
            if kind == 0 {
                "Захват экрана…"
            } else {
                "Захват окна игры…"
            },
            if kind == 0 {
                "Capturing screen…"
            } else {
                "Capturing game window…"
            },
        ));
        self.show_rec_overlay();

        thread::spawn(move || capture_worker(kind, names, categories, ru, tx, cancel));
    }

    /// Прогон CV по готовым скриншотам из `data/cv-samples/achievements`.
    pub fn scan_folder(&mut self) {
        if self.cv_running {
            return;
        }
        let Some(dir) = samples_dir() else {
            self.set_cv_status(&self.tr(
                "Папка data/cv-samples/achievements не найдена",
                "Folder data/cv-samples/achievements not found",
            ));
            return;
        };
        let frames = list_frames(&dir);
        if frames.is_empty() {
            self.set_cv_status(&self.tr(
                "В папке нет изображений для сканирования",
                "No images to scan in the folder",
            ));
            return;
        }
        let Some((tx, rx, cancel)) = self.begin_cv() else {
            return;
        };
        let names = self.matching_names();
        let categories = self.category_names();
        let ru = self.ru();
        self.cv_rx = Some(rx);
        self.set_cv_status(&self.tr(
            &format!("Сканируем {} кадров…", frames.len()),
            &format!("Scanning {} frames…", frames.len()),
        ));

        thread::spawn(move || folder_worker(frames, names, categories, ru, tx, cancel));
    }

    pub fn stop_cv(&mut self) {
        self.cv_cancel.store(true, Ordering::SeqCst);
        self.set_cv_status(&self.tr("Останавливаем…", "Stopping…"));
    }

    /// Названия достижений на обоих языках (в кадре может быть любой).
    fn matching_names(&self) -> Vec<(i64, String)> {
        let mut names = Vec::new();
        let mut seen: HashSet<(i64, String)> = HashSet::new();
        for achievement in &self.data.achievements {
            for name in [&achievement.name_ru, &achievement.name_en] {
                let normalized = vision::normalize(name);
                if !normalized.is_empty() && seen.insert((achievement.id, normalized.clone())) {
                    names.push((achievement.id, normalized));
                }
            }
        }
        names
    }

    /// Названия категорий на обоих языках - для проверки, что кадр вообще
    /// похож на экран достижений.
    fn category_names(&self) -> Vec<String> {
        self.data
            .categories
            .iter()
            .flat_map(|c| [c.name_ru.as_str(), c.name_en.as_str()])
            .map(vision::normalize)
            .filter(|n| !n.is_empty())
            .collect()
    }

    fn show_rec_overlay(&mut self) {
        if self.rec_overlay.is_some() {
            return;
        }
        let Ok(indicator) = RecIndicator::new() else { return };
        let _ = indicator.show();
        let width = indicator.window().size().width as i32;
        let screen_width = xcap::Monitor::all()
            .ok()
            .and_then(|m| m.first().map(|mon| mon.width().unwrap_or(1920) as i32))
            .unwrap_or(1920);
        indicator
            .window()
            .set_position(slint::PhysicalPosition::new((screen_width - width) / 2, 24));

        // Кнопка остановки записи прямо в оверлее.
        let cancel = self.cv_cancel.clone();
        indicator.on_stop_clicked(move || {
            cancel.store(true, Ordering::SeqCst);
        });

        // Таймер длительности записи.
        let weak = indicator.as_weak();
        let started = std::time::Instant::now();
        let timer = slint::Timer::default();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(1),
            move || {
                if let Some(indicator) = weak.upgrade() {
                    let secs = started.elapsed().as_secs();
                    indicator.set_elapsed_text(SharedString::from(format!(
                        "{:02}:{:02}",
                        secs / 60,
                        secs % 60
                    )));
                }
            },
        );
        self.rec_timer = Some(timer);
        self.rec_overlay = Some(indicator);
    }

    fn hide_rec_overlay(&mut self) {
        self.rec_timer = None;
        if let Some(indicator) = self.rec_overlay.take() {
            let _ = indicator.hide();
        }
    }

    /// Забрать результаты фонового распознавания.
    pub fn poll(&mut self) {
        self.flush_search();

        let events: Vec<CvEvent> = self
            .cv_rx
            .as_ref()
            .map(|rx| rx.try_iter().collect())
            .unwrap_or_default();

        let mut found: Vec<(i64, Option<u32>)> = Vec::new();
        let mut frame_update = false;
        let mut finished: Option<(bool, u32)> = None;
        for event in events {
            match event {
                CvEvent::Status(text) => self.set_cv_status(&text),
                CvEvent::Frame { index, total } => {
                    self.cv_frame = index;
                    self.cv_total = total;
                    frame_update = true;
                }
                CvEvent::Found { id, stages } => found.push((id, stages)),
                CvEvent::Finished { cancelled, frames } => finished = Some((cancelled, frames)),
            }
        }

        let mut changed = false;
        for (base, stages) in found {
            if !self.cv_found.contains(&base) {
                self.cv_found.push(base);
            }
            if let Some(list) = self.base_stages.get(&base) {
                match stages {
                    // По звёздам известно, сколько этапов пройдено: отмечаем
                    // первые из них (повторный скан ничего не сдвигает).
                    Some(count) => {
                        for stage in list.iter().take(count as usize) {
                            if self.done.insert(*stage) {
                                changed = true;
                            }
                        }
                    }
                    // Точное число неизвестно - отмечаем следующий этап.
                    None => {
                        if mark_next_incomplete(&mut self.done, list) {
                            changed = true;
                        }
                    }
                }
            }
        }
        if changed {
            save_progress(&self.done);
            let due = self
                .last_cv_rebuild
                .map(|t| t.elapsed() >= CV_REBUILD_INTERVAL)
                .unwrap_or(true);
            if due {
                self.last_cv_rebuild = Some(std::time::Instant::now());
                self.cv_rebuild_pending = false;
                self.rebuild_all();
            } else {
                // Не пересобираем весь список на каждый распознанный кадр.
                self.cv_rebuild_pending = true;
            }
        }
        if self.cv_rebuild_pending
            && self
                .last_cv_rebuild
                .map(|t| t.elapsed() >= CV_REBUILD_INTERVAL)
                .unwrap_or(true)
        {
            self.cv_rebuild_pending = false;
            self.last_cv_rebuild = Some(std::time::Instant::now());
            self.rebuild_all();
        }

        if frame_update {
            self.set_cv_progress(if self.cv_total > 0 {
                self.cv_frame as f32 / self.cv_total as f32
            } else {
                0.0
            });
            self.set_cv_status(&self.frame_status());
        }

        if let Some((cancelled, frames)) = finished {
            let prefix = self.tr(
                if cancelled { "Остановлено" } else { "Готово" },
                if cancelled { "Stopped" } else { "Done" },
            );
            let mut text = self.tr(
                &format!(
                    "{prefix}: кадров {frames} · найдено {}",
                    self.cv_found.len()
                ),
                &format!(
                    "{prefix}: {frames} frames · found {}",
                    self.cv_found.len()
                ),
            );
            let names = self.found_names();
            if !names.is_empty() {
                let shown: Vec<String> = names.iter().take(6).cloned().collect();
                text.push_str(": ");
                text.push_str(&shown.join(", "));
                if names.len() > shown.len() {
                    text.push('…');
                }
            }
            self.set_cv_status(&text);
            self.cv_running = false;
            self.cv_rx = None;
            self.set_cv_running(false);
            self.set_cv_progress(0.0);
            self.hide_rec_overlay();
        }
    }

    fn frame_status(&self) -> String {
        if self.cv_total > 0 {
            self.tr(
                &format!(
                    "Кадр {} из {} · найдено {}",
                    self.cv_frame,
                    self.cv_total,
                    self.cv_found.len()
                ),
                &format!(
                    "Frame {} of {} · found {}",
                    self.cv_frame,
                    self.cv_total,
                    self.cv_found.len()
                ),
            )
        } else {
            self.tr(
                &format!("Кадр {} · найдено {}", self.cv_frame, self.cv_found.len()),
                &format!("Frame {} · found {}", self.cv_frame, self.cv_found.len()),
            )
        }
    }

    fn found_names(&self) -> Vec<String> {
        let ru = self.ru();
        self.cv_found
            .iter()
            .filter_map(|id| {
                self.data
                    .achievements
                    .iter()
                    .find(|a| a.id == *id)
                    .map(|a| if ru { a.name_ru.clone() } else { a.name_en.clone() })
            })
            .collect()
    }

    fn set_cv_status(&mut self, text: &str) {
        // Одинаковый статус не гоняем в UI повторно.
        if self.last_cv_status == text {
            return;
        }
        self.last_cv_status.clear();
        self.last_cv_status.push_str(text);
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<AchievementsApi>()
                .set_cv_status(SharedString::from(text));
        }
    }

    fn set_cv_running(&self, running: bool) {
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<AchievementsApi>().set_cv_running(running);
        }
    }

    fn set_cv_progress(&mut self, value: f32) {
        if (value - self.last_cv_progress).abs() < f32::EPSILON {
            return;
        }
        self.last_cv_progress = value;
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<AchievementsApi>().set_cv_progress(value);
        }
    }
}

// ── Фоновые задачи CV ──────────────────────────────────────────────────────

fn capture_worker(
    kind: i32,
    names: Vec<(i64, String)>,
    categories: Vec<String>,
    ru: bool,
    tx: Sender<CvEvent>,
    cancel: Arc<AtomicBool>,
) {
    let ocr = match vision::Ocr::new() {
        Ok(ocr) => ocr,
        Err(err) => {
            let _ = tx.send(CvEvent::Status(tr(
                ru,
                &format!("OCR недоступен: {err}"),
                &format!("OCR unavailable: {err}"),
            )));
            let _ = tx.send(CvEvent::Finished {
                cancelled: true,
                frames: 0,
            });
            return;
        }
    };
    let mut frames = 0u32;
    let mut state = ScanState::default();
    let mut previous: Vec<u8> = Vec::new();
    while !cancel.load(Ordering::SeqCst) {
        let captured = if kind == 0 {
            capture::capture_screen()
        } else {
            capture::capture_game_window()
        };
        match captured {
            Ok(frame) => {
                // Статичный экран не перераспознаём: OCR дороже сравнения подписей.
                let signature = vision::frame_signature(&frame.image);
                if vision::frames_differ(&previous, &signature) {
                    previous = signature;
                    frames += 1;
                    let _ = tx.send(CvEvent::Frame {
                        index: frames,
                        total: 0,
                    });
                    process_frame(
                        &ocr,
                        &frame.image,
                        &names,
                        &categories,
                        ru,
                        &tx,
                        &mut state,
                        &cancel,
                    );
                    if frames == 1 {
                        let _ = tx.send(CvEvent::Status(tr(
                            ru,
                            &format!("Захват: {}", frame.source),
                            &format!("Capture: {}", frame.source),
                        )));
                    }
                }
            }
            Err(err) => {
                let _ = tx.send(CvEvent::Status(tr(
                    ru,
                    &format!("Захват: {err}"),
                    &format!("Capture: {err}"),
                )));
            }
        }
        // Короткая пауза между кадрами с проверкой отмены: всплывашки
        // «Достижение достигнуто» живут пару секунд, их нельзя пропустить.
        for _ in 0..3 {
            if cancel.load(Ordering::SeqCst) {
                break;
            }
            thread::sleep(Duration::from_millis(40));
        }
    }
    let _ = tx.send(CvEvent::Finished {
        cancelled: true,
        frames,
    });
}

fn folder_worker(
    frames: Vec<PathBuf>,
    names: Vec<(i64, String)>,
    categories: Vec<String>,
    ru: bool,
    tx: Sender<CvEvent>,
    cancel: Arc<AtomicBool>,
) {
    let ocr = match vision::Ocr::new() {
        Ok(ocr) => ocr,
        Err(err) => {
            let _ = tx.send(CvEvent::Status(tr(
                ru,
                &format!("OCR недоступен: {err}"),
                &format!("OCR unavailable: {err}"),
            )));
            let _ = tx.send(CvEvent::Finished {
                cancelled: true,
                frames: 0,
            });
            return;
        }
    };
    let total = frames.len() as u32;
    let mut done = 0u32;
    let mut cancelled = false;
    let mut state = ScanState::default();

    for (index, path) in frames.iter().enumerate() {
        if cancel.load(Ordering::SeqCst) {
            cancelled = true;
            break;
        }
        let _ = tx.send(CvEvent::Frame {
            index: index as u32 + 1,
            total,
        });
        match ocr.recognize_file(path) {
            Ok(lines) => {
                let scan = analyze_lines(&lines, &names, &categories);
                if scan.recognized {
                    let image = image::open(path).ok().map(|img| img.to_rgba8());
                    emit_found(&scan, image.as_ref(), &tx, &mut state);
                } else {
                    let _ = tx.send(CvEvent::Status(tr(
                        ru,
                        &format!(
                            "Кадр {}/{}: экран достижений не распознан",
                            index + 1,
                            total
                        ),
                        &format!(
                            "Frame {}/{}: achievements screen not recognized",
                            index + 1,
                            total
                        ),
                    )));
                }
            }
            Err(err) => {
                if cancel.load(Ordering::SeqCst) {
                    cancelled = true;
                    break;
                }
                let _ = tx.send(CvEvent::Status(tr(
                    ru,
                    &format!("Кадр {}/{}: OCR ошибка: {err}", index + 1, total),
                    &format!("Frame {}/{}: OCR error: {err}", index + 1, total),
                )));
            }
        }
        done = index as u32 + 1;
    }

    let _ = tx.send(CvEvent::Finished {
        cancelled,
        frames: done,
    });
}

/// Состояние распознавания за сессию: что уже отмечено и что видно сейчас.
#[derive(Default)]
struct ScanState {
    /// Максимум звёзд (пройденных этапов), замеченный для достижения.
    stages: HashMap<i64, u32>,
    /// Достижения, отмеченные по штампу без распознанных звёзд.
    stamped: HashSet<i64>,
    /// Всплывашки, видимые в предыдущем кадре: этап отмечается на появление.
    toasts: HashSet<i64>,
}

/// Шаг строк списка достижений в пикселях: минимальное расстояние между
/// строками, если оно близко к оценке по высоте кадра (интерфейс игры
/// масштабируется с высотой), иначе - сама оценка.
fn row_pitch(rows: &[RowMatch], image_height: u32) -> f64 {
    let estimate = image_height as f64 * 0.116;
    let mut ys: Vec<f64> = rows.iter().map(|r| r.y).collect();
    ys.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let min_gap = ys
        .windows(2)
        .map(|w| w[1] - w[0])
        .filter(|g| *g > estimate * 0.5)
        .fold(f64::MAX, f64::min);
    if min_gap != f64::MAX && (min_gap - estimate).abs() < estimate * 0.4 {
        min_gap
    } else {
        estimate
    }
}

/// Разложить разобранный кадр по событиям: звёзды на медали дают число
/// пройденных этапов, всплывашка - следующий этап, штамп без звёзд - один.
/// Возвращает (новых событий, незавершённых строк).
fn emit_found(
    scan: &FrameScan,
    image: Option<&image::RgbaImage>,
    tx: &Sender<CvEvent>,
    state: &mut ScanState,
) -> (usize, usize) {
    let pitch = image
        .map(|img| row_pitch(&scan.rows, img.height()))
        .unwrap_or(0.0);
    let mut fresh: Vec<(i64, Option<u32>)> = Vec::new();
    let mut in_progress = 0usize;
    let mut frame_toasts: HashSet<i64> = HashSet::new();
    for row in &scan.rows {
        let stars = match image {
            // Звёзды читаем только с кадра, где есть якоря экрана достижений:
            // иначе похожие названия на чужом экране отметят прогресс.
            Some(image) if scan.anchored && pitch >= 20.0 => {
                vision::bright_stars(image, row.x, row.y, pitch)
            }
            _ => 0,
        };
        if row.by_toast {
            frame_toasts.insert(row.id);
        }
        if row.by_toast && !state.toasts.contains(&row.id) {
            // Всплывашка появилась заново: этап только что выполнен.
            fresh.push((row.id, None));
        } else if stars > 0 {
            let entry = state.stages.entry(row.id).or_insert(0);
            if stars > *entry {
                *entry = stars;
                fresh.push((row.id, Some(stars)));
            }
        } else if row.by_stamp && state.stamped.insert(row.id) {
            fresh.push((row.id, None));
        }
        // Строка без штампа и всплывашки: достижение ещё не выполнено
        // (возможно, частично - тогда звёзды уже отметили этапы).
        if !row.by_stamp && !row.by_toast {
            in_progress += 1;
        }
    }
    state.toasts = frame_toasts;
    let count = fresh.len();
    for (id, stages) in fresh {
        let _ = tx.send(CvEvent::Found { id, stages });
    }
    (count, in_progress)
}

fn process_frame(
    ocr: &vision::Ocr,
    image: &image::RgbaImage,
    names: &[(i64, String)],
    categories: &[String],
    ru: bool,
    tx: &Sender<CvEvent>,
    state: &mut ScanState,
    cancel: &AtomicBool,
) {
    if cancel.load(Ordering::SeqCst) {
        return;
    }
    let lines = match ocr.recognize_image(image) {
        Ok(lines) => lines,
        Err(err) => {
            if !cancel.load(Ordering::SeqCst) {
                let _ = tx.send(CvEvent::Status(tr(
                    ru,
                    &format!("OCR ошибка: {err}"),
                    &format!("OCR error: {err}"),
                )));
            }
            return;
        }
    };
    let scan = analyze_lines(&lines, names, categories);
    if !scan.recognized {
        let _ = tx.send(CvEvent::Status(tr(
            ru,
            "Кадр не похож на экран достижений",
            "Frame doesn't look like the achievements screen",
        )));
        return;
    }
    let (found, in_progress) = emit_found(&scan, Some(image), tx, state);
    if found == 0 {
        let _ = tx.send(CvEvent::Status(tr(
            ru,
            &format!(
                "Строк: {}, новых нет · в процессе {}",
                lines.len(),
                in_progress
            ),
            &format!(
                "Lines: {}, no new · in progress {}",
                lines.len(),
                in_progress
            ),
        )));
    }
}

/// Простая локализация строк в фоновых задачах.
fn tr(ru: bool, ru_text: &str, en_text: &str) -> String {
    if ru {
        ru_text.to_string()
    } else {
        en_text.to_string()
    }
}

// ── Каталоги и прогресс ───────────────────────────────────────────────────

/// Папка с тестовыми скриншотами достижений.
fn samples_dir() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("data").join("cv-samples").join("achievements"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            candidates.push(
                parent
                    .join("..")
                    .join("..")
                    .join("data")
                    .join("cv-samples")
                    .join("achievements"),
            );
            candidates.push(parent.join("data").join("cv-samples").join("achievements"));
        }
    }
    candidates.into_iter().find(|p| p.is_dir())
}

fn list_frames(dir: &Path) -> Vec<PathBuf> {
    const EXT: [&str; 4] = ["png", "jpg", "jpeg", "webp"];
    let mut frames: Vec<PathBuf> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.extension()
                        .and_then(|e| e.to_str())
                        .map(|e| EXT.contains(&e.to_ascii_lowercase().as_str()))
                        .unwrap_or(false)
                })
                .collect()
        })
        .unwrap_or_default();
    frames.sort();
    frames
}

fn progress_path() -> PathBuf {
    crate::account::user_data_dir().join("achievements_progress.json")
}

fn load_progress() -> HashSet<i64> {
    fs::read(progress_path())
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<i64>>(&bytes).ok())
        .map(|ids| ids.into_iter().collect())
        .unwrap_or_default()
}

fn save_progress(done: &HashSet<i64>) {
    let ids: Vec<i64> = done.iter().copied().collect();
    if let Ok(bytes) = serde_json::to_vec(&ids) {
        if fs::write(progress_path(), bytes).is_ok() {
            // Автоматическая резервная копия (с троттлингом).
            let _ = crate::backup::auto_backup();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str, x: f64, y: f64) -> vision::OcrLine {
        vision::OcrLine {
            text: text.to_string(),
            x,
            y,
            h: 30.0,
        }
    }

    fn line_h(text: &str, x: f64, y: f64, h: f64) -> vision::OcrLine {
        vision::OcrLine {
            text: text.to_string(),
            x,
            y,
            h,
        }
    }

    fn sample_path(name: &str) -> PathBuf {
        Path::new("../../data/cv-samples/achievements").join(name)
    }

    fn data_names(data: &RawData) -> Vec<(i64, String)> {
        data.achievements
            .iter()
            .flat_map(|a| {
                [&a.name_ru, &a.name_en]
                    .into_iter()
                    .map(|n| (a.id, vision::normalize(n)))
            })
            .filter(|(_, n)| !n.is_empty())
            .collect()
    }

    fn data_categories(data: &RawData) -> Vec<String> {
        data.categories
            .iter()
            .flat_map(|c| [&c.name_ru, &c.name_en])
            .map(|n| vision::normalize(n))
            .filter(|n| !n.is_empty())
            .collect()
    }

    /// Прогон CV-конвейера по скриншотам меню достижений.
    /// На машинах без OCR-движка (например, CI) тест пропускается.
    #[test]
    fn cv_scan_sample_screenshots() {
        let data = load_data();
        let names = data_names(&data);
        let categories = data_categories(&data);
        let ocr = match vision::Ocr::new() {
            Ok(ocr) => ocr,
            Err(err) => {
                eprintln!("OCR недоступен, тест пропущен: {err}");
                return;
            }
        };
        // Тестовые кадры - русский интерфейс игры: без русского OCR-пакета
        // (например, на CI-раннере) английский движок их не прочитает.
        let languages = vision::Ocr::available_languages().unwrap_or_default();
        if !languages.iter().any(|l| l.starts_with("ru")) {
            eprintln!("нет русского OCR-пакета {languages:?}, тест пропущен");
            return;
        }
        let recognize = |path: &Path| match ocr.recognize_file(path) {
            Ok(lines) => Some(lines),
            Err(err) => {
                eprintln!("OCR не прочитал {}: {err}", path.display());
                None
            }
        };

        // Экран без штампов «Выполнено»: распознан, но ничего не отмечено.
        let clean = sample_path("Снимок экрана (1036).png");
        if clean.exists() {
            if let Some(lines) = recognize(&clean) {
                let scan = analyze_lines(&lines, &names, &categories);
                assert!(scan.recognized, "экран достижений должен распознаваться");
                assert!(
                    scan.completed.is_empty(),
                    "без штампов нельзя отмечать достижения: {:?}",
                    scan.completed
                );
            }
        } else {
            eprintln!("sample screenshot missing, skipping: {}", clean.display());
        }

        // Экран со штампами: отмечаются только строки со штампом.
        let stamped = sample_path("Снимок экрана (1037).png");
        if stamped.exists() {
            if let Some(lines) = recognize(&stamped) {
                let scan = analyze_lines(&lines, &names, &categories);
                assert!(scan.recognized);
                assert!(
                    scan.completed.len() >= 3,
                    "ожидались выполненные достижения, найдено: {:?}",
                    scan.completed
                );
                let name_of = |id: i64| {
                    data.achievements
                        .iter()
                        .find(|a| a.id == id)
                        .map(|a| a.name_ru.clone())
                        .unwrap_or_default()
                };
                let found: Vec<String> = scan.completed.iter().map(|id| name_of(*id)).collect();
                println!("completed in 1037: {found:?}");
                assert!(found.iter().any(|n| n.as_str() == "Мелодия прошлого"));
                assert!(!found.iter().any(|n| n.as_str() == "Излишняя тоска"));
            }
        } else {
            eprintln!("sample screenshot missing, skipping: {}", stamped.display());
        }
    }

    /// Штамп рядом со строкой обязателен; без него ничего не отмечается.
    #[test]
    fn cv_requires_stamp() {
        let names = vec![(7i64, "мелодия прошлого".to_string())];

        let no_stamp = vec![
            line("Достижения", 100.0, 30.0),
            line("Мелодия прошлого", 100.0, 300.0),
        ];
        let scan = analyze_lines(&no_stamp, &names, &[]);
        assert!(scan.recognized);
        assert!(scan.completed.is_empty());

        let far_stamp = vec![
            line("Достижения", 100.0, 30.0),
            line("Мелодия прошлого", 100.0, 300.0),
            line("Выполнено", 800.0, 420.0),
        ];
        assert!(analyze_lines(&far_stamp, &names, &[]).completed.is_empty());

        let left_stamp = vec![
            line("Достижения", 100.0, 30.0),
            line("Мелодия прошлого", 300.0, 300.0),
            line("Выполнено", 120.0, 310.0),
        ];
        assert!(analyze_lines(&left_stamp, &names, &[]).completed.is_empty());

        let good = vec![
            line("Достижения", 100.0, 30.0),
            line("Мелодия прошлого", 100.0, 300.0),
            line("Выполнено", 800.0, 315.0),
        ];
        assert_eq!(analyze_lines(&good, &names, &[]).completed, vec![7]);
    }

    /// Всплывашка «Достижение достигнуто» отмечает достижение из неё.
    #[test]
    fn cv_toast_marks_achievement() {
        let names = vec![(9i64, "верность до конца".to_string())];
        let lines = vec![
            line("Достижение достигнуто", 700.0, 40.0),
            line("Верность до конца", 700.0, 90.0),
        ];
        let scan = analyze_lines(&lines, &names, &[]);
        assert!(scan.recognized);
        assert_eq!(scan.completed, vec![9]);
    }

    /// Не похожий на достижения экран ничего не отмечает.
    #[test]
    fn cv_random_screen_not_recognized() {
        let names = vec![(1i64, "мелодия прошлого".to_string())];
        let lines = vec![
            line("Настройки", 100.0, 30.0),
            line("Громкость", 100.0, 80.0),
            line("Выполнено", 800.0, 300.0),
        ];
        let scan = analyze_lines(&lines, &names, &[]);
        assert!(!scan.recognized);
        assert!(scan.completed.is_empty());
    }

    /// Серия «... I/II/III»: строка с III не засчитывает I и II.
    #[test]
    fn cv_stage_numbers_are_distinct() {
        let names = vec![
            (1i64, "маниту укажут путь домой i".to_string()),
            (2i64, "маниту укажут путь домой ii".to_string()),
            (3i64, "маниту укажут путь домой iii".to_string()),
        ];
        assert!(!vision::text_matches(
            "маниту укажут путь домой i",
            "маниту укажут путь домой iii"
        ));
        let lines = vec![
            line("Достижения", 100.0, 30.0),
            line("Маниту укажут путь домой III", 100.0, 300.0),
            line("Выполнено", 800.0, 315.0),
        ];
        let scan = analyze_lines(&lines, &names, &[]);
        assert_eq!(scan.completed, vec![3]);
    }

    /// Один штамп отмечает только ближайшую по вертикали строку.
    #[test]
    fn cv_stamp_marks_nearest_row_only() {
        let names = vec![
            (1i64, "первое достижение".to_string()),
            (2i64, "второе достижение".to_string()),
        ];
        let lines = vec![
            line("Достижения", 100.0, 30.0),
            line("Первое достижение", 100.0, 300.0),
            line("Второе достижение", 100.0, 340.0),
            line("Выполнено", 800.0, 345.0),
        ];
        let scan = analyze_lines(&lines, &names, &[]);
        assert_eq!(scan.completed, vec![2]);
    }

    /// Штамп, слипнувшийся со строкой названия, тоже засчитывается.
    #[test]
    fn cv_merged_stamp_line() {
        let names = vec![(5i64, "мелодия прошлого".to_string())];
        let lines = vec![
            line("Достижения", 100.0, 30.0),
            line("Мелодия прошлого Выполнено", 100.0, 300.0),
        ];
        let scan = analyze_lines(&lines, &names, &[]);
        assert_eq!(scan.completed, vec![5]);
    }

    /// Одна перепутанная буква в штампе не ломает отметку, а похожее слово
    /// из описания («Получите...») штампом не считается.
    #[test]
    fn cv_fuzzy_stamp() {
        let names = vec![(4i64, "мелодия прошлого".to_string())];
        let fuzzy = vec![
            line("Достижения", 100.0, 30.0),
            line("Мелодия прошлого", 100.0, 300.0),
            // Латинская «o» вместо русской.
            line("Выполненo", 800.0, 315.0),
        ];
        assert_eq!(analyze_lines(&fuzzy, &names, &[]).completed, vec![4]);

        let description = vec![
            line("Достижения", 100.0, 30.0),
            line("Мелодия прошлого", 100.0, 300.0),
            line("Получите награду", 800.0, 315.0),
        ];
        assert!(analyze_lines(&description, &names, &[]).completed.is_empty());
    }

    /// Пороги штампов масштабируются вместе с интерфейсом: 4K-строка вдвое
    /// выше, и штамп в 100 px от неё всё ещё её штамп.
    #[test]
    fn cv_stamp_threshold_scales() {
        let names = vec![(7i64, "мелодия прошлого".to_string())];
        let frame = |h: f64, stamp_dy: f64| {
            vec![
                line_h("Достижения", 100.0, 30.0, h),
                line_h("Мелодия прошлого", 100.0, 300.0, h),
                line_h("Выполнено", 800.0, 300.0 + stamp_dy, h),
            ]
        };
        assert_eq!(analyze_lines(&frame(28.0, 50.0), &names, &[]).completed, vec![7]);
        assert_eq!(analyze_lines(&frame(56.0, 100.0), &names, &[]).completed, vec![7]);
        // Мелкий текст: 100 px - это уже несколько строк, привязки нет.
        assert!(analyze_lines(&frame(14.0, 100.0), &names, &[]).completed.is_empty());
    }

    /// Всплывашка на крупном тексте ловится на большем расстоянии.
    #[test]
    fn cv_toast_threshold_scales() {
        let names = vec![(9i64, "верность до конца".to_string())];
        let split = vec![
            line_h("Достижение", 700.0, 40.0, 56.0),
            line_h("достигнуто", 700.0, 120.0, 56.0),
            line_h("Верность до конца", 700.0, 220.0, 56.0),
        ];
        let scan = analyze_lines(&split, &names, &[]);
        assert!(scan.recognized);
        assert_eq!(scan.completed, vec![9]);
    }

    /// Достижения-тёзки из разных категорий: одна строка отмечает только
    /// одно достижение, а не оба сразу.
    #[test]
    fn cv_duplicate_names_mark_one_row() {
        let names = vec![(5i64, "на бис".to_string()), (9i64, "на бис".to_string())];
        let lines = vec![
            line("Достижения", 100.0, 30.0),
            line("На бис!", 100.0, 300.0),
            line("Выполнено", 800.0, 315.0),
        ];
        let scan = analyze_lines(&lines, &names, &[]);
        assert_eq!(scan.rows.len(), 1);
        assert_eq!(scan.completed, vec![5]);
    }

    /// OCR испортил начало слова - хвост слова всё равно находит название.
    #[test]
    fn cv_suffix_index_matches_broken_prefix() {
        let names = vec![(3i64, "сокровище".to_string())];
        let lines = vec![
            line("Достижения", 100.0, 30.0),
            line("xокровище", 100.0, 300.0),
        ];
        assert_eq!(analyze_lines(&lines, &names, &[]).matched, 1);
    }

    /// Похожие названия без якорей экрана достижений: кадр распознан, но
    /// звёзды медали по нему не читаются.
    #[test]
    fn cv_stars_need_anchored_frame() {
        let names = vec![
            (1i64, "первое достижение".to_string()),
            (2i64, "второе достижение".to_string()),
        ];
        let lines = vec![
            line("Первое достижение", 300.0, 300.0),
            line("Второе достижение", 300.0, 425.0),
        ];
        let scan = analyze_lines(&lines, &names, &[]);
        assert!(scan.recognized);
        assert!(!scan.anchored);
        let with_header = [
            line("Достижения", 100.0, 30.0),
            lines[0].clone(),
            lines[1].clone(),
        ];
        assert!(analyze_lines(&with_header, &names, &[]).anchored);
    }

    /// Подпись кадра: одинаковые кадры не отличаются, контрастная правка - да.
    #[test]
    fn frame_diff_detects_changes() {
        let a = vec![10u8; 960];
        assert!(!vision::frames_differ(&a, &a));
        let mut b = a.clone();
        b[500] = 200;
        assert!(vision::frames_differ(&a, &b));
        // Без предыдущего кадра всегда «изменился».
        assert!(vision::frames_differ(&[], &a));
    }

    /// Подсчёт ярких звёзд на медали: яркие кляксы считаются, тусклые - нет.
    #[test]
    fn star_count_reads_bright_blobs() {
        use image::RgbaImage;
        fn draw(img: &mut RgbaImage, x0: u32, y0: u32, size: u32, color: [u8; 4]) {
            for yy in y0..y0 + size {
                for xx in x0..x0 + size {
                    img.put_pixel(xx, yy, image::Rgba(color));
                }
            }
        }
        let mut img = RgbaImage::from_pixel(400, 200, image::Rgba([20, 20, 30, 255]));
        // Шаг строк 125 px: область медали слева от строки (x=200, y=100).
        draw(&mut img, 120, 95, 24, [250, 250, 250, 255]);
        assert_eq!(vision::bright_stars(&img, 200.0, 100.0, 125.0), 1);
        draw(&mut img, 150, 130, 22, [250, 250, 250, 255]);
        assert_eq!(vision::bright_stars(&img, 200.0, 100.0, 125.0), 2);

        let mut dim = RgbaImage::from_pixel(400, 200, image::Rgba([20, 20, 30, 255]));
        draw(&mut dim, 120, 95, 24, [150, 130, 120, 255]);
        assert_eq!(vision::bright_stars(&dim, 200.0, 100.0, 125.0), 0);

        // Компонента у границы области (рамка медали) звездой не считается.
        let mut edge = RgbaImage::from_pixel(400, 200, image::Rgba([20, 20, 30, 255]));
        draw(&mut edge, 75, 62, 24, [250, 250, 250, 255]);
        assert_eq!(vision::bright_stars(&edge, 200.0, 100.0, 125.0), 0);
    }

    /// Переключение этапов и переход к следующему этапу.
    #[test]
    fn stage_progress_toggle() {
        let stages = vec![10, 11, 12];
        let mut done = HashSet::new();

        mark_next_stage(&mut done, &stages);
        assert!(done.contains(&10) && !done.contains(&11));

        mark_next_stage(&mut done, &stages);
        mark_next_stage(&mut done, &stages);
        assert_eq!(done.len(), 3);

        // Все этапы собраны - повторное нажатие снимает отметки.
        mark_next_stage(&mut done, &stages);
        assert!(done.is_empty());

        toggle_stage(&mut done, 11);
        assert!(done.contains(&11));
        toggle_stage(&mut done, 11);
        assert!(!done.contains(&11));

        // CV только отмечает и никогда не снимает.
        assert!(mark_next_incomplete(&mut done, &stages));
        assert!(done.contains(&10));
        done.extend([11, 12]);
        assert!(!mark_next_incomplete(&mut done, &stages));
        assert_eq!(done.len(), 3);
    }

    /// Диагностика: прогон по всем скриншотам с кэшем OCR (медленный первый раз).
    /// `cargo test -p app cv_probe_all -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn cv_probe_all() {
        let data = load_data();
        let names = data_names(&data);
        let categories = data_categories(&data);
        let cache_dir = Path::new("../../target/cv-ocr-cache");
        fs::create_dir_all(cache_dir).unwrap();
        let ocr = match vision::Ocr::new() {
            Ok(ocr) => ocr,
            Err(err) => {
                eprintln!("OCR недоступен: {err}");
                return;
            }
        };

        let mut samples: Vec<PathBuf> = fs::read_dir(Path::new("../../data/cv-samples/achievements"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().map(|e| e == "png" || e == "jpg").unwrap_or(false))
            .collect();
        samples.sort();

        let mut stars_total = 0usize;
        let mut stars_ok = 0usize;
        let mut debug_rows: Vec<(String, f64, f64, f64, u32, usize, bool)> = Vec::new();
        for path in samples {
            let stem = path.file_stem().unwrap().to_string_lossy().to_string();
            let cache = cache_dir.join(format!("{stem}.json"));
            let lines: Vec<vision::OcrLine> = if cache.exists() {
                let raw: Vec<(String, f64, f64, f64)> =
                    serde_json::from_slice(&fs::read(&cache).unwrap()).unwrap();
                raw.into_iter()
                    .map(|(text, x, y, h)| vision::OcrLine { text, x, y, h })
                    .collect()
            } else {
                let lines = match ocr.recognize_file(&path) {
                    Ok(lines) => lines,
                    Err(err) => {
                        eprintln!("OCR {stem}: {err}");
                        continue;
                    }
                };
                let raw: Vec<(String, f64, f64, f64)> =
                    lines.iter().map(|l| (l.text.clone(), l.x, l.y, l.h)).collect();
                fs::write(&cache, serde_json::to_vec(&raw).unwrap()).unwrap();
                lines
            };

            let scan = analyze_lines(&lines, &names, &categories);
            let image = image::open(&path).ok().map(|img| img.to_rgba8());
            println!(
                "\n=== {stem}: recognized={} matched={} rows={}",
                scan.recognized,
                scan.matched,
                scan.rows.len()
            );
            for row in &scan.rows {
                let achievement = data.achievements.iter().find(|a| a.id == row.id);
                let name = achievement.map(|a| a.name_ru.clone()).unwrap_or_default();
                let stages = achievement.map(|a| a.stages.len()).unwrap_or(0);
                let stars = image
                    .as_ref()
                    .map(|img| {
                        let pitch = row_pitch(&scan.rows, img.height());
                        vision::bright_stars(img, row.x, row.y, pitch)
                    })
                    .unwrap_or(0);
                let verdict = if stars as usize == stages && row.by_stamp {
                    stars_total += 1;
                    stars_ok += 1;
                    "ok"
                } else if stars == 0 && !row.by_stamp {
                    "todo"
                } else {
                    stars_total += 1;
                    "CHECK"
                };
                println!(
                    "    {name}: stars={stars} stages={stages} stamp={} toast={} [{verdict}]",
                    row.by_stamp, row.by_toast
                );
                debug_rows.push((
                    stem.clone(),
                    row.x,
                    row.y,
                    row.h,
                    stars,
                    stages,
                    row.by_stamp,
                ));
            }
        }
        fs::create_dir_all("../../target/star-debug").ok();
        let _ = fs::write(
            "../../target/star-debug/rows.json",
            serde_json::to_vec(&debug_rows).unwrap(),
        );
        println!("\nstars match stages: {stars_ok}/{stars_total}");
    }
}
