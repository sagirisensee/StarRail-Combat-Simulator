# coding: utf-8
"""离线回填历史 V2 黄金日志：战前纯净面板（含拆分词条）+ 遗器/加强态 + 回放级事件遥测。

功能：
1. 读取 `GOLDEN_CASES` 登记的历史 V2 日志；
2. 先以本地 `CharacterDB`（叠加 `case.loadouts`）+ `OnBattleBegin.team` 实机快照校准，
   再以 `CharacterDB()`（零 DB 模式）做多轮不动点收敛，补齐 `AggroBase` 与主属性倍率/固定值拆分，
   同步写入 `OnSetBattleLineup.team_pre_battle`（并对齐 `v2.rs` 清理顶层 `relics_by_avatar`）与
   `OnBattleBegin.pre_battle_team` / `team[].panel_stats,relic_sets,relic_set_stats,enhanced_id`；
3. 以零 DB 模式运行一次完整 VM 对账回放，采集 `DamageAppliedEvent` 与 `WeaknessBreakEvent` 诊断轨迹，
   按 AV + 攻防双方 + 伤害量 1 对 1 匹配日志 `OnDamage`，补齐缺失的 `ability_name` / `modifier_name`，
   并按 `veritas-srsim/src/v2.rs` `DamageTelemetryTracker` 状态机精准还原
   `action_id` / `attack_id` / `hit_id` / `hit_depth` / `parent_hit_id`。
"""
from __future__ import annotations

import argparse
import json
import os
import pathlib
import sys
import tempfile
from dataclasses import dataclass
from typing import Any, Callable, Dict, List, Mapping, Optional, Sequence, Set, Tuple, Union

ROOT_DIR = pathlib.Path(__file__).resolve().parent.parent
if str(ROOT_DIR) not in sys.path:
    sys.path.insert(0, str(ROOT_DIR))

from simulator.db.character_db import CharacterDB
from simulator.events import DamageAppliedEvent, WeaknessBreakEvent
from simulator.golden.models import KNOWN_AVATAR_NAMES, SERVANT_NAMES
from simulator.status import StatType
from simulator.vm.factory import _infer_loadout_from_profile, build_vm_team
from simulator.vm.loader import GameDataLoader
from simulator.vm.reconcile.auto_rng import (
    attach_retarget_shuffle_provider,
    attach_v2_rng_truth_providers,
)
from simulator.vm.reconcile.golden_cases import GOLDEN_CASES, GoldenCase
from simulator.vm.reconcile.metadata import extract_log_metadata
from simulator.vm.reconcile.models import DEFAULT_CHAR_DB_PATH, LogMetadata, load_optional_char_db
from simulator.vm.reconcile.runner import (
    build_stage_for_id,
    reconcile_log,
)
from simulator.vm.stage_factory import StageFactory

_TRACKED_BASE_ATTRS: Tuple[str, ...] = (
    "base_max_hp",
    "base_atk",
    "base_def",
    "base_speed",
    "base_crit_rate",
    "base_crit_dmg",
    "base_break_effect",
    "base_err",
    "base_dmg_boost",
    "base_elem_dmg_boost",
    "base_elation",
)

_PRIMARY_BREAKDOWN_SPECS: Tuple[Tuple[str, str, str, str], ...] = (
    ("base_max_hp", "base_white_hp", "HPAddedRatio", "HPDelta"),
    ("base_atk", "base_white_atk", "AttackAddedRatio", "AttackDelta"),
    ("base_def", "base_white_def", "DefenceAddedRatio", "DefenceDelta"),
    ("base_speed", "base_white_speed", "SpeedAddedRatio", "SpeedDelta"),
)

_PROMO_AGGRO_CACHE: Optional[Tuple[Dict[Tuple[int, int], float], Dict[int, float]]] = None


@dataclass
class SimHitRecord:
    """回放期间采集的单条伤害事实，用于与日志 `OnDamage` 1 对 1 对齐。"""

    is_pre_battle: bool
    av: float
    attacker_team: str
    attacker_uid: int
    attacker_is_servant: bool
    target_team: str
    target_uid: int
    damage: float
    is_crit: bool
    damage_type: str
    ability_name: str
    modifier_name: str
    sim_action_id: int
    sim_wave_id: int


def calibrate_sim_from_v2_snapshots(
    sim: Any,
    v2_snap_by_uid: Mapping[int, Mapping[str, Any]],
    *,
    skip_uids: Union[Sequence[int], Set[int]] = (),
) -> None:
    """多轮差值校准：以日志头部 OnBattleBegin.team 实机快照为准精确收敛全队面板。"""
    if not v2_snap_by_uid:
        return
    skip_uid_set = {int(u) for u in skip_uids}
    rt_inst = getattr(sim, "vm_runtime", None)
    for _calib_round in range(4):
        any_changed = False
        for ent in sim.entities:
            if getattr(ent, "is_enemy", False) or getattr(ent, "is_memosprite", False) or getattr(ent, "is_countdown", False):
                continue
            uid_i = int(getattr(ent, "avatar_id", 0) or 0)
            if uid_i in skip_uid_set:
                continue
            snap = v2_snap_by_uid.get(uid_i)
            if not snap:
                continue
            extra = snap.get("extra_stats") if isinstance(snap.get("extra_stats"), Mapping) else {}
            ent_changed = False

            if float(snap.get("speed") or 0.0) > 0.0:
                obs_spd = float(snap["speed"])
                sim_spd = float(sim.port.stat(ent.name, StatType.SPEED))
                if 1e-6 < abs(obs_spd - sim_spd) < 100.0:
                    ent.base_speed += (obs_spd - sim_spd)
                    ent_changed = True

            if extra.get("BreakDamageAddedRatio") is not None:
                obs_be = float(extra["BreakDamageAddedRatio"])
                sim_be = float(sim.port.stat(ent.name, StatType.BREAK_EFFECT))
                if 1e-6 < abs(obs_be - sim_be) < 10.0:
                    ent.base_break_effect += (obs_be - sim_be)
                    ent_changed = True

            if float(snap.get("attack") or 0.0) > 0.0:
                obs_atk = float(snap["attack"])
                sim_atk = float(sim.port.stat(ent.name, StatType.ATK))
                if 1e-4 < abs(obs_atk - sim_atk) < 5000.0:
                    ent.base_atk += (obs_atk - sim_atk)
                    ent_changed = True

            if float(snap.get("defence") or 0.0) > 0.0:
                obs_def = float(snap["defence"])
                sim_def = float(sim.port.stat(ent.name, StatType.DEF))
                if 1e-4 < abs(obs_def - sim_def) < 5000.0:
                    ent.base_def += (obs_def - sim_def)
                    ent_changed = True

            if float(snap.get("max_hp") or 0.0) > 0.0:
                obs_hp = float(snap["max_hp"])
                sim_hp = float(sim.status_mgr._calc_entity_max_hp(ent))
                if 1e-4 < abs(obs_hp - sim_hp) < 15000.0:
                    ent.base_max_hp += (obs_hp - sim_hp)
                    if extra.get("CurrentHP") is not None and float(extra["CurrentHP"]) > 0.0:
                        ent.current_hp = float(extra["CurrentHP"])
                    ent_changed = True

            if snap.get("crit_rate") is not None:
                obs_cr = float(snap["crit_rate"])
                sim_cr = float(sim.port.stat(ent.name, StatType.CRIT_RATE))
                if 1e-6 < abs(obs_cr - sim_cr) < 2.0:
                    ent.base_crit_rate += (obs_cr - sim_cr)
                    ent_changed = True

            if snap.get("crit_dmg") is not None:
                obs_cd = float(snap["crit_dmg"])
                sim_cd = float(sim.port.stat(ent.name, StatType.CRIT_DMG))
                if 1e-6 < abs(obs_cd - sim_cd) < 5.0:
                    ent.base_crit_dmg += (obs_cd - sim_cd)
                    ent_changed = True

            if extra.get("SPRatio") is not None:
                obs_err = float(extra["SPRatio"])
                sim_err = float(sim.port.stat(ent.name, StatType.ERR))
                if 1e-6 < abs(obs_err - sim_err) < 2.0:
                    ent.base_err += (obs_err - sim_err)
                    ent_changed = True

            if extra.get("AllDamageTypeAddedRatio") is not None:
                obs_dmg = float(extra["AllDamageTypeAddedRatio"])
                sim_dmg = float(sim.port.stat(ent.name, StatType.DMG_BOOST))
                if 1e-6 < abs(obs_dmg - sim_dmg) < 5.0:
                    ent.base_dmg_boost += (obs_dmg - sim_dmg)
                    ent_changed = True

            elem_obj = getattr(ent, "element", None)
            raw_elem = str(getattr(elem_obj, "name", elem_obj) or "").strip().capitalize()
            elem_key = {"Lightning": "Thunder"}.get(raw_elem, raw_elem)
            elem_prop = f"{elem_key}AddedRatio" if elem_key else ""
            if elem_prop and extra.get(elem_prop) is not None:
                obs_elem = float(extra[elem_prop])
                mod_elem = 0.0
                if rt_inst is not None:
                    for _m in rt_inst.modifier_engine.get_modifiers(ent.name):
                        mod_elem += float(_m.properties.get(elem_prop, 0.0) or 0.0)
                sim_elem = float(getattr(ent, "base_elem_dmg_boost", 0.0) or 0.0) + mod_elem
                if 1e-6 < abs(obs_elem - sim_elem) < 5.0:
                    ent.base_elem_dmg_boost = float(getattr(ent, "base_elem_dmg_boost", 0.0) or 0.0) + (
                        obs_elem - sim_elem
                    )
                    ent_changed = True

            if extra.get("ElationDamageAddedRatio") is not None and rt_inst is not None:
                obs_elat = float(extra["ElationDamageAddedRatio"])
                sim_elat = float(rt_inst.modifier_engine.get_entity_property(ent.name, "ElationDamageAddedRatio") or 0.0)
                if 1e-6 < abs(obs_elat - sim_elat) < 10.0:
                    ent.base_elation = float(getattr(ent, "base_elation", 0.0) or 0.0) + (obs_elat - sim_elat)
                    ent_changed = True

            if ent_changed:
                any_changed = True
                if rt_inst is not None:
                    rt_inst.modifier_engine._invalidate_stat_cache(ent.name)
                    rt_inst.modifier_engine.check_property_changes(ent.name)
        if not any_changed:
            break


def _load_aggro_base_map(loader: GameDataLoader) -> Tuple[Dict[Tuple[int, int], float], Dict[int, float]]:
    global _PROMO_AGGRO_CACHE
    if _PROMO_AGGRO_CACHE is not None:
        return _PROMO_AGGRO_CACHE
    exact: Dict[Tuple[int, int], float] = {}
    fallback: Dict[int, float] = {}
    max_promo: Dict[int, int] = {}
    try:
        rows = loader._read_excel("AvatarPromotionConfig.json")
    except Exception:
        rows = []
    for row in rows if isinstance(rows, list) else ():
        if not isinstance(row, Mapping):
            continue
        aid = int(row.get("AvatarID") or 0)
        promo = int(row.get("Promotion") or 0)
        aggro_raw = row.get("BaseAggro")
        val = aggro_raw.get("Value") if isinstance(aggro_raw, Mapping) else aggro_raw
        if aid <= 0 or val is None:
            continue
        aggro = float(val)
        exact[(aid, promo)] = aggro
        if promo >= max_promo.get(aid, -1):
            max_promo[aid] = promo
            fallback[aid] = aggro
    _PROMO_AGGRO_CACHE = (exact, fallback)
    return _PROMO_AGGRO_CACHE


