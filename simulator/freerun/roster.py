# coding: utf-8
"""Free-Run 角色库与配装调整模块（直接消费 V2 日志战前面板 + 光锥/词条差分）。

职责：
1. 从 `battle_logs/` 中的 V2 Veritas JSONL 首部提取完整 `team_pre_battle` / `pre_battle_team` 角色面板；
2. 支持在此真实面板基础上无误差地做光锥替换/叠影变更（白值 + 命途受限常驻被动增量）与词条增量（`stat_deltas`）；
3. 当指定角色不在 V2 日志库或显式关闭 V2 面板时，无缝回退到 `CharacterDB`；
4. 严格不导入 `simulator.golden`、`simulator.plugins` 或 `simulator.vm.reconcile`。
"""
from __future__ import annotations

from copy import deepcopy
from dataclasses import dataclass, field
import json
import os
from pathlib import Path
from typing import Any, Dict, Iterable, List, Mapping, Optional, Sequence, Tuple, Union

from simulator.db.character_db import CharacterDB
from simulator.db.tables import get_avatar_base_stats, get_lightcone_stats, infer_min_promotion
from simulator.entity import Entity
from simulator.vm.factory import (
    DEFAULT_CHAR_DB_PATH,
    apply_pre_battle_panel,
    build_vm_entity,
    has_complete_pre_battle_panel,
    resolve_vm_uid,
)
from simulator.vm.loader import GameDataLoader


def _norm_name(name: str) -> str:
    return (
        str(name or "")
        .replace("•", "")
        .replace("·", "")
        .replace(".", "")
        .replace(" ", "")
        .lower()
    )


# _PROP_META / lc_passive 键 -> V2 panel_stats 字段名映射
_PASSIVE_TO_PANEL_STATS: Mapping[str, Tuple[str, ...]] = {
    "hp_pct": ("HPAddedRatio",),
    "atk_pct": ("AttackAddedRatio",),
    "def_pct": ("DefenceAddedRatio",),
    "spd_pct": ("SpeedAddedRatio",),
    "spd": ("SpeedDelta",),
    "flat_hp": ("HPDelta",),
    "flat_atk": ("AttackDelta",),
    "flat_def": ("DefenceDelta",),
    "crit_rate": ("CriticalChance", "CriticalChanceBase"),
    "crit_dmg": ("CriticalDamage", "CriticalDamageBase"),
    "break_effect": ("BreakDamageAddedRatio", "BreakDamageAddedRatioBase"),
    "ehr": ("StatusProbability", "StatusProbabilityBase"),
    "res": ("StatusResistance", "StatusResistanceBase"),
    "err": ("SPRatio", "SPRatioBase"),
    "outgoing_healing": ("HealRatio",),
    "dmg_boost": ("AllDamageTypeAddedRatio",),
    "elation_dmg": ("ElationDamageAddedRatio",),
    "physical_dmg": ("PhysicalAddedRatio",),
    "fire_dmg": ("FireAddedRatio",),
    "ice_dmg": ("IceAddedRatio",),
    "lightning_dmg": ("ThunderAddedRatio",),
    "wind_dmg": ("WindAddedRatio",),
    "quantum_dmg": ("QuantumAddedRatio",),
    "imaginary_dmg": ("ImaginaryAddedRatio",),
}

_STAT_DELTA_ATTR_MAP: Mapping[str, str] = {
    "flat_hp": "base_max_hp",
    "flat_atk": "base_atk",
    "flat_def": "base_def",
    "spd": "base_speed",
    "crit_rate": "base_crit_rate",
    "crit_dmg": "base_crit_dmg",
    "break_effect": "base_break_effect",
    "err": "base_err",
    "ehr": "base_effect_hit_rate",
    "res": "base_effect_res",
    "dmg_boost": "base_dmg_boost",
    "elem_dmg_boost": "base_elem_dmg_boost",
    "elation": "base_elation",
    "outgoing_healing": "base_outgoing_healing",
}


@dataclass(frozen=True)
class RosterEntry:
    """从 V2 日志战前事件提取的单个角色真实面板档案。"""

    uid: int
    name: str
    pre_battle_panel: Dict[str, Any]
    enhanced: bool = False
    light_cone_id: Optional[int] = None
    light_cone_rank: int = 1
    eidolon: int = 0
    source: str = ""


