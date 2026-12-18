//! Компактный бинарный кэш для тяжёлых JSON-данных (точек карты, достижений).
//!
//! Первый запуск разбирает исходный JSON и рядом кладёт бинарный файл; дальше
//! данные читаются из него. Кэш инвалидируется по размеру и дате изменения
//! исходника (или по хэшу для вшитых в бинарник данных), поэтому устаревшие
//! файлы не используются. Любая ошибка чтения кэша означает обычный разбор
//! JSON — офлайн-режим и fallback сохраняются.

use std::{fs, path::Path, time::UNIX_EPOCH};

/// Откуда пришли данные: файл на диске или вшитая строка.
pub const KIND_FILE: u8 = 1;
pub const KIND_EMBEDDED: u8 = 2;

/// Признак версии исходных данных для инвалидации кэша.
#[derive(Clone, Copy)]
pub struct Stamp {
    kind: u8,
    len: u64,
    tag: u64,
}

impl Stamp {
    /// Размер + время изменения файла (наносекунды).
    pub fn for_file(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        let mtime = meta
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_nanos() as u64;
        Some(Self {
            kind: KIND_FILE,
            len: meta.len(),
            tag: mtime,
        })
    }

    /// Размер + хэш содержимого (для встроенных данных).
    pub fn for_bytes(kind: u8, bytes: &[u8]) -> Self {
        Self {
            kind,
            len: bytes.len() as u64,
            tag: fnv1a(bytes),
        }
    }
}

pub fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Прочитать бинарный кэш, если он есть и соответствует штампу источника.
pub fn load<T>(
    path: &Path,
    magic: &[u8; 8],
    stamp: Stamp,
    read: impl FnOnce(&mut Reader<'_>) -> Option<T>,
) -> Option<T> {
    let bytes = fs::read(path).ok()?;
    let mut r = Reader::new(&bytes);
    if r.take(8)? != magic {
        return None;
    }
    if r.u8()? != stamp.kind || r.u64()? != stamp.len || r.u64()? != stamp.tag {
        return None;
    }
    read(&mut r)
}

/// Записать бинарный кэш (атомарно: временный файл + переименование).
pub fn save(path: &Path, magic: &[u8; 8], stamp: Stamp, write: impl FnOnce(&mut Writer)) {
    let mut w = Writer::default();
    w.bytes(magic);
    w.u8(stamp.kind);
    w.u64(stamp.len);
    w.u64(stamp.tag);
    write(&mut w);

    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("tmp");
    if fs::write(&tmp, w.finish()).is_ok() {
        let _ = fs::rename(&tmp, path);
    }
}

// ── Низкоуровневые чтение/запись ────────────────────────────────────────────

#[derive(Default)]
pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    pub fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    pub fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn f64(&mut self, v: f64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn bytes(&mut self, v: &[u8]) {
        self.buf.extend_from_slice(v);
    }
    /// Строка: длина u32 + UTF-8.
    pub fn str(&mut self, v: &str) {
        self.u32(v.len() as u32);
        self.buf.extend_from_slice(v.as_bytes());
    }
    pub fn finish(self) -> Vec<u8> {
        self.buf
    }
}

pub struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }
    pub fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let slice = self.bytes.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }
    pub fn u8(&mut self) -> Option<u8> {
        Some(*self.take(1)?.first()?)
    }
    pub fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    pub fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    pub fn i64(&mut self) -> Option<i64> {
        Some(i64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    pub fn f64(&mut self) -> Option<f64> {
        Some(f64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    pub fn str(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        String::from_utf8(self.take(len)?.to_vec()).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAGIC: &[u8; 8] = b"EITEST\0\0";

    #[test]
    fn roundtrip_and_invalidation() {
        let dir = std::env::temp_dir().join("easyimpact_cache_test");
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("test.bin");
        let _ = fs::remove_file(&path);

        let stamp = Stamp {
            kind: KIND_EMBEDDED,
            len: 10,
            tag: 42,
        };
        // Пустой кэш.
        assert!(load(&path, MAGIC, stamp, |r| r.u32()).is_none());

        save(&path, MAGIC, stamp, |w| {
            w.u32(7);
            w.str("привет");
            w.f64(1.5);
        });
        let hit = load(&path, MAGIC, stamp, |r| {
            Some((r.u32()?, r.str()?, r.f64()?))
        });
        assert_eq!(hit, Some((7, "привет".to_string(), 1.5)));

        // Изменился штамп источника — кэш не используется.
        let other = Stamp {
            kind: KIND_EMBEDDED,
            len: 10,
            tag: 43,
        };
        assert!(load(&path, MAGIC, other, |r| r.u32()).is_none());
        // Другая сигнатура формата — тоже.
        assert!(load(&path, b"OTHER\0\0\0", stamp, |r| r.u32()).is_none());

        let _ = fs::remove_file(&path);
    }
}