def _get_aggro_base(loader: GameDataLoader, uid: int, promotion: int) -> float:
    exact, fallback = _load_aggro_base_map(loader)
    if (uid, promotion) in exact:
        return exact[(uid, promotion)]
    if uid in fallback:
        return fallback[uid]
    return 100.0


def _extract_numeric_value(raw: Any) -> Optional[float]:
    if isinstance(raw, Mapping) and "Value" in raw:
        try:
            return float(raw["Value"])
        except (TypeError, ValueError):
            return None
    if isinstance(raw, (int, float)) and not isinstance(raw, bool):
        return float(raw)
    return None


def _build_relic_sets_and_stats(
    loader: GameDataLoader,
    relic_pairs: Sequence[Tuple[int, int]],
) -> Tuple[List[Dict[str, Any]], Dict[str, float]]:
    """按官方 `RelicSetSkillConfig` 构造与 Veritas 对齐的 `relic_sets` 与 `relic_set_stats`。"""
    loader._ensure_relics()
    relic_skills = loader._relic_skills or {}

    max_pieces_by_set: Dict[int, int] = {}
    for raw_sid, raw_pieces in relic_pairs:
        sid = int(raw_sid or 0)
        pc = int(raw_pieces or 0)
        if sid <= 0 or pc < 2:
            continue
        if pc > max_pieces_by_set.get(sid, 0):
            max_pieces_by_set[sid] = pc

    relic_sets: List[Dict[str, Any]] = []
    relic_set_stats: Dict[str, float] = {}

    for set_id in sorted(max_pieces_by_set):
        pieces = max_pieces_by_set[set_id]
        reqs = (2, 4) if pieces >= 4 else (2,)
        effects: List[Dict[str, Any]] = []
        for req in reqs:
            row = relic_skills.get((set_id, req))
            if not isinstance(row, Mapping):
                continue
            for item in row.get("PropertyList") or ():
                if not isinstance(item, Mapping):
                    continue
                prop_name = ""
                prop_val: Optional[float] = None
                for val in item.values():
                    if isinstance(val, str) and val.strip() and not prop_name:
                        prop_name = val.strip()
                    else:
                        parsed = _extract_numeric_value(val)
                        if parsed is not None:
                            prop_val = parsed
                if prop_name and prop_val is not None:
                    relic_set_stats[prop_name] = relic_set_stats.get(prop_name, 0.0) + prop_val

            ab_name = str(row.get("AbilityName") or "").strip()
            if ab_name:
                params: List[float] = []
                for p in row.get("AbilityParamList") or ():
                    parsed_p = _extract_numeric_value(p)
                    if parsed_p is not None:
                        params.append(parsed_p)
                effects.append(
                    {
                        "set_id": set_id,
                        "require_num": req,
                        "key": f"{set_id}_{req}",
                        "ability_name": ab_name,
                        "params": params,
                    }
                )
        relic_sets.append(
            {
                "set_id": set_id,
                "count": pieces,
                "effects": effects,
            }
        )

    return relic_sets, dict(sorted(relic_set_stats.items()))


def _resolve_pre_battle_breakdowns(
    ent: Any,
    extra: Mapping[str, Any],
    sim: Optional[Any],
    base_whites: Mapping[str, float],
    totals: Mapping[str, float],
) -> Dict[str, float]:
    """推导战前纯净 `*AddedRatio` 与 `*Delta`，确保严格满足 `Base * (1 + Ratio) + Delta == Total`。"""
    rt_inst = getattr(sim, "vm_runtime", None) if sim is not None else None
    mods = rt_inst.modifier_engine.get_modifiers(ent.name) if rt_inst is not None else ()
    out: Dict[str, float] = {}

    for total_attr, white_attr, ratio_key, delta_key in _PRIMARY_BREAKDOWN_SPECS:
        base = float(base_whites[white_attr])
        total = float(totals[total_attr])
        raw_r = float(extra.get(ratio_key, 0.0) or 0.0)
        raw_d = float(extra.get(delta_key, 0.0) or 0.0)
        err_raw = abs(base * (1.0 + raw_r) + raw_d - total)
        mod_r = 0.0
        mod_d = 0.0
        for m in mods:
            props = getattr(m, "properties", None)
            if isinstance(props, Mapping):
                mod_r += float(props.get(ratio_key, 0.0) or 0.0)
                mod_d += float(props.get(delta_key, 0.0) or 0.0)
        adj_r = raw_r - mod_r
        adj_d = raw_d - mod_d
        err_adj = abs(base * (1.0 + adj_r) + adj_d - total)
        if err_raw <= err_adj:
            chosen_r, chosen_d = raw_r, raw_d
        else:
            chosen_r, chosen_d = adj_r, adj_d
        if abs(base * (1.0 + chosen_r) + chosen_d - total) > 1e-6:
            chosen_d = total - base * (1.0 + chosen_r)
        if abs(chosen_r) > 1e-12:
            out[ratio_key] = chosen_r
        if abs(chosen_d) > 1e-12:
            out[delta_key] = chosen_d

    return out


def _entity_to_pre_battle_panel(
    slot: int,
    ent: Any,
    snap: Mapping[str, Any],
    meta: LogMetadata,
    loader: GameDataLoader,
    *,
    sim: Optional[Any] = None,
) -> Dict[str, Any]:
    """将校准完成后的玩家实体序列化为 Veritas 兼容的 `PreBattleMemberPanel` 字典。"""
    uid = int(getattr(ent, "avatar_id", 0) or 0)
    name = str((meta.v2_avatar_names or {}).get(uid) or getattr(ent, "name", f"UID_{uid}")).strip()
    level = int(snap.get("level") or getattr(ent, "level", 80) or 80)
    promotion = int(snap.get("promotion") or 6)
    rank = int(snap["rank"]) if snap.get("rank") is not None else int(getattr(ent, "eidolon", 0) or 0)
    extra = snap.get("extra_stats") if isinstance(snap.get("extra_stats"), Mapping) else {}

    max_hp = float(getattr(ent, "base_max_hp", 0.0) or 0.0)
    attack = float(getattr(ent, "base_atk", 0.0) or 0.0)
    defence = float(getattr(ent, "base_def", 0.0) or 0.0)
    speed = float(getattr(ent, "base_speed", 0.0) or 0.0)
    crit_rate = float(getattr(ent, "base_crit_rate", 0.0) or 0.0)
    crit_dmg = float(getattr(ent, "base_crit_dmg", 0.0) or 0.0)
    break_effect = float(getattr(ent, "base_break_effect", 0.0) or 0.0)
    effect_hit_rate = float(getattr(ent, "base_effect_hit_rate", 0.0) or 0.0)
    effect_res = float(getattr(ent, "base_effect_res", 0.0) or 0.0)
    err = float(getattr(ent, "base_err", 1.0) or 1.0)
    outgoing_healing = float(getattr(ent, "base_outgoing_healing", 0.0) or 0.0)
    elation = float(getattr(ent, "base_elation", 0.0) or 0.0)
    dmg_boost = float(getattr(ent, "base_dmg_boost", 0.0) or 0.0)
    elem_dmg_boost = float(getattr(ent, "base_elem_dmg_boost", 0.0) or 0.0)

    base_hp = float(getattr(ent, "base_white_hp", 0.0) or extra.get("BaseHP") or max_hp)
    base_atk = float(getattr(ent, "base_white_atk", 0.0) or extra.get("BaseAttack") or attack)
    base_def = float(getattr(ent, "base_white_def", 0.0) or extra.get("BaseDefence") or defence)
    base_spd = float(getattr(ent, "base_white_speed", 0.0) or extra.get("BaseSpeed") or speed)

    relic_pairs = [
        (int(h.set_id), int(h.pieces))
        for h in (getattr(ent, "relic_handlers", None) or ())
        if int(getattr(h, "set_id", 0) or 0) > 0
    ]
    relic_sets, relic_set_stats = _build_relic_sets_and_stats(loader, relic_pairs)

    aggro_base = _get_aggro_base(loader, uid, promotion)
    breakdowns = _resolve_pre_battle_breakdowns(
        ent,
        extra,
        sim,
        {
            "base_white_hp": base_hp,
            "base_white_atk": base_atk,
            "base_white_def": base_def,
            "base_white_speed": base_spd,
        },
        {
            "base_max_hp": max_hp,
            "base_atk": attack,
            "base_def": defence,
            "base_speed": speed,
        },
    )

    panel_stats: Dict[str, float] = {
        "ActionDelay": (10000.0 / speed) if speed > 0.0 else 0.0,
        "AggroBase": aggro_base,
        "BaseHP": base_hp,
        "BaseAttack": base_atk,
        "BaseDefence": base_def,
        "BaseSpeed": base_spd,
        "MaxHP": max_hp,
        "CurrentHP": max_hp,
        "Attack": attack,
        "Defence": defence,
        "Speed": speed,
        "CriticalChance": crit_rate,
        "CriticalChanceBase": crit_rate,
        "CriticalDamage": crit_dmg,
        "CriticalDamageBase": crit_dmg,
        "BreakDamageAddedRatio": break_effect,
        "BreakDamageAddedRatioBase": break_effect,
        "StatusProbability": effect_hit_rate,
        "StatusProbabilityBase": effect_hit_rate,
        "StatusResistance": effect_res,
        "StatusResistanceBase": effect_res,
        "SPRatio": err,
        "SPRatioBase": err,
        "HealRatio": outgoing_healing,
        "ElationDamageAddedRatio": elation,
    }
    if abs(elation) > 1e-12:
        panel_stats["ElationDamageAddedRatioBase"] = elation
    panel_stats.update(breakdowns)
    if abs(dmg_boost) > 1e-12:
        panel_stats["AllDamageTypeAddedRatio"] = dmg_boost

    raw_elem = str(getattr(ent, "element", "") or "").strip().capitalize()
    elem_key = {"Lightning": "Thunder"}.get(raw_elem, raw_elem)
    if elem_key and abs(elem_dmg_boost) > 1e-12:
        panel_stats[f"{elem_key}AddedRatio"] = elem_dmg_boost

    uses_special_sp = bool(
        getattr(ent, "uses_special_sp", False)
        or getattr(getattr(getattr(ent, "kit", None), "spec", None), "uses_special_sp", False)
    )
    max_energy = float(getattr(ent, "max_energy", 0.0) or 0.0)
    if uses_special_sp:
        if max_energy > 0.0:
            panel_stats["MaxSpecialSP"] = max_energy
    else:
        panel_stats["MaxSP"] = max_energy
        pre_tech_map = meta.v2_pre_tech_initial_energies or {}
        if uid in pre_tech_map:
            panel_stats["CurrentSP"] = float(pre_tech_map[uid])
        else:
            panel_stats["CurrentSP"] = max_energy * 0.5

    member: Dict[str, Any] = {
        "slot": int(slot),
        "uid": uid,
        "name": name,
        "level": level,
        "promotion": promotion,
        "rank": rank,
    }
    if uid in (meta.enhanced_avatars or set()):
        member["enhanced_id"] = 1

    lc = getattr(ent, "light_cone", None)
    lc_id = int(getattr(lc, "equip_id", 0) or 0) if lc is not None else 0
    if lc_id > 0:
        member["light_cone_id"] = lc_id
        member["light_cone_rank"] = int(getattr(lc, "superimposition", 1) or 1)

    member.update(
        {
            "max_hp": max_hp,
            "attack": attack,
            "defence": defence,
            "speed": speed,
            "crit_rate": crit_rate,
            "crit_dmg": crit_dmg,
            "break_effect": break_effect,
            "effect_hit_rate": effect_hit_rate,
            "effect_res": effect_res,
            "energy_regen_rate": err,
            "outgoing_healing": outgoing_healing,
            "elation": elation,
            "panel_stats": panel_stats,
            "relic_sets": relic_sets,
            "relic_set_stats": relic_set_stats,
        }
    )
    return member