class V2LogRoster:
    """零日志依赖冲突的 V2 日志战前面板索引库（按时间倒序优先保留最新录制）。"""

    def __init__(self, entries: Sequence[RosterEntry] = ()) -> None:
        self._by_uid: Dict[int, RosterEntry] = {}
        self._variants_by_uid: Dict[int, List[RosterEntry]] = {}
        self._by_norm_name: Dict[str, RosterEntry] = {}
        for entry in entries:
            self.add(entry)

    def add(self, entry: RosterEntry) -> None:
        uid = int(entry.uid)
        self._variants_by_uid.setdefault(uid, []).append(entry)
        self._by_uid.setdefault(uid, entry)
        nkey = _norm_name(entry.name)
        if nkey:
            self._by_norm_name.setdefault(nkey, entry)

    @classmethod
    def _extract_entries_from_log(cls, log_path: Union[str, Path]) -> List[RosterEntry]:
        path = Path(log_path)
        entries: List[RosterEntry] = []
        enhanced_map: Dict[int, int] = {}
        lc_id_map: Dict[int, int] = {}
        lc_rank_map: Dict[int, int] = {}
        pb_list: List[Dict[str, Any]] = []

        with path.open("r", encoding="utf-8") as fh:
            for line_no, raw_line in enumerate(fh):
                if line_no >= 40:
                    break
                line = raw_line.strip()
                if not line:
                    continue
                try:
                    rec = json.loads(line)
                except Exception:
                    continue
                if not isinstance(rec, dict):
                    continue
                ev_name = str(rec.get("event") or "")
                data = rec.get("data")
                if not isinstance(data, dict):
                    continue
                if ev_name == "OnSetBattleLineup":
                    for k, v in (data.get("enhanced_ids") or {}).items():
                        enhanced_map[int(k)] = int(v or 0)
                    for k, v in (data.get("light_cone_ids") or {}).items():
                        lc_id_map[int(k)] = int(v or 0)
                    for k, v in (data.get("light_cone_ranks") or {}).items():
                        lc_rank_map[int(k)] = int(v or 1)
                    raw_pb = data.get("team_pre_battle")
                    if isinstance(raw_pb, list) and raw_pb:
                        pb_list = [dict(item) for item in raw_pb if isinstance(item, dict)]
                        break
                elif ev_name == "OnBattleBegin":
                    for k, v in (data.get("enhanced_ids") or {}).items():
                        enhanced_map[int(k)] = int(v or 0)
                    raw_pb = data.get("pre_battle_team")
                    if isinstance(raw_pb, list) and raw_pb:
                        pb_list = [dict(item) for item in raw_pb if isinstance(item, dict)]
                        break

        for pb in pb_list:
            if not has_complete_pre_battle_panel(pb):
                continue
            uid = int(pb.get("uid") or pb.get("avatar_id") or 0)
            if uid <= 0:
                continue
            name = str(pb.get("name") or f"UID_{uid}").strip()
            panel = deepcopy(pb)
            if "light_cone_id" not in panel and uid in lc_id_map:
                panel["light_cone_id"] = lc_id_map[uid]
            if "light_cone_rank" not in panel and uid in lc_rank_map:
                panel["light_cone_rank"] = lc_rank_map[uid]
            if "enhanced_id" not in panel and uid in enhanced_map:
                panel["enhanced_id"] = enhanced_map[uid]
            lc_raw = panel.get("light_cone_id")
            lc_id = int(lc_raw) if lc_raw is not None and int(lc_raw) > 0 else None
            lc_rank = int(panel.get("light_cone_rank") or 1)
            enh = bool(int(panel.get("enhanced_id") or enhanced_map.get(uid, 0) or 0) > 0)
            eid = int(panel.get("rank") or 0)
            entries.append(
                RosterEntry(
                    uid=uid,
                    name=name,
                    pre_battle_panel=panel,
                    enhanced=enh,
                    light_cone_id=lc_id,
                    light_cone_rank=lc_rank,
                    eidolon=eid,
                    source=path.name,
                )
            )
        return entries

    @classmethod
    def from_log(cls, log_path: Union[str, Path]) -> "V2LogRoster":
        """仅从单份 V2 日志提取战前角色库。"""
        return cls(cls._extract_entries_from_log(log_path))

    @classmethod
    def from_directory(cls, logs_dir: Union[str, Path] = "battle_logs") -> "V2LogRoster":
        """扫描日志目录下全部 `.jsonl`，按文件名倒序提取最新 V2 战前面板库。"""
        root = Path(logs_dir)
        roster = cls()
        if not root.exists():
            return roster
        for path in sorted(root.glob("*.jsonl"), reverse=True):
            for entry in cls._extract_entries_from_log(path):
                roster.add(entry)
        return roster

    def get(
        self,
        uid_or_name: Union[int, str],
        *,
        light_cone_id: Optional[int] = None,
    ) -> Optional[RosterEntry]:
        """按 UID 或角色名查询 V2 面板档案（可选精确匹配特定光锥构建）。"""
        uid: Optional[int] = None
        if isinstance(uid_or_name, int):
            uid = int(uid_or_name)
        else:
            text = str(uid_or_name).strip()
            if text.isdigit():
                uid = int(text)
            elif text.startswith("UID_") and text[4:].isdigit():
                uid = int(text[4:])
            else:
                base_text = text.split("_", 1)[0] if "_" in text else text
                norm_t = _norm_name(text)
                norm_b = _norm_name(base_text)
                hit = self._by_norm_name.get(norm_t) or self._by_norm_name.get(norm_b)
                if hit is not None:
                    uid = hit.uid

        if uid is None:
            return None
        variants = self._variants_by_uid.get(uid, [])
        if light_cone_id is not None:
            for v in variants:
                if v.light_cone_id == int(light_cone_id):
                    return v
        return self._by_uid.get(uid)

    def list_entries(self) -> List[RosterEntry]:
        """列出库中所有去重角色（按 UID 升序，保留最新记录）。"""
        return [self._by_uid[u] for u in sorted(self._by_uid)]

    def list_variants(self, uid_or_name: Union[int, str]) -> List[RosterEntry]:
        """列出同角色在不同日志中的所有配装变体。"""
        entry = self.get(uid_or_name)
        if entry is None:
            return []
        return list(self._variants_by_uid.get(entry.uid, []))


