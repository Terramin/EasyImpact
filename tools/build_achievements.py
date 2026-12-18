# -*- coding: utf-8 -*-
"""Собирает единый data-файл достижений из клона theBowja/genshin-db.

Каждый этап достижения (stage1..stage3) становится отдельной записью,
как в игре. Тир (звёзды) определяется по награде примогемами.

Запуск: python tools/build_achievements.py <path-to-genshin-db> <output.json>
"""

import json
import re
import sys
from pathlib import Path

LANGS = {"en": "English", "ru": "Russian"}

# Игровые заглушки вида #{M#Хозяин}{F#Хозяйка} -> берём мужской вариант.
PLACEHOLDER = re.compile(r"#\{M#([^}]*)\}\{F#[^}]*\}")
ROMAN = {1: "I", 2: "II", 3: "III", 4: "IV", 5: "V"}


def clean(text: str) -> str:
    if not text:
        return text
    return PLACEHOLDER.sub(r"\1", text)


def tier_for_primo(primo: int) -> int:
    if primo <= 5:
        return 1
    if primo <= 10:
        return 2
    return 3


def load_lang(root: Path, lang_dir: str) -> dict:
    folder = root / "src" / "data" / lang_dir / "achievements"
    data = {}
    for path in folder.glob("*.json"):
        with open(path, encoding="utf-8") as fh:
            data[path.stem] = json.load(fh)
    return data


def main() -> None:
    root = Path(sys.argv[1])
    out = Path(sys.argv[2])

    data = {code: load_lang(root, name) for code, name in LANGS.items()}
    en, ru = data["en"], data["ru"]

    categories = {}
    achievements = []

    for key, item in en.items():
        other = ru.get(key, {})
        group_id = item.get("achievementGroupId", 0)
        group_en = item.get("achievementGroupName", "")
        group_ru = other.get("achievementGroupName", group_en)
        categories.setdefault(
            group_id, {"id": group_id, "name_en": group_en, "name_ru": group_ru}
        )

        ids = item.get("id", [0])
        stages = item.get("stages", 1)
        base_en = clean(item.get("name", ""))
        base_ru = clean(other.get("name", ""))

        stage_list = []
        for stage in range(1, stages + 1):
            stage_en = item.get(f"stage{stage}", {})
            stage_ru = other.get(f"stage{stage}", {})
            reward = stage_en.get("reward") or {}
            primo = reward.get("count", 0) if reward.get("name") == "Primogem" else 0
            stage_list.append(
                {
                    "id": ids[stage - 1] if stage - 1 < len(ids) else ids[0],
                    "desc_en": clean(stage_en.get("description", "")),
                    "desc_ru": clean(stage_ru.get("description", "")),
                    "primo": primo,
                    "tier": tier_for_primo(primo),
                }
            )

        achievements.append(
            {
                "id": ids[0],
                "category_id": group_id,
                "name_en": base_en,
                "name_ru": base_ru,
                "order": item.get("sortOrder", 0),
                "stages": stage_list,
            }
        )
    achievements.sort(key=lambda a: (a["category_id"], a["order"], a["id"]))
    result = {
        "categories": sorted(categories.values(), key=lambda c: c["id"]),
        "achievements": achievements,
    }
    out.parent.mkdir(parents=True, exist_ok=True)
    with open(out, "w", encoding="utf-8") as fh:
        json.dump(result, fh, ensure_ascii=False, separators=(",", ":"))
    print(
        f"saved {out}: {len(achievements)} achievement stages, "
        f"{len(categories)} categories, {out.stat().st_size // 1024} KiB"
    )


if __name__ == "__main__":
    main()