def _snapshot_player_base_stats(team: Sequence[Any]) -> Dict[int, Tuple[float, ...]]:
    out: Dict[int, Tuple[float, ...]] = {}
    for ent in team:
        uid = int(getattr(ent, "avatar_id", 0) or 0)
        if uid <= 0:
            continue
        out[uid] = tuple(float(getattr(ent, attr, 0.0) or 0.0) for attr in _TRACKED_BASE_ATTRS)
    return out


def _extract_calibrated_pre_battle_team(
    log_path: str,
    case: GoldenCase,
    *,
    char_db: CharacterDB,
    vm_loader: GameDataLoader,
    stage_factory: StageFactory,
) -> Tuple[List[Dict[str, Any]], LogMetadata, int, float]:
    """构建战前纯净面板并通过零 DB 不动点轮次校验收敛。"""
    meta = extract_log_metadata(log_path, db=char_db)
    effective_extra_buffs: Tuple[int, ...] = tuple(
        dict.fromkeys(int(b) for b in (getattr(meta, "auto_extra_maze_buff_ids", ()) or ()))
    )
    effective_tech_users: Tuple[str, ...] = tuple(getattr(meta, "technique_users_from_log", ()) or ())
    effective_initial_energies = meta.v2_pre_tech_initial_energies or None

    v2_snap_by_uid: Dict[int, Mapping[str, Any]] = {}
    for snap in meta.v2_team_snapshots or ():
        su = int(snap.get("uid") or 0)
        if su > 0:
            v2_snap_by_uid[su] = snap

    case_loadouts = case.loadouts or {}
    v2_relics_by_uid = getattr(meta, "v2_relic_sets_by_uid", None) or {}
    effective_loadouts: Dict[int, Any] = {}
    for uid_raw, prof_name in zip(meta.team_uids, meta.team_names):
        uid_i = int(uid_raw)
        if uid_i in case_loadouts:
            effective_loadouts[uid_i] = case_loadouts[uid_i]
            continue
        snap = v2_snap_by_uid.get(uid_i) or {}
        if not snap and uid_i not in v2_relics_by_uid:
            continue
        prof = char_db.get_by_name(prof_name) or char_db.get(uid_i)
        p_eid, p_lc_id, p_lc_rank, p_relics = (0, None, 1, [])
        if prof is not None:
            _aid, p_eid, p_lc_id, p_lc_rank, p_relics = _infer_loadout_from_profile(prof)
        obs_rank = int(snap["rank"]) if snap.get("rank") is not None else p_eid
        raw_lc = snap.get("light_cone_id")
        if raw_lc is not None:
            lc_val = int(raw_lc)
            obs_lc_id = lc_val if lc_val > 0 else None
        else:
            obs_lc_id = p_lc_id
        obs_lc_rank = int(snap["light_cone_rank"]) if snap.get("light_cone_rank") is not None else p_lc_rank
        obs_relics = list(v2_relics_by_uid[uid_i]) if uid_i in v2_relics_by_uid else list(p_relics)
        effective_loadouts[uid_i] = (uid_i, obs_rank, obs_lc_id, obs_lc_rank, obs_relics)

    def _pre_battle_rng_hook(sim_inst: Any) -> None:
        attach_retarget_shuffle_provider(sim_inst, meta, ambiguous_out=[])
        if meta.v2_has_modifier_stream or meta.v2_rng_choices:
            attach_v2_rng_truth_providers(sim_inst, meta)

    # Round 0: 使用 CharacterDB + case.loadouts + 日志头部快照校准首轮战前面板
    team = build_vm_team(
        list(meta.team_names),
        db=char_db,
        loader=vm_loader,
        loadouts=effective_loadouts or None,
        enhanced_avatars=meta.enhanced_avatars,
        display_names=getattr(meta, "v2_avatar_names", None) or None,
    )
    if v2_snap_by_uid:
        for ent in team:
            uid_i = int(getattr(ent, "avatar_id", 0) or 0)
            snap = v2_snap_by_uid.get(uid_i)
            if not snap:
                continue
            if snap.get("rank") is not None:
                ent.eidolon = int(snap["rank"])
            extra = snap.get("extra_stats") if isinstance(snap.get("extra_stats"), Mapping) else {}
            if extra.get("BaseHP") is not None:
                ent.base_white_hp = float(extra["BaseHP"])
            if extra.get("BaseAttack") is not None:
                ent.base_white_atk = float(extra["BaseAttack"])
            if extra.get("BaseDefence") is not None:
                ent.base_white_def = float(extra["BaseDefence"])
            if extra.get("BaseSpeed") is not None:
                ent.base_white_speed = float(extra["BaseSpeed"])
    if meta.player_obs_speeds:
        for ent in team:
            uid_i = int(getattr(ent, "avatar_id", 0) or 0)
            cands = meta.player_obs_speeds.get(uid_i)
            if not cands:
                continue
            for obs_spd in cands:
                if int(obs_spd) == int(ent.base_speed) and 1e-4 < abs(obs_spd - ent.base_speed) < 0.999:
                    ent.base_speed = float(obs_spd)
                    break

    sim, _director, _stage_mode = build_stage_for_id(
        meta.stage_id,
        team,
        technique_users=effective_tech_users,
        force_data_driven=True,
        extra_maze_buff_ids=effective_extra_buffs,
        entry_element=meta.entry_element,
        entry_toughness=meta.entry_toughness,
        team_leader=meta.team_leader_name,
        initial_energies=effective_initial_energies,
        stage_factory=stage_factory,
        pre_battle_hook=_pre_battle_rng_hook,
    )
    if v2_snap_by_uid:
        calibrate_sim_from_v2_snapshots(sim, v2_snap_by_uid, skip_uids=())

    cand_pb_team: List[Dict[str, Any]] = [
        _entity_to_pre_battle_panel(
            slot,
            ent,
            v2_snap_by_uid.get(int(getattr(ent, "avatar_id", 0) or 0), {}),
            meta,
            vm_loader,
            sim=sim,
        )
        for slot, ent in enumerate(team)
    ]

    # Rounds 1..3: 以空 CharacterDB() 直接从 cand_pb_by_uid 构建并校验零校准不动点
    empty_db = CharacterDB()
    rounds_used = 0
    max_delta = 0.0
    for round_idx in range(1, 4):
        rounds_used = round_idx
        cand_pb_by_uid = {int(p["uid"]): p for p in cand_pb_team}
        team = build_vm_team(
            [int(u) for u in meta.team_uids],
            db=empty_db,
            loader=vm_loader,
            loadouts=None,
            enhanced_avatars=meta.enhanced_avatars,
            pre_battle_panels=cand_pb_by_uid,
            display_names=getattr(meta, "v2_avatar_names", None) or None,
        )
        before_stats = _snapshot_player_base_stats(team)
        sim, _director, _stage_mode = build_stage_for_id(
            meta.stage_id,
            team,
            technique_users=effective_tech_users,
            force_data_driven=True,
            extra_maze_buff_ids=effective_extra_buffs,
            entry_element=meta.entry_element,
            entry_toughness=meta.entry_toughness,
            team_leader=meta.team_leader_name,
            initial_energies=effective_initial_energies,
            stage_factory=stage_factory,
            pre_battle_hook=_pre_battle_rng_hook,
        )
        if v2_snap_by_uid:
            calibrate_sim_from_v2_snapshots(sim, v2_snap_by_uid, skip_uids=())
        after_stats = _snapshot_player_base_stats(team)
        max_delta = 0.0
        for uid_k, before_vec in before_stats.items():
            after_vec = after_stats.get(uid_k, before_vec)
            for b_val, a_val in zip(before_vec, after_vec):
                diff = abs(a_val - b_val)
                if diff > max_delta:
                    max_delta = diff
        cand_pb_team = [
            _entity_to_pre_battle_panel(
                slot,
                ent,
                v2_snap_by_uid.get(int(getattr(ent, "avatar_id", 0) or 0), {}),
                meta,
                vm_loader,
                sim=sim,
            )
            for slot, ent in enumerate(team)
        ]
        if max_delta < 1e-8:
            break

    return cand_pb_team, meta, rounds_used, max_delta