def apply_light_cone_swap_to_panel(
    panel: Mapping[str, Any],
    *,
    avatar_id: int,
    new_lc_id: Optional[int],
    new_lc_rank: int = 1,
    new_lc_level: int = 80,
    new_lc_promotion: Optional[int] = None,
) -> Dict[str, Any]:
    """在 V2 战前纯净面板上精确替换光锥白值与命途受限的常驻被动加成。"""
    out = deepcopy(dict(panel))
    av_lv = int(out.get("level") or 80)
    av_promo_raw = out.get("promotion")
    av_promo = int(av_promo_raw) if av_promo_raw is not None else None
    av_cfg = get_avatar_base_stats(int(avatar_id), level=av_lv, promotion=av_promo)
    char_path = (av_cfg or {}).get("path")

    old_lc_raw = out.get("light_cone_id")
    old_lc_id = int(old_lc_raw) if old_lc_raw is not None and int(old_lc_raw) > 0 else None
    old_lc_rank = int(out.get("light_cone_rank") or 1)
    old_lc_lv = int(out.get("light_cone_level") or 80)
    old_lc_promo_raw = out.get("light_cone_promotion")
    old_lc_promo = int(old_lc_promo_raw) if old_lc_promo_raw is not None else infer_min_promotion(old_lc_lv)

    old_cfg = (
        get_lightcone_stats(old_lc_id, level=old_lc_lv, promotion=old_lc_promo, rank=old_lc_rank)
        if old_lc_id
        else None
    )
    eff_new_id = int(new_lc_id) if new_lc_id is not None and int(new_lc_id) > 0 else None
    eff_new_promo = new_lc_promotion if new_lc_promotion is not None else infer_min_promotion(new_lc_level)
    new_cfg = (
        get_lightcone_stats(eff_new_id, level=new_lc_level, promotion=eff_new_promo, rank=new_lc_rank)
        if eff_new_id
        else None
    )

    old_hp = float((old_cfg or {}).get("base_hp", 0.0) or 0.0)
    old_atk = float((old_cfg or {}).get("base_atk", 0.0) or 0.0)
    old_def = float((old_cfg or {}).get("base_def", 0.0) or 0.0)
    new_hp = float((new_cfg or {}).get("base_hp", 0.0) or 0.0)
    new_atk = float((new_cfg or {}).get("base_atk", 0.0) or 0.0)
    new_def = float((new_cfg or {}).get("base_def", 0.0) or 0.0)

    def _effective_passive(cfg: Optional[Mapping[str, Any]]) -> Dict[str, float]:
        if not cfg:
            return {}
        lc_path = cfg.get("path")
        if lc_path and char_path and lc_path != char_path:
            return {}
        return {str(k): float(v) for k, v in (cfg.get("passive_stats") or {}).items()}

    old_passive = _effective_passive(old_cfg)
    new_passive = _effective_passive(new_cfg)
    passive_diff: Dict[str, float] = {}
    for k in set(old_passive) | set(new_passive):
        diff = new_passive.get(k, 0.0) - old_passive.get(k, 0.0)
        if abs(diff) > 1e-12:
            passive_diff[k] = diff

    ps = out.get("panel_stats")
    if isinstance(ps, dict):
        for pkey, dval in passive_diff.items():
            for ps_field in _PASSIVE_TO_PANEL_STATS.get(pkey, ()):
                ps[ps_field] = float(ps.get(ps_field, 0.0) or 0.0) + dval

        ps["BaseHP"] = max(0.0, float(ps.get("BaseHP", 0.0) or 0.0) + (new_hp - old_hp))
        ps["BaseAttack"] = max(0.0, float(ps.get("BaseAttack", 0.0) or 0.0) + (new_atk - old_atk))
        ps["BaseDefence"] = max(0.0, float(ps.get("BaseDefence", 0.0) or 0.0) + (new_def - old_def))

        ps["MaxHP"] = ps["BaseHP"] * (1.0 + float(ps.get("HPAddedRatio", 0.0) or 0.0)) + float(ps.get("HPDelta", 0.0) or 0.0)
        ps["CurrentHP"] = ps["MaxHP"]
        ps["Attack"] = ps["BaseAttack"] * (1.0 + float(ps.get("AttackAddedRatio", 0.0) or 0.0)) + float(ps.get("AttackDelta", 0.0) or 0.0)
        ps["Defence"] = ps["BaseDefence"] * (1.0 + float(ps.get("DefenceAddedRatio", 0.0) or 0.0)) + float(ps.get("DefenceDelta", 0.0) or 0.0)
        ps["Speed"] = float(ps.get("BaseSpeed", 0.0) or 0.0) * (1.0 + float(ps.get("SpeedAddedRatio", 0.0) or 0.0)) + float(ps.get("SpeedDelta", 0.0) or 0.0)

        out["max_hp"] = ps["MaxHP"]
        out["attack"] = ps["Attack"]
        out["defence"] = ps["Defence"]
        out["speed"] = ps["Speed"]
        out["crit_rate"] = float(ps.get("CriticalChance", out.get("crit_rate", 0.05)) or 0.0)
        out["crit_dmg"] = float(ps.get("CriticalDamage", out.get("crit_dmg", 0.50)) or 0.0)
        out["break_effect"] = float(ps.get("BreakDamageAddedRatio", out.get("break_effect", 0.0)) or 0.0)
        out["effect_hit_rate"] = float(ps.get("StatusProbability", out.get("effect_hit_rate", 0.0)) or 0.0)
        out["effect_res"] = float(ps.get("StatusResistance", out.get("effect_res", 0.0)) or 0.0)
        out["energy_regen_rate"] = float(ps.get("SPRatio", out.get("energy_regen_rate", 1.0)) or 1.0)
        out["outgoing_healing"] = float(ps.get("HealRatio", out.get("outgoing_healing", 0.0)) or 0.0)
        out["elation"] = float(ps.get("ElationDamageAddedRatio", out.get("elation", 0.0)) or 0.0)
    else:
        out["max_hp"] = max(1.0, float(out.get("max_hp", 0.0) or 0.0) + (new_hp - old_hp))
        out["attack"] = max(0.0, float(out.get("attack", 0.0) or 0.0) + (new_atk - old_atk))
        out["defence"] = max(0.0, float(out.get("defence", 0.0) or 0.0) + (new_def - old_def))
        for pkey, top_field in (
            ("crit_rate", "crit_rate"),
            ("crit_dmg", "crit_dmg"),
            ("break_effect", "break_effect"),
            ("ehr", "effect_hit_rate"),
            ("res", "effect_res"),
            ("err", "energy_regen_rate"),
            ("outgoing_healing", "outgoing_healing"),
            ("elation_dmg", "elation"),
            ("spd", "speed"),
        ):
            if pkey in passive_diff:
                out[top_field] = float(out.get(top_field, 0.0) or 0.0) + passive_diff[pkey]

    out["light_cone_id"] = eff_new_id if eff_new_id is not None else 0
    out["light_cone_rank"] = int(new_lc_rank) if eff_new_id is not None else 1
    return out


