//! Простой LRU-кэш с ограничением размера.
//!
//! Нужен для кэшей картинок (тайлы/иконки): без ограничения память растёт
//! всё время, пока пользователь двигает карту.

use std::{
    collections::{BTreeMap, HashMap},
    hash::Hash,
};

pub struct LruCache<K: Eq + Hash + Clone, V> {
    capacity: usize,
    tick: u64,
    entries: HashMap<K, (V, u64)>,
    /// Возраст записи -> ключ: самая старая запись первая.
    order: BTreeMap<u64, K>,
}

impl<K: Eq + Hash + Clone, V> LruCache<K, V> {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            tick: 0,
            entries: HashMap::new(),
            order: BTreeMap::new(),
        }
    }

    fn touch(&mut self, key: &K) {
        self.tick += 1;
        let tick = self.tick;
        if let Some((_, old)) = self.entries.get_mut(key) {
            self.order.remove(old);
            *old = tick;
            self.order.insert(tick, key.clone());
        }
    }

    /// Достать значение и отметить его как недавно использованное.
    pub fn get(&mut self, key: &K) -> Option<&V> {
        if self.entries.contains_key(key) {
            self.touch(key);
        }
        self.entries.get(key).map(|(value, _)| value)
    }

    /// Проверить наличие без изменения порядка (для отрисовки).
    pub fn contains(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    /// Вставить значение. Возвращает вытесненные ключи (их нужно освободить
    /// в источнике, чтобы их можно было запросить снова).
    pub fn insert(&mut self, key: K, value: V) -> Vec<K> {        self.tick += 1;
        let tick = self.tick;
        if let Some((_, old)) = self.entries.insert(key.clone(), (value, tick)) {
            self.order.remove(&old);
        }
        self.order.insert(tick, key);

        let mut evicted = Vec::new();
        while self.entries.len() > self.capacity {
            let Some((&oldest, _)) = self.order.iter().next() else {
                break;
            };
            let Some(key) = self.order.remove(&oldest) else {
                break;
            };
            if self.entries.remove(&key).is_some() {
                evicted.push(key);
            }
        }
        evicted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn len<K: Eq + Hash + Clone, V>(cache: &LruCache<K, V>) -> usize {
        cache.entries.len()
    }

    #[test]
    fn evicts_least_recently_used() {
        let mut cache = LruCache::new(2);
        assert!(cache.insert("a", 1).is_empty());
        assert!(cache.insert("b", 2).is_empty());
        // Обращение к "a" делает "b" самым старым.
        assert_eq!(cache.get(&"a"), Some(&1));
        let evicted = cache.insert("c", 3);
        assert_eq!(evicted, vec!["b"]);
        assert!(cache.contains(&"a"));
        assert!(cache.contains(&"c"));
        assert!(!cache.contains(&"b"));
        assert_eq!(len(&cache), 2);
    }

    #[test]
    fn reinsert_updates_value_without_duplicate() {
        let mut cache = LruCache::new(2);
        cache.insert(1, "one");
        cache.insert(2, "two");
        let evicted = cache.insert(1, "uno");
        assert!(evicted.is_empty());
        assert_eq!(cache.get(&1), Some(&"uno"));
        assert_eq!(len(&cache), 2);
    }
}