def _collect_sim_damage_trace(
    log_path: str,
    meta: LogMetadata,
    *,
    vm_loader: GameDataLoader,
) -> Tuple[List[SimHitRecord], Any]:
    """零 DB 完整运行一次 VM 对账回放，采集战前与战中全量伤害轨迹。"""
    player_uid_by_name: Dict[str, int] = {}
    for uid_raw, cname in zip(meta.team_uids, meta.team_names):
        if cname:
            player_uid_by_name[cname] = int(uid_raw)
    for uid_raw, aname in (meta.v2_avatar_names or {}).items():
        if aname:
            player_uid_by_name[aname] = int(uid_raw)
    for uid_str, cname in KNOWN_AVATAR_NAMES.items():
        player_uid_by_name.setdefault(cname, int(uid_str))

    enemy_uid_by_name: Dict[str, int] = {}
    for euid, ename in (meta.enemy_uid_map or {}).items():
        if ename:
            enemy_uid_by_name.setdefault(ename, int(euid))

    servant_uid_by_name: Dict[str, int] = {}
    for s_uid, s_name in SERVANT_NAMES.items():
        servant_uid_by_name[s_name] = int(s_uid) // 1000 if int(s_uid) >= 10000 else int(s_uid)

    sim_hits: List[SimHitRecord] = []
    in_battle = [False]

    def _pre_hook(sim_inst: Any) -> None:
        # 每次 non-crit 重跑都会调用 pre_battle_hook：重置以只保留最终收敛遍轨迹
        sim_hits.clear()
        in_battle[0] = False

        def _resolve_ref(raw_name: str, *, is_enemy_hint: bool = False) -> Tuple[str, int, bool]:
            nm = str(raw_name or "")
            if nm in ("__LEVEL__", "环境", "") or nm.startswith("BattleEvent_"):
                return ("Neutral", 1, False)
            ent = sim_inst.get_entity(nm)
            if ent is not None:
                if getattr(ent, "is_enemy", False):
                    euid = enemy_uid_by_name.get(nm, 0)
                    return ("Enemy", euid, False)
                if getattr(ent, "is_memosprite", False):
                    mname = getattr(ent, "master_name", "") or ""
                    ment = sim_inst.get_entity(mname) if mname else None
                    muid = (
                        int(getattr(ment, "avatar_id", 0) or 0)
                        if ment is not None
                        else player_uid_by_name.get(mname, 0)
                    )
                    if muid > 0:
                        servant_uid_by_name[nm] = muid
                    return ("Player", muid, True)
                aid = int(getattr(ent, "avatar_id", 0) or 0)
                if aid > 0:
                    return ("Player", aid, False)
            if nm in enemy_uid_by_name:
                return ("Enemy", enemy_uid_by_name[nm], False)
            if nm in player_uid_by_name:
                return ("Player", player_uid_by_name[nm], False)
            if nm in servant_uid_by_name:
                return ("Player", servant_uid_by_name[nm], True)
            if nm.endswith(" (忆灵)"):
                base_nm = nm[:-5].strip()
                if base_nm in player_uid_by_name:
                    return ("Player", player_uid_by_name[base_nm], True)
            return ("Enemy" if is_enemy_hint else "Neutral", 0, False)

        def _on_evt(evt: Any) -> None:
            if isinstance(evt, DamageAppliedEvent):
                a_team, a_uid, a_serv = _resolve_ref(evt.attacker_name)
                t_team, t_uid, _t_serv = _resolve_ref(evt.target_name, is_enemy_hint=(a_team != "Enemy"))
                dtype = str(getattr(evt.damage_type, "value", "") or getattr(evt, "damage_tag", "") or "")
                ab_nm = str(getattr(sim_inst, "_diag_last_dmg_ability", "") or "")
                mod_nm = str(getattr(sim_inst, "_diag_last_dmg_modifier", "") or "")
                sim_act_id = int(getattr(evt, "action_id", 0) or getattr(sim_inst, "current_action_id", 0) or 0)
                sim_wave_id = int(getattr(sim_inst, "_diag_last_dmg_wave", 0) or 0)
                sim_hits.append(
                    SimHitRecord(
                        is_pre_battle=not in_battle[0],
                        av=float(getattr(evt, "av", 0.0) or 0.0),
                        attacker_team=a_team,
                        attacker_uid=a_uid,
                        attacker_is_servant=a_serv,
                        target_team=t_team,
                        target_uid=t_uid,
                        damage=float(getattr(evt, "damage", 0.0) or 0.0),
                        is_crit=bool(getattr(evt, "is_crit", False)),
                        damage_type=dtype,
                        ability_name=ab_nm,
                        modifier_name=mod_nm,
                        sim_action_id=sim_act_id,
                        sim_wave_id=sim_wave_id,
                    )
                )
            elif isinstance(evt, WeaknessBreakEvent):
                brk_dmg = float(getattr(evt, "break_damage", 0.0) or 0.0)
                if brk_dmg <= 0.0:
                    return
                a_team, a_uid, a_serv = _resolve_ref(evt.breaker_name)
                t_team, t_uid, _t_serv = _resolve_ref(evt.target_name, is_enemy_hint=True)
                ab_nm = str(getattr(sim_inst, "_diag_last_dmg_ability", "") or "")
                sim_act_id = int(getattr(sim_inst, "current_action_id", 0) or 0)
                sim_wave_id = int(getattr(sim_inst, "_diag_last_dmg_wave", 0) or 0)
                sim_hits.append(
                    SimHitRecord(
                        is_pre_battle=not in_battle[0],
                        av=float(getattr(evt, "av", 0.0) or 0.0),
                        attacker_team=a_team,
                        attacker_uid=a_uid,
                        attacker_is_servant=a_serv,
                        target_team=t_team,
                        target_uid=t_uid,
                        damage=brk_dmg,
                        is_crit=False,
                        damage_type="Break",
                        ability_name=ab_nm,
                        modifier_name="TriggerStanceCountDown_Test" if not ab_nm else "",
                        sim_action_id=sim_act_id,
                        sim_wave_id=sim_wave_id,
                    )
                )

        def _on_direct_dmg(
            *,
            av: float,
            attacker_name: str,
            target_name: str,
            damage: float,
            damage_type: str,
            ability_name: str,
            modifier_name: str,
            action_id: int,
            wave_id: int,
        ) -> None:
            a_team, a_uid, a_serv = _resolve_ref(attacker_name)
            t_team, t_uid, _t_serv = _resolve_ref(target_name, is_enemy_hint=(a_team != "Enemy"))
            sim_hits.append(
                SimHitRecord(
                    is_pre_battle=not in_battle[0],
                    av=round(float(av or 0.0), 2),
                    attacker_team=a_team,
                    attacker_uid=a_uid,
                    attacker_is_servant=a_serv,
                    target_team=t_team,
                    target_uid=t_uid,
                    damage=float(damage or 0.0),
                    is_crit=False,
                    damage_type=str(damage_type or "True"),
                    ability_name=str(ability_name or ""),
                    modifier_name=str(modifier_name or ""),
                    sim_action_id=int(action_id or 0),
                    sim_wave_id=int(wave_id or 0),
                )
            )

        sim_inst._diag_direct_damage_cb = _on_direct_dmg
        sim_inst.event_bus.subscribe(DamageAppliedEvent, _on_evt)
        sim_inst.event_bus.subscribe(WeaknessBreakEvent, _on_evt)

    def _ready_hook(_sim_inst: Any) -> None:
        in_battle[0] = True

    report = reconcile_log(
        log_path,
        db=CharacterDB(),
        loader=vm_loader,
        force_data_driven=True,
        pre_battle_hook=_pre_hook,
        on_sim_ready=_ready_hook,
    )
    return sim_hits, report


@dataclass(frozen=True)
class _ParsedLogDamage:
    idx: int
    is_pre: bool
    cur_av: float
    av_tol: float
    atk_team: str
    atk_uid: int
    atk_is_snapshot: bool
    tgt_team: str
    tgt_uid: int
    dmg_val: float
    is_crit: Any
    dmg_type: str


def _tgt_team_compatible(log_tgt_team: str, rec_tgt_team: str) -> bool:
    return not (log_tgt_team and rec_tgt_team and log_tgt_team != rec_tgt_team)


def _compute_hit_match_metrics(
    rec: SimHitRecord,
    cur_av: float,
    av_tol: float,
    dmg_val: float,
    is_crit: Any,
    dmg_type: str,
) -> Optional[Tuple[int, int, float, float, float]]:
    dt = abs(rec.av - cur_av)
    if dt > av_tol:
        return None

    abs_err = abs(rec.damage - dmg_val)
    rel_err = (abs_err / dmg_val) if dmg_val > 1e-6 else abs_err
    crit_mismatch = 1 if (is_crit is not None and bool(is_crit) != rec.is_crit) else 0
    type_mismatch = 0
    if dmg_type and rec.damage_type:
        if dmg_type == "Break" and rec.damage_type != "Break":
            type_mismatch = 1
        elif dmg_type == "DoT" and rec.damage_type != "DoT":
            type_mismatch = 1
        elif dmg_type == "Servant" and not rec.attacker_is_servant:
            type_mismatch = 1
    return (type_mismatch, crit_mismatch, dt, rel_err, abs_err)