def apply_stat_deltas(ent: Entity, deltas: Mapping[str, float]) -> None:
    """将百分比或固定值词条增量应用到 `Entity` 基础面板。"""
    if not deltas:
        return
    hp_changed = False
    for raw_key, raw_delta in deltas.items():
        key = str(raw_key).strip()
        delta = float(raw_delta or 0.0)
        if abs(delta) <= 1e-12:
            continue
        if key == "hp_pct":
            base_w = float(getattr(ent, "base_white_hp", 0.0) or ent.base_max_hp or 0.0)
            ent.base_max_hp = max(1.0, float(ent.base_max_hp) + base_w * delta)
            hp_changed = True
        elif key == "atk_pct":
            base_w = float(getattr(ent, "base_white_atk", 0.0) or ent.base_atk or 0.0)
            ent.base_atk = max(0.0, float(ent.base_atk) + base_w * delta)
        elif key == "def_pct":
            base_w = float(getattr(ent, "base_white_def", 0.0) or ent.base_def or 0.0)
            ent.base_def = max(0.0, float(ent.base_def) + base_w * delta)
        elif key == "spd_pct":
            base_w = float(getattr(ent, "base_white_speed", 0.0) or ent.base_speed or 0.0)
            ent.base_speed = max(1.0, float(ent.base_speed) + base_w * delta)
        elif key in _STAT_DELTA_ATTR_MAP:
            attr = _STAT_DELTA_ATTR_MAP[key]
            cur = float(getattr(ent, attr, 0.0) or 0.0)
            new_val = cur + delta
            if attr in ("base_max_hp", "base_speed", "base_err"):
                new_val = max(1.0 if attr != "base_err" else 0.0, new_val)
            setattr(ent, attr, new_val)
            if attr == "base_max_hp":
                hp_changed = True
        else:
            raise ValueError(f"不支持的词条增量键名: {key!r}")
    if hp_changed:
        ent.current_hp = float(ent.base_max_hp)


