# coding: utf-8
"""从官方 `TurnBasedGameData` 提取轻量中文名称字典，供后端与纯静态前端共享。

用法：
    python -m server.textmap --output web/src/generated/hsr-dict.json
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
from typing import Any, Dict, Iterable, Mapping, Optional

from simulator.vm.stage_data_loader import CHALLENGE_STAGE_TABLE_SPECS

_ROOT_DIR = Path(__file__).resolve().parent.parent
_DATA_DIR = _ROOT_DIR / "data" / "TurnBasedGameData"
_EXCEL_DIR = _DATA_DIR / "ExcelOutput"
_TEXTMAP_CHS = _DATA_DIR / "TextMap" / "TextMapCHS.json"
_CACHE_PATH = _ROOT_DIR / ".cache" / "hsr_textmap_dict_v3.json"

_TAG_RE = re.compile(r"</?(?:unbreak|color|i|b|u|size|sprite)[^>]*>", re.IGNORECASE)

_PATH_MAP: Dict[str, str] = {
    "Warrior": "毁灭",
    "Rogue": "巡猎",
    "Mage": "智识",
    "Shaman": "同谐",
    "Warlock": "虚无",
    "Knight": "存护",
    "Priest": "丰饶",
    "Memory": "记忆",
    "Remembrance": "记忆",
    "Elation": "欢愉",
}

_ELEMENT_MAP: Dict[str, str] = {
    "Physical": "物理",
    "Fire": "火",
    "Ice": "冰",
    "Thunder": "雷",
    "Lightning": "雷",
    "Wind": "风",
    "Quantum": "量子",
    "Imaginary": "虚数",
}

_RARITY_INT_MAP: Dict[str, int] = {
    "CombatPowerAvatarRarityType5": 5,
    "CombatPowerAvatarRarityType4": 4,
    "CombatPowerLightconeRarity5": 5,
    "CombatPowerLightconeRarity4": 4,
    "CombatPowerLightconeRarity3": 3,
}


def _clean_text(val: Any) -> str:
    if not val:
        return ""
    s = _TAG_RE.sub("", str(val)).strip()
    return s


def _resolve_hash(textmap: Mapping[str, str], field_val: Any) -> str:
    if field_val is None:
        return ""
    if isinstance(field_val, Mapping):
        h = field_val.get("Hash")
        if h is None:
            return ""
        key = str(h)
    else:
        key = str(field_val)
    raw = textmap.get(key)
    if not raw:
        return ""
    return _clean_text(raw)


def _read_json_list(path: Path) -> Iterable[Dict[str, Any]]:
    if not path.exists():
        return ()
    with path.open("r", encoding="utf-8") as fh:
        data = json.load(fh)
    return data if isinstance(data, list) else ()


def _first_nonempty(*vals: str) -> str:
    for v in vals:
        if v:
            return v
    return ""


def build_textmap_dict(*, force_rebuild: bool = False) -> Dict[str, Any]:
    """从官方 ExcelOutput + TextMapCHS 生成或读取缓存的轻量中文索引字典。"""
    if not force_rebuild and _CACHE_PATH.exists() and _TEXTMAP_CHS.exists():
        if _CACHE_PATH.stat().st_mtime >= _TEXTMAP_CHS.stat().st_mtime:
            try:
                with _CACHE_PATH.open("r", encoding="utf-8") as fh:
                    return json.load(fh)
            except Exception:
                pass

    textmap: Dict[str, str] = {}
    if _TEXTMAP_CHS.exists():
        with _TEXTMAP_CHS.open("r", encoding="utf-8") as fh:
            raw_tm = json.load(fh)
        if isinstance(raw_tm, dict):
            textmap = raw_tm

    avatars: Dict[str, Dict[str, Any]] = {}
    for row in _read_json_list(_EXCEL_DIR / "AvatarConfig.json"):
        aid = int(row.get("AvatarID") or 0)
        if aid <= 0:
            continue
        name = _resolve_hash(textmap, row.get("AvatarName"))
        if aid in (8001, 8002, 8003, 8004, 8005, 8006, 8007, 8008) or name == "{NICKNAME}":
            full = _resolve_hash(textmap, row.get("AvatarFullName"))
            elem_cn = _ELEMENT_MAP.get(str(row.get("DamageType") or ""), "")
            path_cn = _PATH_MAP.get(str(row.get("AvatarBaseType") or ""), "")
            name = full if (full and full != "{NICKNAME}") else f"开拓者·{path_cn or elem_cn or aid}"
        if not name:
            continue
        avatars[str(aid)] = {
            "name": name,
            "element": str(row.get("DamageType") or "Physical"),
            "path": str(row.get("AvatarBaseType") or "Warrior"),
            "rarity": _RARITY_INT_MAP.get(str(row.get("Rarity") or ""), 5),
        }

    light_cones: Dict[str, Dict[str, Any]] = {}
    for row in _read_json_list(_EXCEL_DIR / "EquipmentConfig.json"):
        eid = int(row.get("EquipmentID") or 0)
        if eid <= 0:
            continue
        name = _resolve_hash(textmap, row.get("EquipmentName"))
        if not name:
            continue
        light_cones[str(eid)] = {
            "name": name,
            "path": str(row.get("AvatarBaseType") or ""),
            "rarity": _RARITY_INT_MAP.get(str(row.get("Rarity") or ""), 4),
        }

    relic_sets: Dict[str, Dict[str, str]] = {}
    for row in _read_json_list(_EXCEL_DIR / "RelicSetConfig.json"):
        sid = int(row.get("SetID") or 0)
        if sid <= 0:
            continue
        name = _resolve_hash(textmap, row.get("SetName"))
        if name:
            relic_sets[str(sid)] = {"name": name}

    challenge_names: Dict[int, str] = {}
    for row in _read_json_list(_EXCEL_DIR / "ChallengeMazeConfig.json"):
        cid = int(row.get("ID") or 0)
        cname = _resolve_hash(textmap, row.get("Name"))
        if not cname:
            continue
        for key in ("EventIDList1", "EventIDList2"):
            for st_id in row.get(key) or ():
                if isinstance(st_id, int) and st_id > 0:
                    challenge_names.setdefault(st_id, cname)

    stage_modes: Dict[int, str] = {}
    for fn, ev_keys, mode in CHALLENGE_STAGE_TABLE_SPECS:
        for row in _read_json_list(_EXCEL_DIR / fn):
            for key in ev_keys:
                for st_id in row.get(key) or ():
                    if isinstance(st_id, int) and st_id > 0:
                        stage_modes.setdefault(st_id, mode)

    stages: Dict[str, Dict[str, str]] = {}
    for row in _read_json_list(_EXCEL_DIR / "StageConfig.json"):
        sid = int(row.get("StageID") or 0)
        if sid <= 0:
            continue
        raw_name = _resolve_hash(textmap, row.get("StageName"))
        ch_name = challenge_names.get(sid, "")
        name = _first_nonempty(ch_name if (ch_name and (not raw_name or raw_name.isdigit() or len(raw_name) <= 3)) else "", raw_name, ch_name)
        mode = stage_modes.get(sid)
        if mode is None and str(row.get("StageType") or "") == "Challenge":
            has_inf = any(
                isinstance(e, Mapping)
                and e.get("BFLIFKBEOPJ") == "_StageInfiniteGroup"
                and str(e.get("MNDFOPKBHKP") or "").strip() != ""
                for e in (row.get("StageConfigData") or ())
            )
            if not has_inf:
                mode = "MoC"
        if name or (mode and mode != "Other"):
            entry: Dict[str, str] = {"name": name or f"关卡 {sid}"}
            if mode and mode != "Other":
                entry["mode"] = mode
            stages[str(sid)] = entry

    monsters: Dict[str, Dict[str, str]] = {}
    for row in _read_json_list(_EXCEL_DIR / "MonsterConfig.json"):
        mid = int(row.get("MonsterID") or 0)
        if mid <= 0:
            continue
        name = _resolve_hash(textmap, row.get("MonsterName"))
        if name:
            monsters[str(mid)] = {"name": name}

    skills: Dict[str, Dict[str, str]] = {}
    for fname in ("AvatarSkillConfig.json", "AvatarServantSkillConfig.json"):
        for row in _read_json_list(_EXCEL_DIR / fname):
            sk_id = int(row.get("SkillID") or 0)
            if sk_id <= 0 or str(sk_id) in skills:
                continue
            sk_name = _resolve_hash(textmap, row.get("SkillName"))
            sk_type = _resolve_hash(textmap, row.get("SkillTypeDesc"))
            sk_effect = str(row.get("SkillEffect") or "").strip()
            sk_tag = _resolve_hash(textmap, row.get("SkillTag"))
            if sk_name:
                entry: Dict[str, str] = {"name": sk_name}
                if sk_type:
                    entry["type"] = sk_type
                if sk_effect:
                    entry["effect"] = sk_effect
                if sk_tag:
                    entry["tag"] = sk_tag
                skills[str(sk_id)] = entry

    statuses: Dict[str, Dict[str, str]] = {}
    for row in _read_json_list(_EXCEL_DIR / "StatusConfig.json"):
        mod_name = str(row.get("ModifierName") or "").strip()
        if not mod_name or mod_name in statuses:
            continue
        st_name = _resolve_hash(textmap, row.get("StatusName"))
        if not st_name:
            continue
        st_type = str(row.get("StatusType") or "Other").strip() or "Other"
        statuses[mod_name] = {"name": st_name, "type": st_type}

    maze_buffs: Dict[str, Dict[str, str]] = {}
    for row in _read_json_list(_EXCEL_DIR / "MazeBuff.json"):
        bid = int(row.get("ID") or 0)
        if bid <= 0 or str(bid) in maze_buffs:
            continue
        bname = _resolve_hash(textmap, row.get("BuffName"))
        if bname:
            maze_buffs[str(bid)] = {"name": bname}

    out: Dict[str, Any] = {
        "avatars": avatars,
        "light_cones": light_cones,
        "relic_sets": relic_sets,
        "stages": stages,
        "monsters": monsters,
        "skills": skills,
        "statuses": statuses,
        "maze_buffs": maze_buffs,
    }
    _CACHE_PATH.parent.mkdir(parents=True, exist_ok=True)
    with _CACHE_PATH.open("w", encoding="utf-8") as fh:
        json.dump(out, fh, ensure_ascii=False, separators=(",", ":"))
    return out


_MEM_DICT: Optional[Dict[str, Any]] = None


def get_textmap_dict() -> Dict[str, Any]:
    global _MEM_DICT
    if _MEM_DICT is None:
        _MEM_DICT = build_textmap_dict()
    return _MEM_DICT


def main(argv: Optional[list[str]] = None) -> None:
    parser = argparse.ArgumentParser(description="导出轻量官方中文名称字典 JSON")
    parser.add_argument(
        "--output",
        default=str(_ROOT_DIR / "web" / "src" / "generated" / "hsr-dict.json"),
        help="输出 JSON 路径",
    )
    parser.add_argument("--force", action="store_true", help="忽略缓存强制重建")
    args = parser.parse_args(argv)

    data = build_textmap_dict(force_rebuild=args.force)
    out_path = Path(args.output)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    with out_path.open("w", encoding="utf-8") as fh:
        json.dump(data, fh, ensure_ascii=False, separators=(",", ":"))
    size_kb = out_path.stat().st_size / 1024.0
    print(
        f"已写入 {out_path} ({size_kb:.1f} KB) | "
        f"avatars={len(data['avatars'])}, light_cones={len(data['light_cones'])}, "
        f"relic_sets={len(data['relic_sets'])}, stages={len(data['stages'])}, "
        f"monsters={len(data['monsters'])}, skills={len(data['skills'])}, "
        f"statuses={len(data.get('statuses', {}))}, maze_buffs={len(data['maze_buffs'])}"
    )


if __name__ == "__main__":
    main()
