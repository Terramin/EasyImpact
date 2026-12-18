//! Состояние карты и связка между Slint-моделями и данными Hoyolab.

use std::{
    collections::{HashMap, HashSet},
    fs,
    rc::Rc,
    sync::{Arc, Mutex},
    thread,
};

use slint::{Color, ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::{
    hoyolab::{self, ApiPoint, MapData},
    icons::IconService,
    tiles::{TileKey, TileService},
    AppWindow, LayerGroup, MapApi, MarkerItem, MarkerType, PopupInfo, TileItem,
};

const MAX_MARKERS: usize = 1000;
const DEFAULT_ZOOM: f64 = -2.5;
const MIN_ZOOM: f64 = -5.0;
const MAX_ZOOM: f64 = 1.0;
/// Размер ячейки пространственного индекса маркеров (мировые единицы).
const GRID_CELL: f64 = 512.0;

/// Цвета верхнеуровневых групп маркеров (порядок дерева Hoyolab).
const GROUP_COLORS: [&str; 15] = [
    "#7cc4ff", // Waypoints
    "#ffd166", // Special Items
    "#f4a261", // Chests
    "#e9c46a", // Puzzle Chest
    "#a3d977", // Local Specialties
    "#b8a1ff", // Experience
    "#ff7b72", // Enemies
    "#8fd3c7", // Inventory / Materials
    "#6ec6e8", // Fishing
    "#c8b6a6", // Ores
    "#d4a5e8", // Animals
    "#b5c99a", // Wood
    "#f2cc8f", // Landmarks
    "#9ad0ec", // Investigation
    "#c9c9c9", // Guide
];

#[derive(Clone)]
struct Marker {
    id: i64,
    label_id: i64,
    x: f64,
    y: f64,
    priority: u32,
}

/// Пространственный индекс маркеров: точек ~90 тысяч, и на экран попадает
/// лишь малая часть. При панорамировании перебираем только окрестность
/// вьюпорта, а не весь список.
#[derive(Default)]
struct MarkerGrid {
    buckets: HashMap<(i32, i32), Vec<u32>>,
}

impl MarkerGrid {
    fn build(markers: &[Marker]) -> Self {
        let mut buckets: HashMap<(i32, i32), Vec<u32>> = HashMap::new();
        for (index, m) in markers.iter().enumerate() {
            let key = (
                (m.x / GRID_CELL).floor() as i32,
                (m.y / GRID_CELL).floor() as i32,
            );
            buckets.entry(key).or_default().push(index as u32);
        }
        Self { buckets }
    }

    /// Индексы маркеров в прямоугольнике, в порядке приоритета.
    fn query(&self, x0: f64, y0: f64, x1: f64, y1: f64) -> Vec<u32> {
        let kx0 = (x0 / GRID_CELL).floor() as i32;
        let kx1 = (x1 / GRID_CELL).floor() as i32;
        let ky0 = (y0 / GRID_CELL).floor() as i32;
        let ky1 = (y1 / GRID_CELL).floor() as i32;
        let mut out = Vec::new();
        for ky in ky0..=ky1 {
            for kx in kx0..=kx1 {
                if let Some(bucket) = self.buckets.get(&(kx, ky)) {
                    out.extend_from_slice(bucket);
                }
            }
        }
        out.sort_unstable();
        out
    }
}

/// Плавный переход вида карты (зум/центрирование) между кадрами таймера.
#[derive(Default)]
struct ViewAnim {
    active: bool,
    t: f32,
    from_zoom: f64,
    to_zoom: f64,
    from_center: [f64; 2],
    to_center: [f64; 2],
}

pub struct MapController {
    ui: slint::Weak<AppWindow>,

    /// Результат фоновой загрузки данных.
    data_rx: Arc<Mutex<Option<anyhow::Result<MapData>>>>,

    tiles: Option<TileService>,
    icons: Option<IconService>,
    images: HashMap<TileKey, slint::Image>,
    icon_images: HashMap<i64, slint::Image>,
    empty_icon: slint::Image,
    /// Постоянная модель тайлов: при догрузке картинок обновляем строки точечно.
    tile_model: Option<Rc<VecModel<TileItem>>>,
    /// Текущая раскладка модели: ключ, x, y, размер.
    tile_layout: Vec<(TileKey, f32, f32, f32)>,
    /// Для каждой строки модели: картинка уже подставлена.
    tile_filled: Vec<bool>,

    // Геометрия карты (пространство маркеров = мировые координаты).
    origin: [f64; 2],
    total: [f64; 2],
    tile_min_zoom: i32,
    tile_max_zoom: i32,

    center: [f64; 2],
    markers_center: [f64; 2],
    zoom: f64,
    last_viewport: [f64; 2],
    anim: ViewAnim,

    // Маркеры и метки.
    markers: Vec<Marker>,
    grid: MarkerGrid,
    group_order: HashMap<i64, u32>,
    group_names: HashMap<i64, (String, String)>,
    group_colors: HashMap<i64, Color>,
    group_children: HashMap<i64, Vec<i64>>,
    label_group: HashMap<i64, i64>,
    label_names: HashMap<i64, (String, String)>,
    /// Имена меток текущего языка, готовые для Slint.
    name_cache: HashMap<i64, SharedString>,
    label_icons: HashMap<i64, String>,
    label_counts: HashMap<i64, usize>,
    enabled_labels: HashSet<i64>,
    active_group: i64,
    /// Идёт офлайн-загрузка: сколько тайлов всего.
    offline_total: Option<usize>,
    /// Отмеченные пользователем метки (id точек).
    collected: HashSet<i64>,
    /// Мировые координаты кластеров (индекс = -(id+1)).
    clusters: Vec<[f64; 2]>,
    search: String,
    search_filter: Option<HashSet<i64>>,

    visible_markers: usize,
    last_status: String,
    ru: bool,
}

impl MapController {
    pub fn new(ui: slint::Weak<AppWindow>) -> Self {
        let empty_icon = slint::Image::from_rgba8(
            slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(1, 1),
        );
        Self {
            ui,
            data_rx: Arc::new(Mutex::new(None)),
            tiles: None,
            icons: None,
            images: HashMap::new(),
            icon_images: HashMap::new(),
            empty_icon,
            tile_model: None,
            tile_layout: Vec::new(),
            tile_filled: Vec::new(),
            origin: [0.0; 2],
            total: [0.0; 2],
            tile_min_zoom: -4,
            tile_max_zoom: 0,
            center: [0.0; 2],
            markers_center: [0.0; 2],
            zoom: DEFAULT_ZOOM,
            last_viewport: [0.0; 2],
            anim: ViewAnim::default(),
            markers: Vec::new(),
            grid: MarkerGrid::default(),
            group_order: HashMap::new(),
            group_names: HashMap::new(),
            group_colors: HashMap::new(),
            group_children: HashMap::new(),
            label_group: HashMap::new(),
            label_names: HashMap::new(),
            name_cache: HashMap::new(),
            label_icons: HashMap::new(),
            label_counts: HashMap::new(),
            enabled_labels: HashSet::new(),
            active_group: 0,
            offline_total: None,
            collected: load_collected(),
            clusters: Vec::new(),
            search: String::new(),
            search_filter: None,
            visible_markers: 0,
            last_status: String::new(),
            ru: true,
        }
    }

    /// Запустить фоновую загрузку данных карты.
    pub fn start(&mut self) {
        let data_rx = self.data_rx.clone();
        thread::spawn(move || {
            let result = hoyolab::load();
            *data_rx.lock().unwrap() = Some(result);
        });
    }

    /// Периодический опрос фоновых результатов (вызывается таймером UI).
    pub fn poll(&mut self) {
        if self.anim.active {
            self.step_anim();
        }

        let loaded = { self.data_rx.lock().unwrap().take() };
        if let Some(result) = loaded {
            match result {
                Ok(data) => self.on_data(data),
                Err(err) => {
                    eprintln!("failed to load map data: {err:#}");
                    self.set_loading(false);
                    self.set_status(if self.ru {
                        "Не удалось загрузить карту · проверьте интернет"
                    } else {
                        "Failed to load the map · check your connection"
                    });
                }
            }
        }

        // Готовые тайлы приходят пачкой: одна пересборка модели на всю пачку.
        if let Some(tiles) = &self.tiles {
            let results = tiles.drain_results();
            if !results.is_empty() {
                for r in results {
                    let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                        &r.rgba,
                        r.width,
                        r.height,
                    );
                    self.images.insert(r.key, slint::Image::from_rgba8(buffer));
                }
                self.rebuild_tiles();
            }
        }

        if let Some(icons) = &self.icons {
            let results = icons.drain_results();
            if !results.is_empty() {
                for r in results {
                    let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                        &r.rgba,
                        r.width,
                        r.height,
                    );
                    self.icon_images
                        .insert(r.label_id, slint::Image::from_rgba8(buffer));
                }
                self.rebuild_markers();
                self.rebuild_layer_groups();
            }
        }

        if self.total[0] > 0.0 {
            let viewport = self.viewport();
            if viewport != self.last_viewport {
                self.last_viewport = viewport;
                self.rebuild_tiles();
                self.rebuild_markers();
            }
        }

        // Прогресс офлайн-загрузки.
        if let Some(total) = self.offline_total {
            let progress = self.tiles.as_ref().map(|t| t.prefetch_progress());
            if let Some((done, _)) = progress {
                if done >= total {
                    self.offline_total = None;
                    self.set_offline_ui(
                        -1.0,
                        if self.ru {
                            "Офлайн-карта готова"
                        } else {
                            "Offline map ready"
                        },
                    );
                } else {
                    let p = done as f32 / total.max(1) as f32;
                    let text = if self.ru {
                        format!("Загрузка офлайн-карты… {}%", (p * 100.0) as i32)
                    } else {
                        format!("Downloading offline map… {}%", (p * 100.0) as i32)
                    };
                    self.set_offline_ui(p, &text);
                }
            }
        }
    }

    fn on_data(&mut self, data: MapData) {
        self.origin = data.detail.origin;
        self.total = data.detail.total_size;
        self.tile_min_zoom = data.detail.min_zoom;
        self.tile_max_zoom = data.detail.max_zoom;

        self.index_labels(&data);
        self.build_markers(&data.points);
        self.group_colors = self
            .group_order
            .iter()
            .map(|(&id, &order)| {
                let hex = GROUP_COLORS[order as usize % GROUP_COLORS.len()];
                (id, hex_color(hex))
            })
            .collect();
        self.enabled_labels = self.label_group.keys().copied().collect();
        self.active_group = self
            .group_order
            .iter()
            .min_by_key(|&(_, &o)| o)
            .map(|(&id, _)| id)
            .unwrap_or(0);

        self.markers_center = self.compute_markers_center();
        self.center = self.markers_center;
        self.zoom = DEFAULT_ZOOM;
        self.anim.active = false;

        self.tiles = Some(TileService::new(
            hoyolab::MAP_ID,
            data.detail.map_version.clone(),
        ));
        self.icons = Some(IconService::new());

        if let Some(ui) = self.ui.upgrade() {
            let api = ui.global::<MapApi>();
            api.set_min_zoom(MIN_ZOOM as f32);
            api.set_max_zoom(MAX_ZOOM as f32);
        }

        self.rebuild_layer_groups();
        self.rebuild_markers();
        self.rebuild_tiles();
        self.push_zoom();
        self.set_loading(false);
        self.set_offline_ui(
            -1.0,
            if self.ru {
                "Скачать офлайн-карту"
            } else {
                "Download offline map"
            },
        );
    }

    fn index_labels(&mut self, data: &MapData) {
        self.label_group.clear();
        self.label_names.clear();
        self.label_icons.clear();
        self.group_names.clear();
        self.group_order.clear();
        self.group_children.clear();

        for (lang, tree) in &data.label_trees {
            let is_ru = lang.starts_with("ru");
            for (order, group) in tree.iter().enumerate() {
                let entry = self
                    .group_names
                    .entry(group.id)
                    .or_insert_with(|| (String::new(), String::new()));
                if is_ru {
                    entry.0 = group.name.clone();
                } else {
                    entry.1 = group.name.clone();
                }
                self.group_order.entry(group.id).or_insert(order as u32);

                for child in &group.children {
                    self.label_group.insert(child.id, group.id);
                    if is_ru {
                        self.group_children
                            .entry(group.id)
                            .or_default()
                            .push(child.id);
                    }
                    if !child.icon.is_empty() {
                        self.label_icons.insert(child.id, child.icon.clone());
                    }
                    let name = self
                        .label_names
                        .entry(child.id)
                        .or_insert_with(|| (String::new(), String::new()));
                    if is_ru {
                        name.0 = child.name.clone();
                    } else {
                        name.1 = child.name.clone();
                    }
                }
            }
        }

        self.refresh_names();
    }

    /// Кэш имён меток для текущего языка (чтобы не аллоцировать на каждый маркер).
    fn refresh_names(&mut self) {
        let ru = self.ru;
        self.name_cache = self
            .label_names
            .iter()
            .map(|(&id, names)| {
                let name = if ru { &names.0 } else { &names.1 };
                (id, SharedString::from(name.as_str()))
            })
            .collect();
    }

    fn build_markers(&mut self, points: &[ApiPoint]) {
        let mut markers: Vec<Marker> = points
            .iter()
            .filter(|p| p.display_state == 1)
            .filter_map(|p| {
                let &group_id = self.label_group.get(&p.label_id)?;
                Some(Marker {
                    id: p.id,
                    label_id: p.label_id,
                    x: p.x_pos,
                    y: p.y_pos,
                    priority: self.group_order.get(&group_id).copied().unwrap_or(u32::MAX),
                })
            })
            .collect();
        markers.sort_by_key(|m| (m.priority, m.id));
        self.markers = markers;
        self.grid = MarkerGrid::build(&self.markers);

        self.label_counts.clear();
        for m in &self.markers {
            *self.label_counts.entry(m.label_id).or_insert(0) += 1;
        }
    }

    fn compute_markers_center(&self) -> [f64; 2] {
        if self.markers.is_empty() {
            return [
                self.total[0] / 2.0 - self.origin[0],
                self.total[1] / 2.0 - self.origin[1],
            ];
        }
        let (mut x0, mut x1) = (f64::MAX, f64::MIN);
        let (mut y0, mut y1) = (f64::MAX, f64::MIN);
        for m in &self.markers {
            x0 = x0.min(m.x);
            x1 = x1.max(m.x);
            y0 = y0.min(m.y);
            y1 = y1.max(m.y);
        }
        [(x0 + x1) / 2.0, (y0 + y1) / 2.0]
    }

    // ── Модели для Slint ─────────────────────────────────────────────────

    fn rebuild_layer_groups(&mut self) {
        let searching = !self.search.trim().is_empty();
        let mut groups: Vec<(u32, i64)> =
            self.group_order.iter().map(|(&id, &o)| (o, id)).collect();
        groups.sort();

        // Видимые группы (с учётом поиска).
        struct VisibleGroup {
            id: i64,
            matching: Vec<i64>,
        }
        let mut visible: Vec<VisibleGroup> = Vec::new();
        for (_, gid) in groups {
            let Some(children) = self.group_children.get(&gid) else {
                continue;
            };
            let group_name = name_of(&self.group_names, gid, self.ru);
            let group_match = self.matches_query(&group_name);
            let matching: Vec<i64> = children
                .iter()
                .copied()
                .filter(|cid| {
                    group_match || self.matches_query(&name_of(&self.label_names, *cid, self.ru))
                })
                .collect();
            if searching && !group_match && matching.is_empty() {
                continue;
            }
            visible.push(VisibleGroup { id: gid, matching });
        }

        // Активная группа должна быть среди видимых.
        if !visible.iter().any(|g| g.id == self.active_group) {
            if let Some(first) = visible.first() {
                self.active_group = first.id;
            }
        }

        let mut tabs: Vec<LayerGroup> = Vec::new();
        for g in &visible {
            let children = self.group_children.get(&g.id).cloned().unwrap_or_default();
            let enabled_count = children
                .iter()
                .filter(|cid| self.enabled_labels.contains(cid))
                .count();
            let count: usize = children
                .iter()
                .map(|cid| self.label_counts.get(cid).copied().unwrap_or(0))
                .sum();

            // Иконка группы = иконка первой метки группы.
            let icon_child = children.first().copied();
            let (icon, has_icon) = match icon_child {
                Some(cid) => match self.icon_images.get(&cid) {
                    Some(image) => (image.clone(), true),
                    None => {
                        if let (Some(icons), Some(url)) = (&self.icons, self.label_icons.get(&cid)) {
                            icons.request(cid, url);
                        }
                        (self.empty_icon.clone(), false)
                    }
                },
                None => (self.empty_icon.clone(), false),
            };

            tabs.push(LayerGroup {
                id: g.id as i32,
                name: SharedString::from(name_of(&self.group_names, g.id, self.ru)),
                count: SharedString::from(format_count(count)),
                enabled: enabled_count == children.len() && !children.is_empty(),
                partial: enabled_count > 0 && enabled_count < children.len(),
                icon,
                has_icon,
                types: ModelRc::new(VecModel::default()),
            });
        }

        // Содержимое активной вкладки.
        let mut active_types = Vec::new();
        if let Some(vg) = visible.iter().find(|g| g.id == self.active_group) {
            for cid in &vg.matching {
                let icon = self.icon_images.get(cid).cloned();
                if icon.is_none() {
                    if let (Some(icons), Some(url)) = (&self.icons, self.label_icons.get(cid)) {
                        icons.request(*cid, url);
                    }
                }
                active_types.push(MarkerType {
                    id: *cid as i32,
                    name: SharedString::from(name_of(&self.label_names, *cid, self.ru)),
                    count: SharedString::from(format_count(
                        self.label_counts.get(cid).copied().unwrap_or(0),
                    )),
                    icon: icon.unwrap_or_else(|| self.empty_icon.clone()),
                    has_icon: self.icon_images.contains_key(cid),
                    enabled: self.enabled_labels.contains(cid),
                });
            }
        }

        let active_name = name_of(&self.group_names, self.active_group, self.ru);
        if let Some(ui) = self.ui.upgrade() {
            let api = ui.global::<MapApi>();
            api.set_layer_groups(ModelRc::new(VecModel::from(tabs)));
            api.set_active_types(ModelRc::new(VecModel::from(active_types)));
            api.set_active_group_name(SharedString::from(active_name));
            api.set_active_group(self.active_group as i32);
        }
    }

    fn rebuild_markers(&mut self) {
        let (vw, vh) = self.viewport_pair();
        if vw <= 0.0 || vh <= 0.0 {
            return;
        }
        let scale = 2f64.powf(self.zoom);
        // Размер иконок растёт с зумом мягче, чем масштаб карты.
        let icon_size = (30.0 * 2f64.powf((self.zoom + 2.5) * 0.35)).clamp(18.0, 40.0) as f32;

        // Кластеризация в экранные ячейки: как на сайте, близкие метки
        // сливаются в кружок с числом.
        const CELL: f64 = 36.0;
        struct Bucket {
            sx: f64,
            sy: f64,
            count: u32,
            id: i64,
            label_id: i64,
            collected: bool,
        }
        let mut buckets: HashMap<(i32, i32), Bucket> = HashMap::new();
        let mut order: Vec<(i32, i32)> = Vec::new();

        let margin = 24.0 / scale;
        let left = self.center[0] - vw / 2.0 / scale - margin;
        let right = self.center[0] + vw / 2.0 / scale + margin;
        let top = self.center[1] - vh / 2.0 / scale - margin;
        let bottom = self.center[1] + vh / 2.0 / scale + margin;

        for index in self.grid.query(left, top, right, bottom) {
            let m = &self.markers[index as usize];
            if !self.enabled_labels.contains(&m.label_id) {
                continue;
            }
            if let Some(filter) = &self.search_filter {
                if !filter.contains(&m.label_id) {
                    continue;
                }
            }
            let sx = (m.x - self.center[0]) * scale + vw / 2.0;
            let sy = (m.y - self.center[1]) * scale + vh / 2.0;

            let key = ((sx / CELL).floor() as i32, (sy / CELL).floor() as i32);
            match buckets.get_mut(&key) {
                Some(bucket) => bucket.count += 1,
                None => {
                    order.push(key);
                    buckets.insert(
                        key,
                        Bucket {
                            sx,
                            sy,
                            count: 1,
                            id: m.id,
                            label_id: m.label_id,
                            collected: self.collected.contains(&m.id),
                        },
                    );
                }
            }
        }

        let mut items = Vec::new();
        let mut clusters: Vec<[f64; 2]> = Vec::new();

        for key in order {
            let bucket = &buckets[&key];
            if bucket.count == 1 {
                let mut icon = self.empty_icon.clone();
                let mut has_icon = false;
                if let Some(image) = self.icon_images.get(&bucket.label_id) {
                    icon = image.clone();
                    has_icon = true;
                } else if let (Some(icons), Some(url)) =
                    (&self.icons, self.label_icons.get(&bucket.label_id))
                {
                    icons.request(bucket.label_id, url);
                }
                let group = self.label_group.get(&bucket.label_id).copied().unwrap_or(0);
                let name = self
                    .name_cache
                    .get(&bucket.label_id)
                    .cloned()
                    .unwrap_or_default();
                items.push(MarkerItem {
                    id: bucket.id as i32,
                    x: bucket.sx as f32,
                    y: bucket.sy as f32,
                    size: icon_size,
                    color: self
                        .group_colors
                        .get(&group)
                        .copied()
                        .unwrap_or_else(|| hex_color("#e6c77d")),
                    icon,
                    has_icon,
                    cluster: false,
                    count: SharedString::default(),
                    collected: bucket.collected,
                    name,
                    badge_font: 0.0,
                });
            } else {
                let index = clusters.len();
                clusters.push([
                    self.center[0] + (bucket.sx - vw / 2.0) / scale,
                    self.center[1] + (bucket.sy - vh / 2.0) / scale,
                ]);
                let count = bucket.count as f32;
                let size = (24.0 + count.sqrt() * 1.6).min(34.0);
                let badge_font = if bucket.count < 10 {
                    13.0
                } else if bucket.count < 100 {
                    11.0
                } else {
                    9.5
                };
                items.push(MarkerItem {
                    id: -(index as i32) - 1,
                    x: bucket.sx as f32,
                    y: bucket.sy as f32,
                    size,
                    color: hex_color("#d3bc8e"),
                    icon: self.empty_icon.clone(),
                    has_icon: false,
                    cluster: true,
                    count: SharedString::from(bucket.count.to_string()),
                    collected: false,
                    name: SharedString::from(if self.ru {
                        format!("{} меток", bucket.count)
                    } else {
                        format!("{} pins", bucket.count)
                    }),
                    badge_font: badge_font,
                });
            }
            if items.len() >= MAX_MARKERS {
                break;
            }
        }

        self.clusters = clusters;
        self.visible_markers = items.len();
        if let Some(ui) = self.ui.upgrade() {
            let api = ui.global::<MapApi>();
            api.set_markers(ModelRc::new(VecModel::from(items)));
            api.set_marker_revision(api.get_marker_revision().wrapping_add(1));
        }
        self.update_status();
    }

    fn rebuild_tiles(&mut self) {
        let (vw, vh) = self.viewport_pair();
        if vw <= 0.0 || vh <= 0.0 || self.total[0] <= 0.0 {
            return;
        }

        let scale = 2f64.powf(self.zoom);
        let z = self
            .zoom
            .floor()
            .clamp(self.tile_min_zoom as f64, self.tile_max_zoom as f64) as i32;
        let level_scale = 2f64.powi(z);
        let world_per_tile = 256.0 / level_scale;
        let tiles_x = (self.total[0] * level_scale / 256.0).ceil() as i32;
        let tiles_y = (self.total[1] * level_scale / 256.0).ceil() as i32;

        let half_w = (vw / 2.0) / scale;
        let half_h = (vh / 2.0) / scale;
        let left = self.center[0] - half_w;
        let right = self.center[0] + half_w;
        let top = self.center[1] - half_h;
        let bottom = self.center[1] + half_h;

        let tx0 = ((left + self.origin[0]) / world_per_tile).floor() as i32;
        let tx1 = ((right + self.origin[0]) / world_per_tile).floor() as i32;
        let ty0 = ((top + self.origin[1]) / world_per_tile).floor() as i32;
        let ty1 = ((bottom + self.origin[1]) / world_per_tile).floor() as i32;

        let screen_tile = (256.0 * 2f64.powf(self.zoom - z as f64)) as f32;
        let mut layout: Vec<(TileKey, f32, f32, f32)> = Vec::new();

        for ty in ty0.max(0)..=ty1.min(tiles_y - 1) {
            for tx in tx0.max(0)..=tx1.min(tiles_x - 1) {
                let key = TileKey { z, x: tx, y: ty };
                let world_x = tx as f64 * world_per_tile - self.origin[0];
                let world_y = ty as f64 * world_per_tile - self.origin[1];
                let sx = ((world_x - self.center[0]) * scale + vw / 2.0) as f32;
                let sy = ((world_y - self.center[1]) * scale + vh / 2.0) as f32;

                if !self.images.contains_key(&key) {
                    if let Some(tiles) = &self.tiles {
                        tiles.request(key);
                    }
                }
                layout.push((key, sx, sy, screen_tile));
            }
        }

        // Раскладка не изменилась (просто догрузились тайлы) — обновляем
        // только те строки модели, у которых появилась картинка.
        let same_layout = layout.len() == self.tile_layout.len()
            && layout
                .iter()
                .zip(self.tile_layout.iter())
                .all(|(a, b)| a.0 == b.0 && a.1 == b.1 && a.2 == b.2 && a.3 == b.3);
        if same_layout {
            if let Some(model) = &self.tile_model {
                for (row, entry) in layout.iter().enumerate() {
                    if !self.tile_filled[row] {
                        if let Some(image) = self.images.get(&entry.0) {
                            model.set_row_data(
                                row,
                                TileItem {
                                    x: entry.1,
                                    y: entry.2,
                                    size: entry.3,
                                    source: image.clone(),
                                },
                            );
                            self.tile_filled[row] = true;
                        }
                    }
                }
            }
            return;
        }

        let mut rows = Vec::with_capacity(layout.len());
        let mut filled = Vec::with_capacity(layout.len());
        for entry in &layout {
            match self.images.get(&entry.0) {
                Some(image) => {
                    rows.push(TileItem {
                        x: entry.1,
                        y: entry.2,
                        size: entry.3,
                        source: image.clone(),
                    });
                    filled.push(true);
                }
                None => {
                    rows.push(TileItem {
                        x: entry.1,
                        y: entry.2,
                        size: entry.3,
                        source: self.empty_icon.clone(),
                    });
                    filled.push(false);
                }
            }
        }
        self.tile_layout = layout;
        self.tile_filled = filled;

        if let Some(ui) = self.ui.upgrade() {
            let api = ui.global::<MapApi>();
            match &self.tile_model {
                Some(model) => model.set_vec(rows),
                None => {
                    let model = Rc::new(VecModel::from(rows));
                    self.tile_model = Some(model.clone());
                    api.set_tiles(ModelRc::new(model));
                }
            }
        }
    }

    // ── Взаимодействие ──────────────────────────────────────────────────

    pub fn pan(&mut self, dx: f64, dy: f64) {
        if self.total[0] <= 0.0 || (dx == 0.0 && dy == 0.0) {
            return;
        }
        self.anim.active = false;
        self.close_popup();
        let scale = 2f64.powf(self.zoom);
        self.center[0] -= dx / scale;
        self.center[1] -= dy / scale;
        self.clamp_center();
        self.rebuild_tiles();
        self.rebuild_markers();
    }

    pub fn zoom_at(&mut self, delta: f64, fx: f64, fy: f64) {
        if self.total[0] <= 0.0 {
            return;
        }
        self.close_popup();
        let (vw, vh) = self.viewport_pair();
        let (fx, fy) = if fx < 0.0 { (vw / 2.0, vh / 2.0) } else { (fx, fy) };

        // Во время анимации считаем от её цели, чтобы колесо суммировалось.
        let (z0, c0) = if self.anim.active {
            (self.anim.to_zoom, self.anim.to_center)
        } else {
            (self.zoom, self.center)
        };
        let new_zoom = (z0 + delta).clamp(MIN_ZOOM, MAX_ZOOM);
        if (new_zoom - z0).abs() < 1e-9 {
            return;
        }

        let s0 = 2f64.powf(z0);
        let wx = c0[0] + (fx - vw / 2.0) / s0;
        let wy = c0[1] + (fy - vh / 2.0) / s0;
        let s1 = 2f64.powf(new_zoom);
        let center = [wx - (fx - vw / 2.0) / s1, wy - (fy - vh / 2.0) / s1];

        self.start_anim(center, new_zoom);
    }

    pub fn zoom_by(&mut self, delta: f64) {
        self.zoom_at(delta, -1.0, -1.0);
    }

    pub fn reset_view(&mut self) {
        if self.total[0] <= 0.0 {
            return;
        }
        self.close_popup();
        self.start_anim(self.markers_center, DEFAULT_ZOOM);
    }

    fn start_anim(&mut self, mut center: [f64; 2], zoom: f64) {
        if self.total[0] <= 0.0 {
            return;
        }
        let zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        center[0] = center[0].clamp(-self.origin[0], self.total[0] - self.origin[0]);
        center[1] = center[1].clamp(-self.origin[1], self.total[1] - self.origin[1]);
        self.anim = ViewAnim {
            active: true,
            t: 0.0,
            from_zoom: self.zoom,
            to_zoom: zoom,
            from_center: self.center,
            to_center: center,
        };
        // Первый кадр применяем сразу, чтобы отклик был мгновенным.
        self.step_anim();
    }

    fn step_anim(&mut self) {
        if !self.anim.active {
            return;
        }
        self.anim.t = (self.anim.t + 0.3).min(1.0);
        let t = self.anim.t as f64;
        // Плавное «smoothstep» замедление в конце.
        let e = t * t * (3.0 - 2.0 * t);
        self.zoom = self.anim.from_zoom + (self.anim.to_zoom - self.anim.from_zoom) * e;
        self.center = [
            self.anim.from_center[0] + (self.anim.to_center[0] - self.anim.from_center[0]) * e,
            self.anim.from_center[1] + (self.anim.to_center[1] - self.anim.from_center[1]) * e,
        ];
        if self.anim.t >= 1.0 {
            self.zoom = self.anim.to_zoom;
            self.center = self.anim.to_center;
            self.anim.active = false;
        }
        self.clamp_center();
        self.push_zoom();
        self.rebuild_tiles();
        self.rebuild_markers();
    }

    pub fn marker_clicked(&mut self, id: i32) {
        // Отрицательный id — кластер: приближаемся к его центру.
        if id < 0 {
            let index = (-(id as i64) - 1) as usize;
            if let Some(&[x, y]) = self.clusters.get(index) {
                self.close_popup();
                let zoom = (self.zoom + 2.0).clamp(MIN_ZOOM, MAX_ZOOM);
                self.start_anim([x, y], zoom);
            }
            return;
        }

        let Some(m) = self.markers.iter().find(|m| m.id == id as i64) else {
            return;
        };
        let (vw, vh) = self.viewport_pair();
        let scale = 2f64.powf(self.zoom);
        let sx = (m.x - self.center[0]) * scale + vw / 2.0;
        let sy = (m.y - self.center[1]) * scale + vh / 2.0;

        let name = name_of(&self.label_names, m.label_id, self.ru);
        let collected = self.collected.contains(&m.id);
        let details = if self.ru {
            format!("Координаты: {:.0} · {:.0}", m.x, m.y)
        } else {
            format!("Coordinates: {:.0} · {:.0}", m.x, m.y)
        };
        let icon = self
            .icon_images
            .get(&m.label_id)
            .cloned()
            .unwrap_or_else(|| self.empty_icon.clone());
        let has_icon = self.icon_images.contains_key(&m.label_id);

        if let Some(ui) = self.ui.upgrade() {
            ui.global::<MapApi>().set_popup(PopupInfo {
                visible: true,
                marker_id: m.id as i32,
                anchor_x: sx as f32,
                anchor_y: sy as f32,
                name: SharedString::from(name),
                details: SharedString::from(details),
                icon,
                has_icon,
                collected,
            });
        }
    }

    /// Центрировать карту на метке и приблизиться к ней.
    pub fn center_marker(&mut self, id: i32) {
        let Some((x, y)) = self
            .markers
            .iter()
            .find(|m| m.id == id as i64)
            .map(|m| (m.x, m.y))
        else {
            return;
        };
        self.anim.active = false;
        self.center = [x, y];
        self.zoom = (self.zoom + 1.5).clamp(MIN_ZOOM, MAX_ZOOM);
        self.clamp_center();
        self.push_zoom();
        self.rebuild_tiles();
        self.rebuild_markers();
        // Обновить карточку под новой позицией метки.
        self.marker_clicked(id);
    }

    /// Отметить/снять метку «собрано» (сохраняется локально).
    pub fn toggle_collected(&mut self, id: i32) {
        let id = id as i64;
        if !self.collected.remove(&id) {
            self.collected.insert(id);
        }
        save_collected(&self.collected);

        if let Some(ui) = self.ui.upgrade() {
            let api = ui.global::<MapApi>();
            let mut popup = api.get_popup();
            if popup.visible && popup.marker_id == id as i32 {
                popup.collected = self.collected.contains(&id);
                api.set_popup(popup);
            }
        }
        self.rebuild_markers();
    }

    /// Старт/отмена офлайн-загрузки всей карты.
    pub fn toggle_offline_download(&mut self) {
        if self.offline_total.is_some() {
            if let Some(tiles) = &self.tiles {
                tiles.cancel_prefetch();
            }
            self.offline_total = None;
            self.set_offline_ui(
                -1.0,
                if self.ru {
                    "Скачать офлайн-карту"
                } else {
                    "Download offline map"
                },
            );
            return;
        }

        let Some(tiles) = &self.tiles else { return };
        tiles.begin_prefetch();
        for z in self.tile_min_zoom..=self.tile_max_zoom {
            let level = 2f64.powi(z);
            let nx = (self.total[0] * level / 256.0).ceil() as i32;
            let ny = (self.total[1] * level / 256.0).ceil() as i32;
            for y in 0..ny {
                for x in 0..nx {
                    tiles.prefetch(TileKey { z, x, y });
                }
            }
        }
        let (_, total) = tiles.prefetch_progress();
        self.offline_total = Some(total);
    }

    fn set_offline_ui(&self, progress: f32, text: &str) {
        if let Some(ui) = self.ui.upgrade() {
            let api = ui.global::<MapApi>();
            api.set_offline_progress(progress);
            api.set_offline_text(SharedString::from(text));
        }
    }

    pub fn close_popup(&mut self) {
        if let Some(ui) = self.ui.upgrade() {
            let api = ui.global::<MapApi>();
            let mut popup = api.get_popup();
            if popup.visible {
                popup.visible = false;
                api.set_popup(popup);
            }
        }
    }

    pub fn select_group(&mut self, id: i32) {
        self.active_group = id as i64;
        self.rebuild_layer_groups();
    }

    pub fn toggle_group_enabled(&mut self, id: i32) {
        let id = id as i64;
        if let Some(children) = self.group_children.get(&id).cloned() {
            let all_enabled = children
                .iter()
                .all(|cid| self.enabled_labels.contains(cid));
            for cid in children {
                if all_enabled {
                    self.enabled_labels.remove(&cid);
                } else {
                    self.enabled_labels.insert(cid);
                }
            }
        }
        self.rebuild_layer_groups();
        self.rebuild_markers();
    }

    pub fn toggle_type(&mut self, id: i32) {
        let id = id as i64;
        if !self.enabled_labels.remove(&id) {
            self.enabled_labels.insert(id);
        }
        self.rebuild_layer_groups();
        self.rebuild_markers();
    }

    pub fn reset_filters(&mut self) {
        self.enabled_labels = self.label_group.keys().copied().collect();
        self.search.clear();
        self.search_filter = None;
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<MapApi>()
                .set_search_text(SharedString::default());
        }
        self.rebuild_layer_groups();
        self.rebuild_markers();
    }

    pub fn search(&mut self, text: String) {
        self.search = text;
        self.search_filter = if self.search.trim().is_empty() {
            None
        } else {
            let needle = self.search.to_lowercase();
            let ids: HashSet<i64> = self
                .label_names
                .iter()
                .filter(|(_, names)| {
                    let name = if self.ru { &names.0 } else { &names.1 };
                    name.to_lowercase().contains(&needle)
                })
                .map(|(&id, _)| id)
                .collect();
            Some(ids)
        };
        self.rebuild_layer_groups();
        self.rebuild_markers();
    }

    pub fn toggle_language(&mut self) {
        self.ru = !self.ru;
        self.refresh_names();
        if let Some(ui) = self.ui.upgrade() {
            ui.set_ru(self.ru);
        }
        if self.offline_total.is_none() {
            self.set_offline_ui(
                -1.0,
                if self.ru {
                    "Скачать офлайн-карту"
                } else {
                    "Download offline map"
                },
            );
        }
        self.close_popup();
        let text = std::mem::take(&mut self.search);
        self.search(text);
    }

    // ── Вспомогательное ─────────────────────────────────────────────────

    fn matches_query(&self, name: &str) -> bool {
        if self.search.trim().is_empty() {
            return true;
        }
        name.to_lowercase()
            .contains(&self.search.trim().to_lowercase())
    }

    fn viewport_pair(&self) -> (f64, f64) {
        self.ui
            .upgrade()
            .map(|ui| {
                (
                    ui.get_map_viewport_width() as f64,
                    ui.get_map_viewport_height() as f64,
                )
            })
            .unwrap_or((800.0, 600.0))
    }

    fn viewport(&self) -> [f64; 2] {
        self.viewport_pair().into()
    }

    fn clamp_center(&mut self) {
        let min_x = -self.origin[0];
        let max_x = self.total[0] - self.origin[0];
        let min_y = -self.origin[1];
        let max_y = self.total[1] - self.origin[1];
        self.center[0] = self.center[0].clamp(min_x, max_x);
        self.center[1] = self.center[1].clamp(min_y, max_y);
    }

    fn push_zoom(&self) {
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<MapApi>().set_zoom_level(self.zoom as f32);
        }
    }

    fn update_status(&mut self) {
        let scale = 2f64.powf(self.zoom);
        let text = if self.ru {
            format!("{:.0}% · маркеров: {}", scale * 100.0, self.visible_markers)
        } else {
            format!("{:.0}% · markers: {}", scale * 100.0, self.visible_markers)
        };
        if text != self.last_status {
            self.last_status = text.clone();
            self.set_status(&text);
        }
    }

    fn set_status(&self, text: &str) {
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<MapApi>()
                .set_status_text(SharedString::from(text));
        }
    }

    fn set_loading(&self, loading: bool) {
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<MapApi>().set_loading(loading);
        }
    }
}

fn name_of(names: &HashMap<i64, (String, String)>, id: i64, ru: bool) -> String {
    names
        .get(&id)
        .map(|n| if ru { n.0.clone() } else { n.1.clone() })
        .unwrap_or_default()
}

fn hex_color(hex: &str) -> Color {
    let h = hex.trim_start_matches('#');
    let parse = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).unwrap_or(255);
    if h.len() >= 6 {
        Color::from_rgb_u8(parse(0), parse(2), parse(4))
    } else {
        Color::from_rgb_u8(255, 255, 255)
    }
}

fn format_count(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push('\u{2009}');
        }
        out.push(ch);
    }
    out
}

fn collected_path() -> std::path::PathBuf {
    hoyolab::cache_dir().join("collected.json")
}

fn load_collected() -> HashSet<i64> {
    fs::read(collected_path())
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<i64>>(&bytes).ok())
        .map(|ids| ids.into_iter().collect())
        .unwrap_or_default()
}

fn save_collected(collected: &HashSet<i64>) {
    let ids: Vec<i64> = collected.iter().copied().collect();
    if let Ok(bytes) = serde_json::to_vec(&ids) {
        let _ = fs::write(collected_path(), bytes);
    }
}