@dataclass(frozen=True)
class MemberSpec:
    """Free-Run 队伍单名成员配置（支持 V2 日志快照、CharacterDB 档案与配装覆盖）。"""

    member: Union[int, str, RosterEntry]
    policy: Optional[Union[str, Any]] = None
    use_technique: bool = True
    eidolon: Optional[int] = None
    light_cone_id: Optional[int] = None
    light_cone_rank: Optional[int] = None
    light_cone_level: int = 80
    light_cone_promotion: Optional[int] = None
    relic_sets: Optional[Sequence[Tuple[int, int]]] = None
    stat_deltas: Mapping[str, float] = field(default_factory=dict)
    enhanced: Optional[bool] = None
    initial_energy: Optional[float] = None
    display_name: Optional[str] = None


def build_freerun_team(
    members: Sequence[Union[int, str, RosterEntry, MemberSpec]],
    *,
    roster: Optional[V2LogRoster] = None,
    db: Optional[CharacterDB] = None,
    loader: Optional[GameDataLoader] = None,
    db_path: str = DEFAULT_CHAR_DB_PATH,
) -> Tuple[List[Entity], List[str], Dict[str, float]]:
    """按站位顺序构造自由仿真队伍，返回 ``(team, technique_users, initial_energies)``。"""
    char_db = db if db is not None else (CharacterDB().load(db_path) if db_path and os.path.exists(db_path) else CharacterDB())
    vm_loader = loader if loader is not None else GameDataLoader()

    team: List[Entity] = []
    technique_users: List[str] = []
    initial_energies: Dict[str, float] = {}

    for item in members:
        spec = item if isinstance(item, MemberSpec) else MemberSpec(member=item)
        entry: Optional[RosterEntry] = spec.member if isinstance(spec.member, RosterEntry) else None
        raw_ref: Union[int, str]
        if entry is not None:
            raw_ref = entry.uid
        else:
            raw_ref = spec.member  # type: ignore[assignment]
            if roster is not None:
                prefer_lc = spec.light_cone_id
                if isinstance(raw_ref, str) and "_" in raw_ref:
                    db_prof = char_db.get_by_name(raw_ref)
                    if db_prof is not None and "_" in db_prof.name:
                        db_lc_id = int(getattr(db_prof.light_cone, "item_id", 0) or 0) or None
                        entry = roster.get(int(db_prof.avatar_id), light_cone_id=prefer_lc or db_lc_id)
                        if entry is not None and db_lc_id is not None and entry.light_cone_id != db_lc_id and prefer_lc is None:
                            # CharacterDB 显式配装变体未在 V2 库找到匹配光锥时，让该变体走 CharacterDB
                            entry = None
                if entry is None:
                    entry = roster.get(raw_ref, light_cone_id=prefer_lc)

        uid = int(entry.uid) if entry is not None else resolve_vm_uid(raw_ref, db=char_db)
        pb_panel: Optional[Dict[str, Any]] = deepcopy(entry.pre_battle_panel) if entry is not None else None
        enhanced = (
            bool(spec.enhanced)
            if spec.enhanced is not None
            else (bool(entry.enhanced) if entry is not None else False)
        )

        if pb_panel is not None:
            old_lc_raw = pb_panel.get("light_cone_id")
            old_lc_id = int(old_lc_raw) if old_lc_raw is not None and int(old_lc_raw) > 0 else None
            old_lc_rank = int(pb_panel.get("light_cone_rank") or 1)
            need_lc_swap = (
                (spec.light_cone_id is not None and spec.light_cone_id != old_lc_id)
                or (spec.light_cone_rank is not None and spec.light_cone_rank != old_lc_rank)
                or (spec.light_cone_level != 80)
                or (spec.light_cone_promotion is not None)
            )
            if need_lc_swap:
                target_lc_id = spec.light_cone_id if spec.light_cone_id is not None else old_lc_id
                target_lc_rank = spec.light_cone_rank if spec.light_cone_rank is not None else old_lc_rank
                pb_panel = apply_light_cone_swap_to_panel(
                    pb_panel,
                    avatar_id=uid,
                    new_lc_id=target_lc_id,
                    new_lc_rank=target_lc_rank,
                    new_lc_level=spec.light_cone_level,
                    new_lc_promotion=spec.light_cone_promotion,
                )
            if spec.eidolon is not None:
                pb_panel["rank"] = int(spec.eidolon)

        loadout: Optional[Tuple[int, int, Optional[int], int, List[Tuple[int, int]]]] = None
        if pb_panel is None and any(
            x is not None for x in (spec.eidolon, spec.light_cone_id, spec.light_cone_rank, spec.relic_sets)
        ):
            rp = char_db.get_by_name(str(raw_ref)) if isinstance(raw_ref, str) else char_db.get(uid)
            base_eid = int(getattr(rp, "eidolon", 0) or 0) if rp is not None else 0
            base_lc = getattr(rp, "light_cone", None)
            base_lc_id = int(base_lc.item_id) if base_lc is not None and getattr(base_lc, "item_id", 0) else None
            base_lc_rank = int(getattr(base_lc, "superimposition", 1) or 1) if base_lc is not None else 1
            base_relics: List[Tuple[int, int]] = []
            if rp is not None:
                counts: Dict[int, int] = {}
                for rel in getattr(rp, "relics", ()) or ():
                    sid = int(getattr(rel, "relic_set_id", 0) or 0)
                    if sid:
                        counts[sid] = counts.get(sid, 0) + 1
                for sid, cnt in sorted(counts.items()):
                    if cnt >= 4:
                        base_relics.append((sid, 4))
                    elif cnt >= 2:
                        base_relics.append((sid, 2))
            loadout = (
                uid,
                int(spec.eidolon) if spec.eidolon is not None else base_eid,
                int(spec.light_cone_id) if spec.light_cone_id is not None else base_lc_id,
                int(spec.light_cone_rank) if spec.light_cone_rank is not None else base_lc_rank,
                list(spec.relic_sets) if spec.relic_sets is not None else base_relics,
            )
        elif pb_panel is not None and spec.relic_sets is not None:
            # 覆盖 V2 panel 遗器套装，同时保留面板数值
            lc_id_pb = pb_panel.get("light_cone_id")
            loadout = (
                uid,
                int(pb_panel.get("rank") or 0),
                int(lc_id_pb) if lc_id_pb is not None and int(lc_id_pb) > 0 else None,
                int(pb_panel.get("light_cone_rank") or 1),
                list(spec.relic_sets),
            )

        ent = build_vm_entity(
            uid if entry is not None else raw_ref,
            db=char_db,
            loader=vm_loader,
            loadout=loadout,
            db_path=db_path,
            enhanced=enhanced,
            pre_battle_panel=pb_panel,
            display_name=spec.display_name or (entry.name if entry is not None else None),
        )
        if spec.stat_deltas:
            apply_stat_deltas(ent, spec.stat_deltas)
        if isinstance(spec.policy, str) and spec.policy.strip():
            ent.policy = spec.policy.strip().upper()
        if spec.use_technique:
            technique_users.append(ent.name)
        if spec.initial_energy is not None:
            initial_energies[ent.name] = float(spec.initial_energy)
        team.append(ent)

    return team, technique_users, initial_energies
