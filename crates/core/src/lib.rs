//! Доменная логика EasyImpact: модели карты, достижений и общие типы.

pub mod map;

pub use map::*;

/// Идентификаторы поддерживаемых игр. Пока только Genshin Impact,
/// но структура заложена под расширение (HSR, ZZZ и т.д.).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Game {
    Genshin,
}
