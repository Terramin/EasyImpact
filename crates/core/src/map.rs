//! Модели интерактивной карты.
//!
//! Координаты маркеров хранятся в «мировом» пространстве карты:
//! нормализованный квадрат `[0, 1] x [0, 1]`, где `(0, 0)` — левый верхний
//! угол полного изображения карты. Это не зависит от источника данных
//! (Hoyolab, community-датасеты) и разрешения тайлов.

use serde::{Deserialize, Serialize};

/// Категория маркеров (сундуки, телепорты, ресурсы и т.д.).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarkerCategory {
    pub id: String,
    /// Название на русском и английском.
    pub name_ru: String,
    pub name_en: String,
    /// Цвет-акцент категории в UI (hex, `#RRGGBB`).
    pub color: String,
}

/// Одна отметка на карте.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MapMarker {
    pub id: i64,
    /// Позиция в нормализованных координатах карты.
    pub x: f64,
    pub y: f64,
    pub category_id: String,
    pub label_ru: Option<String>,
    pub label_en: Option<String>,
}

/// Регион/область карты (Монштадт, Ли Юэ, Инадзума, ...).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MapRegion {
    pub id: i64,
    pub name_ru: String,
    pub name_en: String,
}

/// Набор данных одной карты: тайлы + маркеры.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MapDataset {
    pub regions: Vec<MapRegion>,
    pub categories: Vec<MarkerCategory>,
    pub markers: Vec<MapMarker>,
}