def _match_log_damages_to_sim(
    events: Sequence[Mapping[str, Any]],
    sim_hits: Sequence[SimHitRecord],
    *,
    used_out: Optional[Set[int]] = None,
    parsed_out: Optional[Dict[int, _ParsedLogDamage]] = None,
) -> Dict[int, SimHitRecord]:
    """按战前/战中阶段、AV、攻击方、受击方与伤害量将日志 `OnDamage` 匹配到 `SimHitRecord`。"""
    by_key: Dict[Tuple[bool, str, int, str, int], List[int]] = {}
    for s_idx, rec in enumerate(sim_hits):
        key = (rec.is_pre_battle, rec.attacker_team, rec.attacker_uid, rec.target_team, rec.target_uid)
        by_key.setdefault(key, []).append(s_idx)

    used: Set[int] = set()
    matched: Dict[int, SimHitRecord] = {}
    matched_sim_idx: Dict[int, int] = {}
    parsed_by_idx: Dict[int, _ParsedLogDamage] = {}
    unmatched_dmgs: List[_ParsedLogDamage] = []
    battle_started = False
    cur_av = 0.0

    def _bind(log_idx: int, s_idx: int) -> None:
        used.add(s_idx)
        matched[log_idx] = sim_hits[s_idx]
        matched_sim_idx[log_idx] = s_idx

    for idx, obj in enumerate(events):
        ev = obj.get("event")
        data = obj.get("data") or {}
        if ev == "OnBattleBegin":
            battle_started = True
            continue
        if ev == "OnTurnBegin":
            cur_av = float(data.get("action_value", cur_av) or 0.0)
            continue
        if ev != "OnDamage":
            continue

        atk_ref = data.get("attacker") or {}
        atk_det = data.get("attacker_detail") or {}
        atk_team = str(atk_ref.get("team") or "")
        atk_is_snapshot = str(atk_det.get("entity_type") or "") == "Snapshot"
        if atk_det.get("entity_type") in ("LevelEntity", "BattleEvent"):
            atk_team = "Neutral"
            atk_uid = 1
        elif atk_team == "Neutral":
            atk_uid = 1
        else:
            atk_uid = int(atk_ref.get("uid") or 0)

        tgt_ref = data.get("target") or {}
        tgt_team = str(tgt_ref.get("team") or "")
        tgt_uid = int(tgt_ref.get("uid") or 0)
        dmg_val = float(data.get("damage", 0.0) or 0.0)
        is_crit = data.get("is_crit")
        dmg_type = str(data.get("type") or "")
        is_pre = not battle_started
        av_tol = 0.05 if is_pre else 0.25

        ld = _ParsedLogDamage(
            idx=idx,
            is_pre=is_pre,
            cur_av=cur_av,
            av_tol=av_tol,
            atk_team=atk_team,
            atk_uid=atk_uid,
            atk_is_snapshot=atk_is_snapshot,
            tgt_team=tgt_team,
            tgt_uid=tgt_uid,
            dmg_val=dmg_val,
            is_crit=is_crit,
            dmg_type=dmg_type,
        )
        parsed_by_idx[idx] = ld

        cands = by_key.get((is_pre, atk_team, atk_uid, tgt_team, tgt_uid), ())
        best_s_idx: Optional[int] = None
        best_score: Optional[Tuple[int, int, int, float, float, int]] = None

        for s_idx in cands:
            if s_idx in used:
                continue
            rec = sim_hits[s_idx]
            metrics = _compute_hit_match_metrics(rec, cur_av, av_tol, dmg_val, is_crit, dmg_type)
            if metrics is None:
                continue
            type_mismatch, crit_mismatch, dt, rel_err, abs_err = metrics
            if atk_team in ("Player", "Neutral") and tgt_team == "Enemy":
                if rel_err >= 0.02 and abs_err >= 1.0:
                    continue
                exact_tier = 0 if rel_err < 1e-4 else (1 if rel_err < 1e-2 else 2)
            else:
                # 敌方对玩家伤害不要求精确乘区阈值（部分日志不校验敌方攻防面板）
                exact_tier = 0 if rel_err < 1e-3 else (1 if rel_err < 0.1 else 2)

            score = (exact_tier, type_mismatch, crit_mismatch, dt, rel_err, s_idx)
            if best_score is None or score < best_score:
                best_score = score
                best_s_idx = s_idx

        if best_s_idx is not None:
            _bind(idx, best_s_idx)
        else:
            unmatched_dmgs.append(ld)

    if unmatched_dmgs:
        # Pass 2a: 兜底虚构叙事波次补怪 UID 漂移或空 target ({}) 的精确伤害匹配
        by_attacker: Dict[Tuple[bool, str, int], List[int]] = {}
        for s_idx, rec in enumerate(sim_hits):
            if s_idx not in used:
                by_attacker.setdefault((rec.is_pre_battle, rec.attacker_team, rec.attacker_uid), []).append(s_idx)

        still_unmatched: List[_ParsedLogDamage] = []
        for ld in unmatched_dmgs:
            cands2 = by_attacker.get((ld.is_pre, ld.atk_team, ld.atk_uid), ())
            best_s_idx2: Optional[int] = None
            best_score2: Optional[Tuple[int, int, float, float, int]] = None

            for s_idx in cands2:
                if s_idx in used:
                    continue
                rec = sim_hits[s_idx]
                if not _tgt_team_compatible(ld.tgt_team, rec.target_team):
                    continue
                metrics = _compute_hit_match_metrics(
                    rec, ld.cur_av, ld.av_tol, ld.dmg_val, ld.is_crit, ld.dmg_type
                )
                if metrics is None:
                    continue
                type_mismatch, crit_mismatch, dt, rel_err, abs_err = metrics
                if rel_err >= 5e-4 and abs_err >= 0.05:
                    continue
                score2 = (type_mismatch, crit_mismatch, dt, rel_err, s_idx)
                if best_score2 is None or score2 < best_score2:
                    best_score2 = score2
                    best_s_idx2 = s_idx

            if best_s_idx2 is not None:
                _bind(ld.idx, best_s_idx2)
            else:
                still_unmatched.append(ld)

        # Pass 2b: 兜底敌方 Snapshot DoT 与 Enemy->Enemy 波次自爆 UID 漂移
        by_enemy_tgt: Dict[Tuple[bool, str, int], List[int]] = {}
        by_enemy_to_enemy: Dict[bool, List[int]] = {}
        for s_idx, rec in enumerate(sim_hits):
            if s_idx in used or rec.attacker_team != "Enemy":
                continue
            by_enemy_tgt.setdefault((rec.is_pre_battle, rec.target_team, rec.target_uid), []).append(s_idx)
            if rec.target_team == "Enemy":
                by_enemy_to_enemy.setdefault(rec.is_pre_battle, []).append(s_idx)

        after_pass2b: List[_ParsedLogDamage] = []
        for ld in still_unmatched:
            matched_2b: Optional[int] = None
            if ld.atk_team == "Enemy" and (
                ld.atk_is_snapshot or (ld.dmg_type == "DoT" and ld.tgt_team == "Player")
            ):
                best_score_snap: Optional[Tuple[int, int, int, float, float, int]] = None
                for s_idx in by_enemy_tgt.get((ld.is_pre, ld.tgt_team, ld.tgt_uid), ()):
                    if s_idx in used:
                        continue
                    rec = sim_hits[s_idx]
                    if ld.dmg_type == "DoT" and rec.damage_type != "DoT":
                        continue
                    metrics = _compute_hit_match_metrics(
                        rec, ld.cur_av, ld.av_tol, ld.dmg_val, ld.is_crit, ld.dmg_type
                    )
                    if metrics is None:
                        continue
                    type_mismatch, crit_mismatch, dt, rel_err, _abs_err = metrics
                    exact_tier = 0 if rel_err < 1e-3 else (1 if rel_err < 0.1 else 2)
                    score_snap = (exact_tier, type_mismatch, crit_mismatch, dt, rel_err, s_idx)
                    if best_score_snap is None or score_snap < best_score_snap:
                        best_score_snap = score_snap
                        matched_2b = s_idx
            elif ld.atk_team == "Enemy" and ld.tgt_team == "Enemy":
                best_score_ee: Optional[Tuple[int, int, int, float, float, int]] = None
                for s_idx in by_enemy_to_enemy.get(ld.is_pre, ()):
                    if s_idx in used:
                        continue
                    rec = sim_hits[s_idx]
                    metrics = _compute_hit_match_metrics(
                        rec, ld.cur_av, ld.av_tol, ld.dmg_val, ld.is_crit, ld.dmg_type
                    )
                    if metrics is None:
                        continue
                    type_mismatch, crit_mismatch, dt, rel_err, abs_err = metrics
                    if rel_err >= 5e-4 and abs_err >= 0.05:
                        continue
                    tgt_mismatch = 0 if rec.target_uid == ld.tgt_uid else 1
                    score_ee = (tgt_mismatch, type_mismatch, crit_mismatch, dt, rel_err, s_idx)
                    if best_score_ee is None or score_ee < best_score_ee:
                        best_score_ee = score_ee
                        matched_2b = s_idx

            if matched_2b is not None:
                _bind(ld.idx, matched_2b)
            else:
                after_pass2b.append(ld)

        # Pass 2c: 战前阶段（is_pre=True）秘技/破韧数值或暴击差异时的精确 5 元组兜底
        after_pass2c: List[_ParsedLogDamage] = []
        for ld in after_pass2b:
            if not ld.is_pre:
                after_pass2c.append(ld)
                continue
            ev_data = events[ld.idx].get("data") or {}
            log_ab = str(ev_data.get("ability_name") or "").strip()
            log_mod = str(ev_data.get("modifier_name") or "").strip()
            best_s2c: Optional[int] = None
            best_score2c: Optional[Tuple[int, int, float, float, int]] = None
            for s_idx in by_key.get((True, ld.atk_team, ld.atk_uid, ld.tgt_team, ld.tgt_uid), ()):
                if s_idx in used:
                    continue
                rec = sim_hits[s_idx]
                if (ld.dmg_type == "Break") != (rec.damage_type == "Break"):
                    continue
                metrics = _compute_hit_match_metrics(
                    rec, ld.cur_av, ld.av_tol, ld.dmg_val, ld.is_crit, ld.dmg_type
                )
                if metrics is None:
                    continue
                _type_mismatch, crit_mismatch, dt, rel_err, _abs_err = metrics
                if log_ab or log_mod:
                    ab_ok = bool(log_ab and log_ab in (rec.ability_name, rec.modifier_name))
                    mod_ok = bool(log_mod and log_mod == rec.modifier_name)
                    ab_mod_mismatch = 0 if (ab_ok or mod_ok) else 1
                else:
                    ab_mod_mismatch = 0
                score2c = (ab_mod_mismatch, crit_mismatch, dt, rel_err, s_idx)
                if best_score2c is None or score2c < best_score2c:
                    best_score2c = score2c
                    best_s2c = s_idx
            if best_s2c is not None:
                _bind(ld.idx, best_s2c)
            else:
                after_pass2c.append(ld)

        # Pass 3: 昔涟等真伤合并（直伤+破韧合并为 1 条 OnAfterHitAll True SimHitRecord）精确拆分匹配
        split_used_sim: Set[int] = set()
        remaining_true_by_atk: Dict[Tuple[bool, str, int], List[_ParsedLogDamage]] = {}
        for ld in after_pass2c:
            if ld.dmg_type == "True":
                remaining_true_by_atk.setdefault((ld.is_pre, ld.atk_team, ld.atk_uid), []).append(ld)

        # Pass 3a: 1 条未消耗 True SimHitRecord 对应 2 条未匹配 True OnDamage
        for s_idx, rec in enumerate(sim_hits):
            if s_idx in used or rec.damage_type != "True" or rec.damage <= 1e-6:
                continue
            pool = [
                ld
                for ld in remaining_true_by_atk.get((rec.is_pre_battle, rec.attacker_team, rec.attacker_uid), ())
                if ld.idx not in matched
                and _tgt_team_compatible(ld.tgt_team, rec.target_team)
                and abs(rec.av - ld.cur_av) <= ld.av_tol
            ]
            if len(pool) < 2:
                continue
            best_pair: Optional[Tuple[int, int]] = None
            best_pair_score: Optional[Tuple[int, float, float, int, int]] = None
            for p_pos in range(len(pool)):
                ld1 = pool[p_pos]
                dt1 = abs(rec.av - ld1.cur_av)
                for q_pos in range(p_pos + 1, len(pool)):
                    ld2 = pool[q_pos]
                    total_pair = ld1.dmg_val + ld2.dmg_val
                    abs_err = abs(total_pair - rec.damage)
                    rel_err = abs_err / rec.damage
                    if rel_err >= 5e-4 and abs_err >= 0.05:
                        continue
                    tgt_miss = 0 if (ld1.tgt_uid == rec.target_uid or ld2.tgt_uid == rec.target_uid) else 1
                    dt2 = abs(rec.av - ld2.cur_av)
                    p_score = (tgt_miss, rel_err, dt1 + dt2, ld1.idx, ld2.idx)
                    if best_pair_score is None or p_score < best_pair_score:
                        best_pair_score = p_score
                        best_pair = (ld1.idx, ld2.idx)
            if best_pair is not None:
                _bind(best_pair[0], s_idx)
                _bind(best_pair[1], s_idx)
                split_used_sim.add(s_idx)

        # Pass 3b: 单条剩余未匹配 True OnDamage 补配到已匹配且 damage 偏大的 True SimHitRecord
        already_matched_true = [
            (m_idx, s_idx)
            for m_idx, s_idx in matched_sim_idx.items()
            if s_idx not in split_used_sim and sim_hits[s_idx].damage_type == "True"
        ]
        for ld_u in after_pass2c:
            if ld_u.idx in matched or ld_u.dmg_type != "True":
                continue
            best_s3b: Optional[int] = None
            best_score3b: Optional[Tuple[int, int, float, float, int]] = None
            for m_idx, s_idx in already_matched_true:
                if s_idx in split_used_sim:
                    continue
                rec = sim_hits[s_idx]
                if (rec.is_pre_battle, rec.attacker_team, rec.attacker_uid) != (ld_u.is_pre, ld_u.atk_team, ld_u.atk_uid):
                    continue
                if not _tgt_team_compatible(ld_u.tgt_team, rec.target_team):
                    continue
                dt_u = abs(rec.av - ld_u.cur_av)
                if dt_u > ld_u.av_tol or rec.damage <= 1e-6:
                    continue
                ld_m = parsed_by_idx[m_idx]
                if rec.damage <= ld_m.dmg_val:
                    continue
                abs_err = abs((ld_m.dmg_val + ld_u.dmg_val) - rec.damage)
                rel_err = abs_err / rec.damage
                if rel_err >= 5e-4 and abs_err >= 0.05:
                    continue
                tgt_miss = 0 if ld_u.tgt_uid == rec.target_uid else (1 if ld_m.tgt_uid == rec.target_uid else 2)
                pair_diff = 0 if ld_u.tgt_uid == ld_m.tgt_uid else 1
                score3b = (tgt_miss, pair_diff, rel_err, dt_u, m_idx)
                if best_score3b is None or score3b < best_score3b:
                    best_score3b = score3b
                    best_s3b = s_idx
            if best_s3b is not None:
                split_used_sim.add(best_s3b)
                matched[ld_u.idx] = sim_hits[best_s3b]
                matched_sim_idx[ld_u.idx] = best_s3b

    if used_out is not None:
        used_out.clear()
        used_out.update(used)
    if parsed_out is not None:
        parsed_out.clear()
        parsed_out.update(parsed_by_idx)

    return matched


