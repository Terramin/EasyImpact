# EasyImpact

[![ci](https://github.com/Terramin/EasyImpact/actions/workflows/ci.yml/badge.svg)](https://github.com/Terramin/EasyImpact/actions/workflows/ci.yml)
[![release](https://github.com/Terramin/EasyImpact/actions/workflows/release.yml/badge.svg)](https://github.com/Terramin/EasyImpact/actions/workflows/release.yml)
[![license: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue.svg)](LICENSE)

Универсальный компаньон для Genshin Impact: интерактивная карта Тейвата и трекер достижений с распознаванием по кадрам игры.

Фанатский проект, не связан с HoYoverse. Все ассеты Genshin Impact принадлежат HoYoverse.

## Скачать

Готовые сборки для Windows: [Releases](https://github.com/Terramin/EasyImpact/releases).

## Стек

- **Rust** (edition 2024)
- **Slint 1.19** — нативный кроссплатформенный UI (Windows / Linux / macOS / Android), без WebView
- Захват экрана/окна — `xcap`
- OCR — встроенный движок Windows (`Windows.Media.Ocr`) напрямую через WinRT
- RTMP-поток (опционально) — `ffmpeg`, если установлен

## Возможности

**Карта**
- Тайлы официальной интерактивной карты Hoyolab, зумы −4…0, панорамирование, зум колесом/кнопками/двойным кликом.
- Маркеры с официальными иконками, кластеризация близких точек, размер иконок по зуму.
- Меню меток: типы слева, сетка иконок справа, поиск, фильтры, RU/EN, сброс.
- Попап метки, отметка «собрано» (сохраняется локально).
- Офлайн-набор ассетов: все тайлы, иконки и JSON (`data/offline/`), приложение читает его первым.

**Достижения**
- 1607 достижений, 75 категорий, этапы, RU/EN, примогемы, тир по звёздам.
- Прогресс по этапам, фильтры, поиск по всем категориям, прогресс-бары.
- Карточка достижения: все этапы с описаниями и наградами, отметка отдельного этапа.
- База вшита в бинарник; более свежую можно положить в `data/offline/achievements.json`.

**Компьютерное зрение**
- Захват экрана или окна игры с оверлеем «● REC» (таймер, стоп) поверх всех окон.
- Проверка, что кадр — экран достижений (или всплывашка «Достижение достигнуто»), сопоставление названий на RU/EN, учёт штампов «Выполнено» рядом со строкой.
- Число пройденных этапов читается по ярким звёздам на медали строки; незавершённые строки с частичным прогрессом тоже учитываются.
- Сканирование папки `data/cv-samples/achievements` с прогрессом (кадр N из M, найдено K) и отменой.

## Сборка

```bash
cargo build      # десктоп
cargo run
cargo test       # тесты (OCR-тесты пропускаются, если движок OCR недоступен)
```

Android: потребуется Android SDK/NDK и `cargo-apk` (позже).

Релиз собирается CI при пуше тега `v*` (`.github/workflows/release.yml`): Windows-бинарник упаковывается в zip и прикрепляется к GitHub Release.

## Данные и утилиты

- Карта: публичное API Hoyolab `https://sg-public-api.hoyolab.com/common/map_user/ys_obc`
- Тайлы: `https://act-webstatic.hoyoverse.com/map_manage/map/{map}/{version}/{x}_{y}_{P|N}{z}.png`
- Достижения: [theBowja/genshin-db](https://github.com/theBowja/genshin-db) → `python tools/build_achievements.py <genshin-db> crates/app/assets/achievements.json`
- Офлайн-ассеты: `cargo run --example offline_assets`
- OCR: встроенный `Windows.Media.Ocr` (WinRT), язык берётся из профиля Windows

## Структура

```
crates/app/ui/       Slint-интерфейс (карта, достижения, тема)
crates/app/src/      Rust: контроллеры, тайлы, иконки, CV, захват
crates/core/         доменные модели
data/offline/        офлайн-ассеты карты
data/cv-samples/     скриншоты для калибровки CV
tools/               скрипты сборки данных
.github/workflows/   CI и релиз
```

## Лицензия

Код проекта распространяется под [GNU General Public License v3](LICENSE) или более поздней версией
(GPL-3.0-or-later).

Ассеты и материалы Genshin Impact (иконки, тайлы карты, скриншоты игры) принадлежат HoYoverse
и под GPL не попадают: проект фанатский и не связан с HoYoverse.