def _detect_nested_damage_links(
    events: Sequence[Mapping[str, Any]],
) -> Tuple[Dict[int, int], Dict[int, List[int]]]:
    """基于 `hp_initial`/`hp_final`/`damage`/`overkill_damage` 不变量还原 `OnDamage` 父子嵌套链。"""
    nested_parent: Dict[int, int] = {}
    nested_children: Dict[int, List[int]] = {}
    segment_damages: List[int] = []

    def _flush_segment() -> None:
        if len(segment_damages) < 2:
            segment_damages.clear()
            return
        # 从前向后扫描可能的父事件（真实顺序是子事件先 Finish/Emit，父事件随后 Emit）
        for pos, outer_idx in enumerate(segment_damages):
            od = (events[outer_idx].get("data") or {})
            if od.get("hp_initial") is None or od.get("hp_final") is None:
                continue
            hp_i = float(od["hp_initial"])
            hp_f = float(od["hp_final"])
            dmg = float(od.get("damage", 0.0) or 0.0)
            overkill = float(od.get("overkill_damage", 0.0) or 0.0)
            effective_self_hp = max(0.0, dmg - overkill)
            expected_after_outer = hp_i - effective_self_hp
            if expected_after_outer <= hp_f + 0.5:
                continue

            tgt_uid = int((od.get("target") or {}).get("uid") or 0)
            if tgt_uid <= 0:
                continue

            # 向前找目标相同的未嵌套 OnDamage 链：末环 hp_final == outer.hp_final 且首环 hp_initial == expected_after_outer
            chain: List[int] = []
            need_hp_f = hp_f
            for back_pos in range(pos - 1, -1, -1):
                cand_idx = segment_damages[back_pos]
                if cand_idx in nested_parent:
                    continue
                cd = (events[cand_idx].get("data") or {})
                c_tgt = int((cd.get("target") or {}).get("uid") or 0)
                if c_tgt != tgt_uid:
                    continue
                if cd.get("hp_initial") is None or cd.get("hp_final") is None:
                    continue
                c_i = float(cd["hp_initial"])
                c_f = float(cd["hp_final"])
                if abs(c_f - need_hp_f) < 1.0:
                    chain.append(cand_idx)
                    need_hp_f = c_i
                    if abs(need_hp_f - expected_after_outer) < 1.0:
                        chain.reverse()
                        for inner_idx in chain:
                            nested_parent[inner_idx] = outer_idx
                            nested_children.setdefault(outer_idx, []).append(inner_idx)
                        break

        segment_damages.clear()

    for idx, obj in enumerate(events):
        ev = obj.get("event")
        if ev in ("OnSetBattleLineup", "OnBattleBegin", "OnTurnBegin", "OnUseSkill", "OnTurnEnd", "OnBattleEnd"):
            _flush_segment()
        elif ev == "OnDamage":
            segment_damages.append(idx)
    _flush_segment()
    return nested_parent, nested_children


@dataclass
class _ActionWaveState:
    bound_use_id: Optional[int] = None
    bound_source_use_id: Optional[int] = None
    attack_id: int = 0
    hit_in_attack: int = 0
    wave_attacker_key: Optional[Tuple[str, int]] = None
    wave_ability: Optional[str] = None
    wave_formula_type: Optional[str] = None
    wave_attack_type: Optional[str] = None
    wave_skill_effect: Optional[str] = None
    wave_targets_seen: List[Tuple[str, int]] = None  # type: ignore[assignment]
    wave_dbaps_seen: List[int] = None  # type: ignore[assignment]

    def __post_init__(self) -> None:
        if self.wave_targets_seen is None:
            self.wave_targets_seen = []
        if self.wave_dbaps_seen is None:
            self.wave_dbaps_seen = []


def reconstruct_event_telemetry(
    events: List[Dict[str, Any]],
    matched_sim_by_idx: Mapping[int, SimHitRecord] = (),  # type: ignore[assignment]
    *,
    overwrite_telemetry: bool = False,
) -> Dict[str, int]:
    """按 `veritas-srsim/src/v2.rs` `DamageTelemetryTracker` 精确还原事件遥测字段。"""
    nested_parent, nested_children = _detect_nested_damage_links(events)
    if not isinstance(matched_sim_by_idx, Mapping):
        matched_sim_by_idx = {}

    battle_started = False
    next_action_id = 0
    current_action_id = 0
    current_action_caster: Tuple[str, int] = ("", 0)
    last_damage_action_id = 0
    pending_turn_without_action = False
    pre_battle_action_by_caster: Dict[Tuple[str, int], int] = {}
    action_by_use_id: Dict[int, int] = {}
    action_waves: Dict[int, _ActionWaveState] = {}

    skills_tagged = 0
    dmg_tagged = 0
    filled_ab = 0
    filled_mod = 0
    nested_count = len(nested_parent)

    def _alloc_action(caster_key: Tuple[str, int]) -> int:
        nonlocal next_action_id, current_action_id, current_action_caster, pending_turn_without_action
        next_action_id += 1
        aid = next_action_id
        current_action_id = aid
        current_action_caster = caster_key
        pending_turn_without_action = False
        action_waves.setdefault(aid, _ActionWaveState())
        return aid

    def _fill_ab_mod_and_probe(dmg_idx: int) -> Tuple[Tuple[str, int], bool, Optional[int], Optional[int], str, Optional[str], Optional[str], Optional[str], Optional[str], Tuple[str, int], int]:
        nonlocal filled_ab, filled_mod
        data = events[dmg_idx].get("data") or {}
        sim_hit = matched_sim_by_idx.get(dmg_idx)

        raw_ab = str(data.get("ability_name") or "").strip()
        raw_mod = str(data.get("modifier_name") or "").strip()

        if not raw_mod and sim_hit is not None and sim_hit.modifier_name:
            data["modifier_name"] = sim_hit.modifier_name
            raw_mod = sim_hit.modifier_name
            filled_mod += 1

        if not raw_ab:
            cand_ab = ""
            if sim_hit is not None and sim_hit.ability_name:
                cand_ab = sim_hit.ability_name
            elif raw_mod:
                cand_ab = raw_mod
            if cand_ab:
                data["ability_name"] = cand_ab
                raw_ab = cand_ab
                filled_ab += 1

        atk_ref = data.get("attacker") or {}
        atk_det = data.get("attacker_detail") or {}
        atk_team = str(atk_ref.get("team") or "")
        atk_uid = int(atk_ref.get("uid") or 0)
        is_level_entity = (atk_det.get("entity_type") == "LevelEntity") or (atk_team == "Neutral")
        attacker_key = ("Neutral", 1) if is_level_entity else (atk_team, atk_uid)

        tgt_ref = data.get("target") or {}
        defender_key = (str(tgt_ref.get("team") or ""), int(tgt_ref.get("uid") or 0))

        formula_type = str(data.get("formula_type") or "") or None
        raw_attack_type = str(data.get("type") or "") or None
        skill_effect = str(data.get("skill_effect") or "")
        skill_effect_opt = None if (not skill_effect or skill_effect == "Unknown") else skill_effect
        ability_opt = raw_ab or None

        is_dot = raw_attack_type == "DoT"
        is_break_trigger = formula_type == "ByBreakDamage" and (
            raw_ab.startswith(("M", "_M_", "TriggerStance"))
        )
        is_follow_trigger = bool(raw_mod) or is_level_entity or is_dot or is_break_trigger

        owner_use_id: Optional[int] = None
        if not overwrite_telemetry and data.get("ability_use_id") is not None:
            owner_use_id = int(data["ability_use_id"])
        elif sim_hit is not None and sim_hit.sim_action_id > 0 and not is_follow_trigger:
            owner_use_id = int(sim_hit.sim_action_id)

        source_use_id: Optional[int] = None
        if sim_hit is not None and sim_hit.sim_action_id > 0 and is_follow_trigger:
            source_use_id = int(sim_hit.sim_action_id)

        dbap_id = int(sim_hit.sim_wave_id) if (sim_hit is not None and sim_hit.sim_wave_id > 0) else 0

        return (
            attacker_key,
            is_follow_trigger,
            owner_use_id,
            source_use_id,
            "1" if is_level_entity else "0",
            ability_opt,
            formula_type,
            raw_attack_type,
            skill_effect_opt,
            defender_key,
            dbap_id,
        )

    def _process_nested_children(parent_idx: int, action_id: int, attack_id: int, parent_hit_id: int, depth: int) -> None:
        nonlocal dmg_tagged
        for child_idx in nested_children.get(parent_idx, ()):
            _fill_ab_mod_and_probe(child_idx)
            st = action_waves.setdefault(action_id, _ActionWaveState())
            st.hit_in_attack += 1
            c_hit_id = st.hit_in_attack
            cdata = events[child_idx].get("data")
            if isinstance(cdata, dict):
                if overwrite_telemetry or cdata.get("action_id") is None:
                    cdata["action_id"] = action_id
                if overwrite_telemetry or cdata.get("attack_id") is None:
                    cdata["attack_id"] = attack_id
                if overwrite_telemetry or cdata.get("hit_id") is None:
                    cdata["hit_id"] = c_hit_id
                if overwrite_telemetry or cdata.get("hit_depth") is None:
                    cdata["hit_depth"] = depth
                if overwrite_telemetry or cdata.get("parent_hit_id") is None:
                    cdata["parent_hit_id"] = parent_hit_id
                dmg_tagged += 1
            _process_nested_children(child_idx, action_id, attack_id, c_hit_id, depth + 1)

    for idx, obj in enumerate(events):
        ev = obj.get("event")
        data = obj.get("data")
        if not isinstance(data, dict):
            continue

        if ev == "OnSetBattleLineup":
            battle_started = False
            next_action_id = 0
            current_action_id = 0
            current_action_caster = ("", 0)
            last_damage_action_id = 0
            pending_turn_without_action = False
            pre_battle_action_by_caster.clear()
            action_by_use_id.clear()
            action_waves.clear()
        elif ev == "OnBattleBegin":
            battle_started = True
            last_damage_action_id = 0
            pre_battle_action_by_caster.clear()
            pending_turn_without_action = True
        elif ev == "OnTurnBegin":
            last_damage_action_id = 0
            pending_turn_without_action = True
        elif ev == "OnUseSkill":
            skill = data.get("skill") or {}
            sk_id = int(skill.get("skill_config_id") or 0)
            sk_type = str(skill.get("type") or "")
            if sk_id <= 0:
                continue
            if not battle_started and sk_type not in ("Maze", "MazeNormal"):
                continue
            av_ref = data.get("avatar") or {}
            c_ref = data.get("caster") or {}
            caster_team = str(c_ref.get("team") or av_ref.get("team") or "")
            caster_uid = int(c_ref.get("uid") or av_ref.get("uid") or 0)
            caster_key = (caster_team, caster_uid)
            if battle_started:
                last_damage_action_id = 0
            aid = _alloc_action(caster_key)
            if not battle_started and caster_uid > 0:
                pre_battle_action_by_caster[caster_key] = aid
            if overwrite_telemetry or data.get("action_id") is None:
                data["action_id"] = aid
            skills_tagged += 1
        elif ev == "OnDamage":
            if idx in nested_parent:
                # 将在外层父事件结算时同步作为 depth=2+ 子节点递归分配
                continue

            (
                attacker_key,
                is_follow_trigger,
                owner_use_id,
                source_use_id,
                lvl_flag,
                ability_opt,
                formula_type,
                raw_attack_type,
                skill_effect_opt,
                defender_key,
                dbap_id,
            ) = _fill_ab_mod_and_probe(idx)
            is_level_entity = (lvl_flag == "1")

            if not battle_started:
                if not is_level_entity:
                    if attacker_key in pre_battle_action_by_caster:
                        action_id = pre_battle_action_by_caster[attacker_key]
                    elif last_damage_action_id > 0:
                        action_id = last_damage_action_id
                    elif current_action_id > 0:
                        action_id = current_action_id
                    else:
                        action_id = _alloc_action(attacker_key)
                else:
                    if source_use_id is not None and source_use_id in action_by_use_id:
                        action_id = action_by_use_id[source_use_id]
                    elif last_damage_action_id > 0:
                        action_id = last_damage_action_id
                    elif current_action_id > 0:
                        action_id = current_action_id
                    else:
                        action_id = _alloc_action(attacker_key)
            elif not is_follow_trigger and owner_use_id is not None and owner_use_id in action_by_use_id:
                action_id = action_by_use_id[owner_use_id]
                pending_turn_without_action = False
            elif pending_turn_without_action or current_action_id == 0:
                action_id = _alloc_action(attacker_key)
            elif (not is_follow_trigger) and owner_use_id is not None:
                cur_aid = current_action_id
                st_cur = action_waves.setdefault(cur_aid, _ActionWaveState())
                if st_cur.bound_use_id is None and current_action_caster == attacker_key:
                    st_cur.bound_use_id = owner_use_id
                    same_action = True
                elif st_cur.bound_use_id == owner_use_id:
                    same_action = True
                elif source_use_id is not None and st_cur.bound_source_use_id == source_use_id:
                    same_action = True
                else:
                    same_action = False
                action_id = cur_aid if same_action else _alloc_action(attacker_key)
            elif source_use_id is not None and source_use_id in action_by_use_id:
                action_id = action_by_use_id[source_use_id]
            elif last_damage_action_id > 0:
                action_id = last_damage_action_id
            else:
                action_id = current_action_id

            last_damage_action_id = action_id

            if not is_follow_trigger and owner_use_id is not None:
                action_by_use_id.setdefault(owner_use_id, action_id)

            st = action_waves.setdefault(action_id, _ActionWaveState())
            if not is_follow_trigger:
                if st.bound_use_id is None and owner_use_id is not None:
                    st.bound_use_id = owner_use_id
                if st.bound_source_use_id is None and source_use_id is not None:
                    st.bound_source_use_id = source_use_id

            is_bounce = (skill_effect_opt == "Bounce")
            dbap_cycled = (
                (not is_bounce)
                and dbap_id != 0
                and len(st.wave_dbaps_seen) >= 2
                and (dbap_id in st.wave_dbaps_seen)
                and st.wave_dbaps_seen[-1] != dbap_id
            )
            bounce_changed_dbap = (
                is_bounce
                and dbap_id != 0
                and len(st.wave_dbaps_seen) > 0
                and st.wave_dbaps_seen[0] != dbap_id
            )
            repeated_target = (
                (not is_bounce)
                and defender_key[1] != 0
                and (defender_key in st.wave_targets_seen)
            )

            need_new_wave = (
                st.attack_id == 0
                or st.wave_attacker_key != attacker_key
                or st.wave_ability != ability_opt
                or st.wave_formula_type != formula_type
                or st.wave_attack_type != raw_attack_type
                or st.wave_skill_effect != skill_effect_opt
                or bounce_changed_dbap
                or repeated_target
                or dbap_cycled
            )
            if need_new_wave:
                st.attack_id += 1
                st.hit_in_attack = 0
                st.wave_attacker_key = attacker_key
                st.wave_ability = ability_opt
                st.wave_formula_type = formula_type
                st.wave_attack_type = raw_attack_type
                st.wave_skill_effect = skill_effect_opt
                st.wave_targets_seen.clear()
                st.wave_dbaps_seen.clear()

            st.hit_in_attack += 1
            if defender_key[1] != 0 and defender_key not in st.wave_targets_seen:
                st.wave_targets_seen.append(defender_key)
            if dbap_id != 0 and (not st.wave_dbaps_seen or st.wave_dbaps_seen[-1] != dbap_id):
                st.wave_dbaps_seen.append(dbap_id)

            attack_id = st.attack_id
            hit_id = st.hit_in_attack
            if overwrite_telemetry or data.get("action_id") is None:
                data["action_id"] = action_id
            if overwrite_telemetry or data.get("attack_id") is None:
                data["attack_id"] = attack_id
            if overwrite_telemetry or data.get("hit_id") is None:
                data["hit_id"] = hit_id
            dmg_tagged += 1

            if idx in nested_children:
                _process_nested_children(idx, action_id, attack_id, hit_id, 2)

    return {
        "skills": skills_tagged,
        "damages": dmg_tagged,
        "filled_ab": filled_ab,
        "filled_mod": filled_mod,
        "nested": nested_count,
        "actions": next_action_id,
    }


def _atomic_write_jsonl(log_path: pathlib.Path, events: Sequence[Mapping[str, Any]]) -> None:
    fd, tmp_name = tempfile.mkstemp(prefix=f".{log_path.name}.", suffix=".tmp", dir=str(log_path.parent))
    tmp_path = pathlib.Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8", newline="\n") as f:
            for obj in events:
                f.write(json.dumps(obj, ensure_ascii=False) + "\n")
            f.flush()
            os.fsync(f.fileno())
        os.replace(str(tmp_path), str(log_path))
    except BaseException:
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            pass
        raise


def _apply_header_pre_battle(
    events: List[Dict[str, Any]],
    pre_battle_team: List[Dict[str, Any]],
    enhanced_uids: Set[int],
) -> None:
    """将战前纯净面板写入 `OnSetBattleLineup`（`team_pre_battle`）与 `OnBattleBegin`（`pre_battle_team` + `team[]`）。"""
    pb_by_uid = {int(p["uid"]): p for p in pre_battle_team}
    enh_map = {str(int(u)): 1 for u in sorted(enhanced_uids)}

    for obj in events:
        ev = obj.get("event")
        data = obj.get("data")
        if not isinstance(data, dict):
            continue
        if ev == "OnSetBattleLineup":
            data["team_pre_battle"] = pre_battle_team
            data.pop("relics_by_avatar", None)
            if enh_map:
                data["enhanced_ids"] = enh_map
        elif ev == "OnBattleBegin":
            data["pre_battle_team"] = pre_battle_team
            for member in data.get("team") or ():
                if not isinstance(member, dict):
                    continue
                muid = int(member.get("uid") or 0)
                pb = pb_by_uid.get(muid)
                if pb is None:
                    continue
                member["panel_stats"] = pb["panel_stats"]
                member["relic_sets"] = pb["relic_sets"]
                member["relic_set_stats"] = pb["relic_set_stats"]
                if "enhanced_id" in pb:
                    member["enhanced_id"] = pb["enhanced_id"]


def _has_complete_backfill(log_path: pathlib.Path) -> bool:
    has_lineup_tpb = False
    has_pb = False
    has_aid = False
    with log_path.open("r", encoding="utf-8") as f:
        for line in f:
            if not line.strip():
                continue
            try:
                obj = json.loads(line)
            except ValueError:
                continue
            ev = obj.get("event")
            data = obj.get("data") or {}
            if ev == "OnSetBattleLineup":
                has_lineup_tpb = bool(data.get("team_pre_battle"))
            elif ev == "OnBattleBegin":
                pb = data.get("pre_battle_team") or []
                has_pb = bool(pb) and "AggroBase" in ((pb[0].get("panel_stats") or {}) if isinstance(pb[0], Mapping) else {})
            elif ev == "OnDamage" and data.get("action_id") is not None:
                has_aid = True
                break
    return has_lineup_tpb and has_pb and has_aid


def _load_jsonl_events(log_path: pathlib.Path) -> List[Dict[str, Any]]:
    events: List[Dict[str, Any]] = []
    with log_path.open("r", encoding="utf-8") as f:
        for line in f:
            if not line.strip():
                continue
            events.append(json.loads(line))
    return events


def _panel_identity_ok(panel: Mapping[str, Any]) -> bool:
    """校验拆分后的主属性恒等式 ``Total == Base * (1 + Ratio) + Delta``。"""
    for tot_key, base_key, ratio_key, delta_key in (
        ("MaxHP", "BaseHP", "HPAddedRatio", "HPDelta"),
        ("Attack", "BaseAttack", "AttackAddedRatio", "AttackDelta"),
        ("Defence", "BaseDefence", "DefenceAddedRatio", "DefenceDelta"),
        ("Speed", "BaseSpeed", "SpeedAddedRatio", "SpeedDelta"),
    ):
        if tot_key not in panel or base_key not in panel:
            continue
        try:
            calc = float(panel[base_key]) * (1.0 + float(panel.get(ratio_key, 0.0))) + float(
                panel.get(delta_key, 0.0)
            )
            actual = float(panel[tot_key])
        except (TypeError, ValueError):
            return False
        if abs(calc - actual) > 1e-6 * max(1.0, abs(actual)):
            return False
    return True


def audit_backfilled_log(events: Sequence[Mapping[str, Any]]) -> Dict[str, Any]:
    """只读审计历史 V2 日志的头部面板与事件遥测/技能名空缺情况（不依赖 CharacterDB）。"""
    lineup_pre_battle = 0
    lineup_has_relics_by_avatar = False
    onbb_pre_battle = 0
    onbb_aggro_ok = 0
    onbb_panel_ok = 0
    onbb_team_with_panel = 0
    onbb_team_total = 0
    dmg_total = 0
    dmg_ab_blank = 0
    dmg_mod_blank = 0
    dmg_telemetry_missing = 0
    skill_total = 0
    skill_action_missing = 0
    samples: List[str] = []
    cur_av = 0.0

    for idx, obj in enumerate(events):
        ev = obj.get("event")
        data = obj.get("data")
        if not isinstance(data, Mapping):
            continue
        if ev == "OnTurnBegin":
            try:
                cur_av = float(data.get("action_value") or cur_av)
            except (TypeError, ValueError):
                pass
        elif ev == "OnSetBattleLineup":
            lineup_pre_battle = len(data.get("team_pre_battle") or ())
            lineup_has_relics_by_avatar = bool(data.get("relics_by_avatar"))
        elif ev == "OnBattleBegin":
            pre_team = [m for m in (data.get("pre_battle_team") or ()) if isinstance(m, Mapping)]
            onbb_pre_battle = len(pre_team)
            for member in pre_team:
                panel = member.get("panel_stats") or {}
                if isinstance(panel, Mapping):
                    if "AggroBase" in panel:
                        onbb_aggro_ok += 1
                    if _panel_identity_ok(panel):
                        onbb_panel_ok += 1
            team = [m for m in (data.get("team") or ()) if isinstance(m, Mapping)]
            onbb_team_total = len(team)
            onbb_team_with_panel = sum(1 for m in team if isinstance(m.get("panel_stats"), Mapping))
        elif ev == "OnDamage":
            dmg_total += 1
            ab = str(data.get("ability_name") or "").strip()
            mod = str(data.get("modifier_name") or "").strip()
            if not ab:
                dmg_ab_blank += 1
                if len(samples) < 12:
                    samples.append(
                        f"    [BLANK-AB] idx={idx} av={cur_av:.2f} "
                        f"atk={((data.get('attacker') or {}).get('team'))}:{((data.get('attacker') or {}).get('uid'))} "
                        f"-> {((data.get('target') or {}).get('team'))}:{((data.get('target') or {}).get('uid'))} "
                        f"type={data.get('type') or '?'} dmg={float(data.get('damage') or 0.0):.4f} mod={mod or '-'}"
                    )
            if not mod:
                dmg_mod_blank += 1
            if any(data.get(k) is None or int(data.get(k) or 0) <= 0 for k in ("action_id", "attack_id", "hit_id")):
                dmg_telemetry_missing += 1
        elif ev == "OnUseSkill":
            skill_total += 1
            if int(data.get("action_id") or 0) <= 0:
                skill_action_missing += 1
                if len(samples) < 12:
                    skill = data.get("skill") or {}
                    ref = data.get("caster") or data.get("avatar") or {}
                    samples.append(
                        f"    [BLANK-SKILL] idx={idx} av={cur_av:.2f} "
                        f"caster={ref.get('team')}:{ref.get('uid')} name={skill.get('name') or '-'} "
                        f"type={skill.get('type') or '-'} cfg={skill.get('skill_config_id') or '-'}"
                    )

    return {
        "lineup_pre_battle": lineup_pre_battle,
        "lineup_has_relics_by_avatar": lineup_has_relics_by_avatar,
        "onbb_pre_battle": onbb_pre_battle,
        "onbb_aggro_ok": onbb_aggro_ok,
        "onbb_panel_ok": onbb_panel_ok,
        "onbb_team_with_panel": onbb_team_with_panel,
        "onbb_team_total": onbb_team_total,
        "dmg_total": dmg_total,
        "dmg_ab_blank": dmg_ab_blank,
        "dmg_mod_blank": dmg_mod_blank,
        "dmg_telemetry_missing": dmg_telemetry_missing,
        "skill_total": skill_total,
        "skill_action_missing": skill_action_missing,
        "samples": samples,
    }


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = argparse.ArgumentParser(description="回填历史 V2 黄金日志的战前面板、拆分词条与事件遥测。")
    parser.add_argument(
        "--filter",
        action="append",
        default=[],
        help="仅处理匹配的黄金用例（按 case.key 或 log_file 子串过滤，可多次指定）",
    )
    parser.add_argument("--dry-run", action="store_true", help="仅计算并检查收敛/匹配精度，不改写日志文件")
    parser.add_argument("--force", action="store_true", help="强制重新生成并覆盖头部与事件遥测字段")
    parser.add_argument("--skip-events", action="store_true", help="仅回填头部战前面板，跳过战斗中 OnDamage/OnUseSkill 遥测")
    parser.add_argument("--show-unmatched", action="store_true", help="打印未匹配的 OnDamage 事件与未消耗的 SimHitRecord 摘要")
    parser.add_argument(
        "--audit",
        action="store_true",
        help="只读审计：检查战前面板/拆分词条完整性与 OnDamage 技能名、事件遥测的空缺情况",
    )
    args = parser.parse_args(argv)

    filters = [str(flt) for flt in args.filter if str(flt)]
    selected: List[GoldenCase] = []
    seen_logs: Set[str] = set()
    for case in GOLDEN_CASES:
        if case.log_file in seen_logs:
            continue
        if filters and not any(flt in case.key or flt in case.log_file for flt in filters):
            continue
        seen_logs.add(case.log_file)
        selected.append(case)

    if not selected:
        print("没有匹配到任何黄金日志。", file=sys.stderr)
        return 1

    if args.audit:
        for case in selected:
            log_path = ROOT_DIR / "battle_logs" / case.log_file
            if not log_path.exists():
                print(f"[MISSING] {case.key} -> {log_path}", file=sys.stderr)
                return 1
            res = audit_backfilled_log(_load_jsonl_events(log_path))
            print(
                f"[AUDIT] {case.key} ({case.log_file}) lineup_pre_battle={res['lineup_pre_battle']} "
                f"relics_by_avatar={'YES' if res['lineup_has_relics_by_avatar'] else 'no'} "
                f"pre_battle={res['onbb_pre_battle']} aggro={res['onbb_aggro_ok']}/{res['onbb_pre_battle']} "
                f"panel={res['onbb_panel_ok']}/{res['onbb_pre_battle']} "
                f"team_panel={res['onbb_team_with_panel']}/{res['onbb_team_total']} "
                f"skills={res['skill_total']} skill_aid_missing={res['skill_action_missing']} "
                f"dmg={res['dmg_total']} ab_blank={res['dmg_ab_blank']} "
                f"mod_blank={res['dmg_mod_blank']} tel_missing={res['dmg_telemetry_missing']}"
            )
            for line in res["samples"]:
                print(line)
        return 0

    char_db = load_optional_char_db(DEFAULT_CHAR_DB_PATH)
    if not char_db.list_all():
        print(f"[ERROR] 未找到或无法加载 CharacterDB: {DEFAULT_CHAR_DB_PATH}", file=sys.stderr)
        return 1

    vm_loader = GameDataLoader()
    stage_factory = StageFactory(game_loader=vm_loader)

    for case in selected:
        log_path = ROOT_DIR / "battle_logs" / case.log_file
        if not log_path.exists():
            print(f"[MISSING] {case.key} -> {log_path}", file=sys.stderr)
            return 1
        if not args.force and _has_complete_backfill(log_path):
            print(f"[SKIP] {case.key} ({case.log_file}) already backfilled")
            continue

        pre_battle_team, meta, rounds_used, max_delta = _extract_calibrated_pre_battle_team(
            str(log_path),
            case,
            char_db=char_db,
            vm_loader=vm_loader,
            stage_factory=stage_factory,
        )
        events = _load_jsonl_events(log_path)
        _apply_header_pre_battle(events, pre_battle_team, set(meta.enhanced_avatars or set()))

        event_stats_str = ""
        if not args.skip_events:
            # 将补齐头部后的日志经临时文件零 DB 完整回放一次，提取全量 SimHitRecord
            with tempfile.TemporaryDirectory(dir=str(log_path.parent)) as tmp_dir:
                tmp_trace_path = pathlib.Path(tmp_dir) / log_path.name
                with tmp_trace_path.open("w", encoding="utf-8", newline="\n") as tf:
                    for obj in events:
                        tf.write(json.dumps(obj, ensure_ascii=False) + "\n")
                meta_zero_db = extract_log_metadata(str(tmp_trace_path), db=CharacterDB())
                sim_hits, rep = _collect_sim_damage_trace(
                    str(tmp_trace_path),
                    meta_zero_db,
                    vm_loader=vm_loader,
                )

            if rep.turn_matched != rep.turn_total or rep.max_turn_err >= 1e-3:
                print(
                    f"[WARN] {case.key} 零 DB 回放未完全收敛: turn={rep.turn_matched}/{rep.turn_total} "
                    f"max_turn_err={rep.max_turn_err:.6%}",
                    file=sys.stderr,
                )

            used_sim_indices: Set[int] = set()
            parsed_dmg_map: Dict[int, _ParsedLogDamage] = {}
            matched_map = _match_log_damages_to_sim(
                events,
                sim_hits,
                used_out=used_sim_indices,
                parsed_out=parsed_dmg_map,
            )
            total_dmg_events = sum(1 for o in events if o.get("event") == "OnDamage")
            unmatched_report: List[str] = []
            if args.show_unmatched and len(matched_map) < total_dmg_events:
                unmatched_items = [
                    parsed_dmg_map[i]
                    for i in sorted(parsed_dmg_map)
                    if i not in matched_map
                ]
                unused_sims = [
                    (s_idx, sim_hits[s_idx])
                    for s_idx in range(len(sim_hits))
                    if s_idx not in used_sim_indices
                ]
                unmatched_report.append(
                    f"  [UNMATCHED] {case.key}: log_unmatched={len(unmatched_items)}/{total_dmg_events}, "
                    f"sim_unused={len(unused_sims)}/{len(sim_hits)}"
                )
                for p in unmatched_items[:30]:
                    ev_d = (events[p.idx].get("data") or {})
                    unmatched_report.append(
                        f"    LOG idx={p.idx} pre={int(p.is_pre)} av={p.cur_av:.2f} "
                        f"atk={p.atk_team}:{p.atk_uid}(snap={int(p.atk_is_snapshot)}) "
                        f"-> {p.tgt_team}:{p.tgt_uid} type={p.dmg_type or '?'} "
                        f"dmg={p.dmg_val:.4f} ab={ev_d.get('ability_name') or '-'} "
                        f"mod={ev_d.get('modifier_name') or '-'}"
                    )
                for s_idx, r in unused_sims[:20]:
                    unmatched_report.append(
                        f"    SIM s={s_idx} pre={int(r.is_pre_battle)} av={r.av:.2f} "
                        f"atk={r.attacker_team}:{r.attacker_uid}(serv={int(r.attacker_is_servant)}) "
                        f"-> {r.target_team}:{r.target_uid} type={r.damage_type or '?'} "
                        f"dmg={r.damage:.4f} ab={r.ability_name or '-'} mod={r.modifier_name or '-'}"
                    )
            tel_stats = reconstruct_event_telemetry(
                events,
                matched_map,
                overwrite_telemetry=args.force,
            )
            event_stats_str = (
                f" skills={tel_stats['skills']} dmg_matched={len(matched_map)}/{total_dmg_events}"
                f" filled_ab={tel_stats['filled_ab']} filled_mod={tel_stats['filled_mod']}"
                f" nested={tel_stats['nested']} actions={tel_stats['actions']}"
            )

        status = "DRY_RUN" if args.dry_run else "UPDATED"
        if not args.dry_run:
            _atomic_write_jsonl(log_path, events)

        team_desc = ", ".join(f"{p['name']}({p['uid']})" for p in pre_battle_team)
        print(
            f"[{status}] {case.key} rounds={rounds_used} max_delta={max_delta:.2e}"
            f"{event_stats_str} team=[{team_desc}]"
        )
        for line_u in unmatched_report if not args.skip_events else ():
            print(line_u)
        if max_delta >= 1e-4:
            print(
                f"[WARN] {case.key} 收敛残差过大: max_delta={max_delta:.6e}",
                file=sys.stderr,
            )

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
