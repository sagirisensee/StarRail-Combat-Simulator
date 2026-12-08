# coding: utf-8
"""V2 Veritas 实机战斗日志解析、角色卡重构、官方 VM 对账与样本扫描服务。"""
from __future__ import annotations

from collections import Counter
from copy import deepcopy
import json
from pathlib import Path
import tempfile
from typing import Any, Dict, List, Mapping, Optional, Sequence, Tuple

from simulator.db.character_db import CharacterDB
from simulator.freerun.plan import MemberPlan, ROTATION_PRESETS, RotationPlan, UltAnchor
from simulator.freerun.scoring import (
    challenge_mode_label,
    default_scoring_mode_for_challenge,
    scoring_mode_label,
    wave_cycle_from_elapsed,
)
from simulator.golden.models import SERVANT_NAMES
from simulator.vm.factory import extract_relic_set_pairs, has_complete_pre_battle_panel
from simulator.vm.reconcile.golden_cases import GOLDEN_CASES_BY_LOG
from simulator.vm.reconcile.metadata import _match_v2_team_profile
from simulator.vm.reconcile.metadata_post import (
    _get_skill_maze_show_stance,
    resolve_v2_maze_buffs_and_entry,
)
from simulator.vm.reconcile.runner import reconcile_log

from server.engine_cache import get_engine_assets, get_simulation_lock
from server.textmap import get_textmap_dict

_ELEMENT_ELEM_KEY: Mapping[str, str] = {
    "Physical": "PhysicalAddedRatio",
    "Fire": "FireAddedRatio",
    "Ice": "IceAddedRatio",
    "Thunder": "ThunderAddedRatio",
    "Lightning": "ThunderAddedRatio",
    "Wind": "WindAddedRatio",
    "Quantum": "QuantumAddedRatio",
    "Imaginary": "ImaginaryAddedRatio",
}

_PATH_TO_DISPLAY: Mapping[str, str] = {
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

_ELEMENT_TO_DISPLAY: Mapping[str, str] = {
    "Physical": "物理",
    "Fire": "火",
    "Ice": "冰",
    "Thunder": "雷",
    "Lightning": "雷",
    "Wind": "风",
    "Quantum": "量子",
    "Imaginary": "虚数",
}

_SAMPLE_CACHE: Dict[str, Tuple[float, Dict[str, Any]]] = {}


def _cycle_of_av(av: float) -> int:
    return 0 if av <= 150.0 + 1e-9 else 1 + int((av - 150.0) // 100.0)


def _best_rotation_for_sequence(seq: Sequence[str]) -> str:
    """为实录技能序列挑选贴合度最高的基础循环预设，以尽量减少稀疏覆写条数。"""
    if not seq:
        return "skill-every-3"
    best_name = "skill"
    best_mismatch = 10**9
    for preset_name, cycle_str in ROTATION_PRESETS.items():
        mismatches = 0
        for idx, tok in enumerate(seq):
            expected = "skill" if cycle_str[idx % len(cycle_str)] == "E" else "basic"
            if tok != expected:
                mismatches += 1
        if mismatches < best_mismatch:
            best_mismatch = mismatches
            best_name = preset_name
    return best_name


def _build_db_match_payload(
    pb: Mapping[str, Any],
    char_db: Optional[CharacterDB],
) -> Optional[Dict[str, Any]]:
    if char_db is None or not getattr(char_db, "_profiles_by_name", None):
        return None
    uid = int(pb.get("uid") or pb.get("avatar_id") or 0)
    if uid <= 0:
        return None
    cands = char_db.list_profiles_for_id(uid)
    if not cands:
        return None
    snap_like = {
        "uid": uid,
        "name": pb.get("name"),
        "light_cone_id": pb.get("light_cone_id"),
        "light_cone_rank": pb.get("light_cone_rank"),
        "rank": pb.get("rank"),
        "panel_stats": pb.get("panel_stats"),
        "relic_sets": pb.get("relic_sets"),
    }
    matched_name = _match_v2_team_profile(snap_like, char_db, pre_battle=pb)
    prof = char_db.get(matched_name)
    if prof is None:
        return None

    relics_out: List[Dict[str, Any]] = []
    for r in getattr(prof, "relics", ()) or ():
        relics_out.append(
            {
                "slot": int(getattr(r, "slot", 0) or 0),
                "slot_name": str(getattr(r, "slot_name", "") or ""),
                "set_id": int(getattr(r, "relic_set_id", 0) or 0),
                "set_name": str(getattr(r, "set_name", "") or ""),
                "level": int(getattr(r, "level", 15) or 15),
                "main_affix_name": str(getattr(r, "main_affix_name", "") or ""),
                "main_affix_val": float(getattr(r, "main_affix_val", 0.0) or 0.0),
                "is_main_pct": bool(getattr(r, "is_main_pct", False)),
                "sub_affixes": list(getattr(r, "sub_affixes", ()) or ()),
            }
        )

    sources_out: Dict[str, List[Dict[str, Any]]] = {}
    panel = getattr(prof, "panel", None)
    if panel is not None and getattr(panel, "sources", None):
        for stat_key, src_list in panel.sources.items():
            sources_out[str(stat_key)] = [s.to_dict() for s in src_list]

    return {
        "profile_name": prof.name,
        "relics": relics_out,
        "sources": sources_out,
        "substat_summary": prof.get_substat_roll_summary() if hasattr(prof, "get_substat_roll_summary") else None,
    }


def _build_character_card(
    pb: Mapping[str, Any],
    *,
    slot_idx: int,
    tmap: Mapping[str, Any],
    char_db: Optional[CharacterDB],
) -> Dict[str, Any]:
    uid = int(pb.get("uid") or pb.get("avatar_id") or 0)
    av_meta = (tmap.get("avatars") or {}).get(str(uid)) or {}
    name = str(pb.get("name") or av_meta.get("name") or f"UID_{uid}").strip()
    element = str(av_meta.get("element") or "Physical")
    path = str(av_meta.get("path") or "Warrior")
    rarity = int(av_meta.get("rarity") or 5)

    ps = pb.get("panel_stats") if isinstance(pb.get("panel_stats"), Mapping) else {}
    base_hp = float(ps.get("BaseHP") or 0.0)
    tot_hp = float(ps.get("MaxHP") or pb.get("max_hp") or base_hp)
    base_atk = float(ps.get("BaseAttack") or 0.0)
    tot_atk = float(ps.get("Attack") or pb.get("attack") or base_atk)
    base_def = float(ps.get("BaseDefence") or 0.0)
    tot_def = float(ps.get("Defence") or pb.get("defence") or base_def)
    base_spd = float(ps.get("BaseSpeed") or 100.0)
    tot_spd = float(ps.get("Speed") or pb.get("speed") or base_spd)

    elem_key = _ELEMENT_ELEM_KEY.get(element, "")
    elem_dmg_boost = float(ps.get(elem_key, 0.0) or 0.0) if elem_key else 0.0
    all_dmg_boost = float(ps.get("AllDamageTypeAddedRatio", 0.0) or 0.0)

    lc_id_raw = pb.get("light_cone_id")
    lc_id = int(lc_id_raw) if lc_id_raw is not None and int(lc_id_raw) > 0 else None
    lc_meta = ((tmap.get("light_cones") or {}).get(str(lc_id)) or {}) if lc_id else {}
    lc_rank = int(pb.get("light_cone_rank") or 1)
    lc_level = int(pb.get("light_cone_level") or 80)

    set_pairs = extract_relic_set_pairs(pb.get("relic_sets"))
    relic_sets_out: List[Dict[str, Any]] = []
    relic_dict = tmap.get("relic_sets") or {}
    for sid, cnt in set_pairs:
        s_meta = relic_dict.get(str(sid)) or {}
        relic_sets_out.append(
            {
                "id": int(sid),
                "name": str(s_meta.get("name") or f"套装#{sid}"),
                "count": int(cnt),
            }
        )

    db_match = _build_db_match_payload(pb, char_db)

    return {
        "uid": uid,
        "slot": int(pb.get("slot") if pb.get("slot") is not None else slot_idx),
        "name": name,
        "element": element,
        "element_cn": _ELEMENT_TO_DISPLAY.get(element, element),
        "path": path,
        "path_cn": _PATH_TO_DISPLAY.get(path, path),
        "rarity": rarity,
        "level": int(pb.get("level") or 80),
        "promotion": int(pb.get("promotion") or 6),
        "eidolon": int(pb.get("rank") or 0),
        "enhanced": bool(int(pb.get("enhanced_id") or 0) > 0),
        "max_energy": float(ps.get("MaxSP") or pb.get("max_sp") or 120.0),
        "initial_energy": float(ps.get("CurrentSP") or pb.get("initial_sp") or 0.0),
        "aggro": float(ps.get("AggroBase") or 100.0),
        "light_cone": (
            {
                "id": lc_id,
                "name": str(lc_meta.get("name") or f"光锥#{lc_id}"),
                "rank": lc_rank,
                "level": lc_level,
                "path": str(lc_meta.get("path") or ""),
                "rarity": int(lc_meta.get("rarity") or 5),
            }
            if lc_id
            else None
        ),
        "relic_sets": relic_sets_out,
        "stats": {
            "hp": {"total": round(tot_hp, 2), "base": round(base_hp, 2), "bonus": round(tot_hp - base_hp, 2)},
            "atk": {"total": round(tot_atk, 2), "base": round(base_atk, 2), "bonus": round(tot_atk - base_atk, 2)},
            "def": {"total": round(tot_def, 2), "base": round(base_def, 2), "bonus": round(tot_def - base_def, 2)},
            "spd": {"total": round(tot_spd, 3), "base": round(base_spd, 2), "bonus": round(tot_spd - base_spd, 3)},
            "crit_rate": float(ps.get("CriticalChance") or pb.get("crit_rate") or 0.05),
            "crit_dmg": float(ps.get("CriticalDamage") or pb.get("crit_dmg") or 0.50),
            "break_effect": float(ps.get("BreakDamageAddedRatio") or pb.get("break_effect") or 0.0),
            "err": float(ps.get("SPRatio") or pb.get("energy_regen_rate") or 1.0),
            "ehr": float(ps.get("StatusProbability") or pb.get("effect_hit_rate") or 0.0),
            "res": float(ps.get("StatusResistance") or pb.get("effect_res") or 0.0),
            "outgoing_healing": float(ps.get("HealRatio") or pb.get("outgoing_healing") or 0.0),
            "elation": float(ps.get("ElationDamageAddedRatio") or pb.get("elation") or 0.0),
            "dmg_boost": round(all_dmg_boost + elem_dmg_boost, 6),
            "elem_dmg_boost": round(elem_dmg_boost, 6),
        },
        "db_match": db_match,
    }


def analyze_v2_log_text(
    log_text: str,
    *,
    filename: str = "uploaded.jsonl",
    char_db_override: Optional[Mapping[str, Any]] = None,
) -> Dict[str, Any]:
    """解析单份 Veritas V2 JSONL 日志文本，输出角色卡、行动轴与基线 RotationPlan。"""
    if not log_text or not str(log_text).strip():
        raise ValueError("上传的日志文件内容为空。")

    assets = get_engine_assets()
    tmap = get_textmap_dict()
    char_db: Optional[CharacterDB] = assets.char_db
    if char_db_override is not None:
        custom_db = CharacterDB()
        custom_db.load(dict(char_db_override))
        char_db = custom_db

    avatar_names: Dict[int, str] = {}
    enemy_names: Dict[int, str] = {}
    enemy_is_boss: Dict[int, bool] = {}
    enhanced_map: Dict[int, int] = {}
    lc_id_map: Dict[int, int] = {}
    lc_rank_map: Dict[int, int] = {}
    pre_battle_team: List[Dict[str, Any]] = []
    maze_buff_ids: List[int] = []
    stage_id = 0
    max_cycles = 0
    max_waves = 1
    battle_started = False
    cur_av = 0.0
    cur_cycle = 0
    cur_wave = 1
    wave_start_av_val = 0.0
    wave_avs_list: List[float] = []
    wave_start_av_by_wave: Dict[int, float] = {1: 0.0}
    v2_wave0_max_stance: Dict[int, float] = {}
    v2_pre_battle_stance: Dict[int, float] = {}
    v2_enter_battle_owner_uid = 0
    cur_turn_owner_team = ""
    cur_turn_owner_uid: Optional[int] = None
    sprout_cnt = 0
    technique_users: List[str] = []
    battle_end_total_damage: Optional[float] = None
    battle_end_av: Optional[float] = None
    battle_end_cycle: Optional[int] = None

    timeline: List[Dict[str, Any]] = []
    action_idx_by_action_id: Dict[int, int] = {}
    turn_counter_by_actor: Dict[str, int] = {}
    ult_counter_by_actor: Dict[str, int] = {}
    observed_turn_tokens: Dict[str, List[str]] = {}
    observed_turn_targets: Dict[str, Dict[int, str]] = {}
    observed_ult_targets: Dict[str, Dict[int, str]] = {}
    observed_enemy_targets: List[str] = []
    damage_by_owner: Dict[str, float] = {}
    damage_by_type: Dict[str, float] = {}
    total_player_damage = 0.0

    skills_dict = tmap.get("skills") or {}
    statuses_dict = tmap.get("statuses") or {}
    avatars_dict = tmap.get("avatars") or {}

    ally_order: List[int] = []
    ally_states: Dict[int, Dict[str, Any]] = {}
    enemy_states: Dict[int, Dict[str, Any]] = {}
    last_sp_raw: Dict[int, float] = {}
    pending_ult_cost: Dict[int, float] = {}
    ally_turn_seq = 0
    ally_operable_seq = 0
    ult_ready_since: Dict[int, Dict[str, Any]] = {}
    pending_ult_ready_since: Dict[int, Dict[str, Any]] = {}
    cur_player_turn_actor: Optional[str] = None
    cur_player_turn_acted = False
    last_ally_turn: Optional[Dict[str, Any]] = None
    last_ally_ult: Optional[Dict[str, Any]] = None
    last_operable_ally: Optional[Dict[str, Any]] = None
    wave_had_operable = False
    observed_ult_delays: Dict[str, Dict[int, UltAnchor]] = {}
    ult_bursts: List[List[str]] = []
    cur_ult_burst_wave = 0
    cur_ult_burst_av: Optional[float] = None
    open_action_idx: Optional[int] = None
    open_action_en_before: Dict[int, float] = {}

    def _init_ally_state_from_pb(pb: Mapping[str, Any]) -> None:
        uid = int(pb.get("uid") or pb.get("avatar_id") or 0)
        if uid <= 0:
            return
        prev_st = ally_states.get(uid) or {}
        ps = pb.get("panel_stats") if isinstance(pb.get("panel_stats"), Mapping) else {}
        ex = pb.get("extra_stats") if isinstance(pb.get("extra_stats"), Mapping) else {}
        av_meta = avatars_dict.get(str(uid)) or {}
        nm = str(pb.get("name") or prev_st.get("name") or av_meta.get("name") or f"UID_{uid}").strip()
        max_hp = float(ex.get("MaxHP") or pb.get("max_hp") or ps.get("MaxHP") or prev_st.get("max_hp") or 1.0)
        cur_hp = float(ex.get("CurrentHP") or pb.get("max_hp") or ps.get("CurrentHP") or prev_st.get("current_hp") or max_hp)

        has_ps_normal_sp = ps.get("MaxSP") is not None and float(ps.get("MaxSP") or 0.0) > 0.0
        raw_special_max = (
            ps.get("MaxSpecialSP")
            if ps.get("MaxSpecialSP") is not None
            else (ex.get("MaxSpecialSP") if ex.get("MaxSpecialSP") is not None else pb.get("max_special_sp"))
        )
        ps_max_special = float(raw_special_max or 0.0)
        uses_special_sp = bool(
            (not has_ps_normal_sp and ps_max_special > 0.0)
            or (not has_ps_normal_sp and bool(prev_st.get("uses_special_sp", False)))
        )

        if uses_special_sp:
            max_en = float(
                ps_max_special
                or pb.get("max_sp")
                or prev_st.get("max_energy")
                or 120.0
            )
            if pb.get("initial_sp") is not None and float(pb.get("initial_sp") or 0.0) > 0.0:
                cur_en = float(pb["initial_sp"])
            elif ex.get("CurrentSpecialSP") is not None:
                cur_en = float(ex["CurrentSpecialSP"])
            elif ps.get("CurrentSpecialSP") is not None:
                cur_en = float(ps["CurrentSpecialSP"])
            else:
                cur_en = float(prev_st.get("energy") or 0.0)
        else:
            raw_norm_max = pb.get("max_sp") if pb.get("max_sp") is not None else ps.get("MaxSP")
            max_en = float(
                raw_norm_max
                if raw_norm_max is not None and float(raw_norm_max or 0.0) > 0.0
                else (prev_st.get("max_energy") or 120.0)
            )
            if pb.get("initial_sp") is not None:
                cur_en = float(pb["initial_sp"])
            elif ps.get("CurrentSP") is not None:
                cur_en = float(ps["CurrentSP"])
            else:
                cur_en = float(prev_st.get("energy") or 0.0)

        shield = float(ex.get("Shield") or prev_st.get("shield") or 0.0)
        if uid not in ally_order:
            ally_order.append(uid)
        prev_buffs = prev_st.get("buffs", {})
        ult_thresh = float(prev_st.get("ult_threshold") or round(max_en, 1))
        if uses_special_sp and prev_st.get("ult_threshold") is not None:
            ult_thresh = min(ult_thresh, round(max_en, 1))
        else:
            ult_thresh = round(max_en, 1)
        ally_states[uid] = {
            "name": nm,
            "avatar_id": uid,
            "element": str(av_meta.get("element") or prev_st.get("element") or "Physical"),
            "current_hp": round(cur_hp, 1),
            "max_hp": round(max(1.0, max_hp), 1),
            "shield": round(shield, 1),
            "energy": round(cur_en, 1),
            "max_energy": round(max_en, 1),
            "uses_special_sp": uses_special_sp,
            "ult_threshold": round(ult_thresh, 1),
            "last_special_cost": float(prev_st.get("last_special_cost") or 0.0),
            "buffs": prev_buffs,
        }

    def _visible_buffs_list(buffs_map: Mapping[str, Mapping[str, Any]]) -> List[Dict[str, Any]]:
        out_b: List[Dict[str, Any]] = []
        for b in buffs_map.values():
            out_b.append(
                {
                    "id": str(b["id"]),
                    "name": str(b["name"]),
                    "type": str(b["type"]),
                    "layer": int(b["layer"]),
                    "life_time": b["life_time"],
                    "caster": str(b.get("caster") or ""),
                }
            )
        return out_b

    def _snapshot_v2_state() -> Optional[Dict[str, Any]]:
        if not ally_states:
            return None
        allies_out: List[Dict[str, Any]] = []
        for uid in ally_order:
            st = ally_states.get(uid)
            if not st:
                continue
            buffs = _visible_buffs_list(st["buffs"])
            allies_out.append(
                {
                    "name": st["name"],
                    "avatar_id": st["avatar_id"],
                    "element": st["element"],
                    "is_memosprite": False,
                    "master_name": None,
                    "alive": bool(float(st["current_hp"]) > 0.0),
                    "current_hp": round(float(st["current_hp"]), 1),
                    "max_hp": round(float(st["max_hp"]), 1),
                    "shield": round(float(st["shield"]), 1),
                    "energy": round(float(st["energy"]), 1),
                    "max_energy": round(float(st["max_energy"]), 1),
                    "buff_count": len(buffs),
                    "buffs": buffs,
                }
            )
        enemies_out: List[Dict[str, Any]] = []
        for euid, est in enemy_states.items():
            if float(est["current_hp"]) <= 0.0:
                continue
            ebuffs = _visible_buffs_list(est["buffs"])
            cur_t = round(float(est["current_toughness"]), 1)
            enemies_out.append(
                {
                    "name": str(est["name"]),
                    "is_boss": bool(enemy_is_boss.get(euid, False)),
                    "current_hp": round(float(est["current_hp"]), 1),
                    "max_hp": round(float(est["max_hp"]), 1),
                    "shield": 0.0,
                    "current_toughness": cur_t,
                    "max_toughness": round(float(est["max_toughness"]), 1),
                    "is_broken": bool(est["max_toughness"] > 0.0 and cur_t <= 0.0),
                    "buff_count": len(ebuffs),
                    "buffs": ebuffs,
                }
            )
        return {"sp": None, "max_sp": 5, "allies": allies_out, "enemies": enemies_out}

    def _finalize_open_action() -> None:
        nonlocal open_action_idx, open_action_en_before
        if open_action_idx is None or open_action_idx < 0 or open_action_idx >= len(timeline):
            open_action_idx = None
            open_action_en_before = {}
            return
        row = timeline[open_action_idx]
        if open_action_en_before:
            changes: List[Dict[str, Any]] = []
            seen_uids: List[int] = []
            actor_uid_val = row.get("actor_uid")
            if isinstance(actor_uid_val, int) and actor_uid_val in ally_states:
                seen_uids.append(actor_uid_val)
            for uid in ally_order:
                if uid not in seen_uids:
                    seen_uids.append(uid)
            for uid in seen_uids:
                st = ally_states.get(uid)
                if not st:
                    continue
                b_val = float(open_action_en_before.get(uid, st["energy"]))
                a_val = float(st["energy"])
                if abs(a_val - b_val) >= 0.05:
                    changes.append(
                        {
                            "actor": st["name"],
                            "before": round(b_val, 1),
                            "after": round(a_val, 1),
                            "delta": round(a_val - b_val, 1),
                        }
                    )
            row["energy_changes"] = changes
        snap = _snapshot_v2_state()
        if snap is not None:
            row["state_after"] = snap
        open_action_idx = None
        open_action_en_before = {}

    def _resolve_ally_name(uid: Optional[int]) -> str:
        if uid is None:
            return "我方单位"
        iu = int(uid)
        if iu in avatar_names:
            return avatar_names[iu]
        av_meta = (tmap.get("avatars") or {}).get(str(iu))
        if av_meta and av_meta.get("name"):
            return str(av_meta["name"])
        if iu in SERVANT_NAMES:
            return SERVANT_NAMES[iu]
        return f"UID_{iu}"

    def _resolve_enemy_name(uid: Optional[int]) -> str:
        if uid is None:
            return "敌方目标"
        iu = int(uid)
        if iu in enemy_names:
            return enemy_names[iu]
        return f"敌人#{iu}"

    def _resolve_entity_name(ref: Optional[Mapping[str, Any]]) -> str:
        if not isinstance(ref, Mapping):
            return ""
        raw_name = str(ref.get("name") or "").strip()
        uid = ref.get("uid")
        team = str(ref.get("team") or "")
        if team == "Enemy" and uid is not None:
            return _resolve_enemy_name(int(uid)) or raw_name
        if team == "Player" and uid is not None:
            return _resolve_ally_name(int(uid)) or raw_name
        return raw_name or (f"UID_{uid}" if uid is not None else "")

    for line_no, raw_line in enumerate(str(log_text).splitlines(), start=1):
        s = raw_line.strip()
        if not s:
            continue
        try:
            rec = json.loads(s)
        except json.JSONDecodeError as exc:
            raise ValueError(f"第 {line_no} 行不是合法 JSONL 记录: {exc}") from exc
        if not isinstance(rec, Mapping):
            continue
        ev = str(rec.get("event") or "")
        data = rec.get("data")
        if not isinstance(data, Mapping):
            data = {}

        if ev == "OnSetBattleLineup":
            for k, v in (data.get("enhanced_ids") or {}).items():
                enhanced_map[int(k)] = int(v or 0)
            for k, v in (data.get("light_cone_ids") or {}).items():
                lc_id_map[int(k)] = int(v or 0)
            for k, v in (data.get("light_cone_ranks") or {}).items():
                lc_rank_map[int(k)] = int(v or 1)
            for a in data.get("avatars") or ():
                if isinstance(a, Mapping) and a.get("id"):
                    uid = int(a["id"])
                    if a.get("name"):
                        avatar_names[uid] = str(a["name"]).strip()
            for mb in data.get("maze_buff_ids") or ():
                mid = int(mb or 0)
                if mid and mid not in maze_buff_ids:
                    maze_buff_ids.append(mid)
            raw_pb = data.get("team_pre_battle")
            if isinstance(raw_pb, list) and raw_pb:
                pre_battle_team = [deepcopy(dict(x)) for x in raw_pb if isinstance(x, Mapping)]
                for pb_item in pre_battle_team:
                    _init_ally_state_from_pb(pb_item)

        elif ev == "OnBattleBegin":
            battle_started = True
            stage_id = int(data.get("stage_id") or stage_id or 0)
            max_cycles = int(data.get("max_cycles") or max_cycles or 0)
            max_waves = int(data.get("max_waves") or max_waves or 1)
            for k, v in (data.get("enhanced_ids") or {}).items():
                enhanced_map[int(k)] = int(v or 0)
            for mb in data.get("maze_buff_ids") or ():
                mid = int(mb or 0)
                if mid and mid not in maze_buff_ids:
                    maze_buff_ids.append(mid)
            if not pre_battle_team and isinstance(data.get("pre_battle_team"), list):
                pre_battle_team = [deepcopy(dict(x)) for x in data["pre_battle_team"] if isinstance(x, Mapping)]
            for pb_item in data.get("team") or pre_battle_team or ():
                if isinstance(pb_item, Mapping):
                    _init_ally_state_from_pb(pb_item)
            for auid, ast in ally_states.items():
                if float(ast.get("ult_threshold") or 0.0) > 0.0 and float(ast.get("energy") or 0.0) >= float(ast["ult_threshold"]) - 1e-3:
                    ult_ready_since.setdefault(
                        auid,
                        {
                            "turn_seq": ally_turn_seq,
                            "operable_seq": ally_operable_seq,
                            "wave": cur_wave,
                            "av": cur_av,
                        },
                    )
            for w0 in data.get("wave0_enemies") or ():
                if isinstance(w0, Mapping) and w0.get("uid") is not None:
                    euid = int(w0["uid"])
                    ename = str(w0.get("name") or f"敌人#{euid}")
                    enemy_names[euid] = ename
                    if int(w0.get("slot") or -1) == 0:
                        enemy_is_boss[euid] = True
                    props = ((w0.get("base_stats") or {}).get("properties") or {}) if isinstance(w0.get("base_stats"), Mapping) else {}
                    m_hp = float(props.get("MaxHP") or props.get("CurrentHP") or 1.0)
                    c_hp = float(props.get("CurrentHP") or m_hp)
                    m_st = float(props.get("MaxStance") or 0.0)
                    c_st = float(props.get("CurrentStance") if props.get("CurrentStance") is not None else m_st)
                    if m_st > 0.0:
                        v2_wave0_max_stance.setdefault(euid, m_st)
                    enemy_states[euid] = {
                        "name": ename,
                        "current_hp": c_hp,
                        "max_hp": max(1.0, m_hp),
                        "current_toughness": c_st,
                        "max_toughness": m_st,
                        "buffs": {},
                    }

        elif ev == "OnInitializeEnemy":
            en = data.get("enemy") if isinstance(data.get("enemy"), Mapping) else data
            euid = en.get("uid")
            if euid is not None:
                iu = int(euid)
                ename = str(en.get("name") or f"敌人#{iu}")
                if ename == "狂兽的胚芽" and iu not in enemy_names:
                    sprout_cnt += 1
                    enemy_names[iu] = f"狂兽的胚芽{sprout_cnt}"
                else:
                    enemy_names[iu] = ename
                slot_val = data.get("slot", en.get("slot"))
                if slot_val is not None and int(slot_val) == 0:
                    enemy_is_boss.setdefault(iu, True)
                props = ((en.get("base_stats") or {}).get("properties") or {}) if isinstance(en.get("base_stats"), Mapping) else {}
                m_hp = float(props.get("MaxHP") or props.get("CurrentHP") or 1.0)
                c_hp = float(props.get("CurrentHP") or m_hp)
                m_st = float(props.get("MaxStance") or 0.0)
                c_st = float(props.get("CurrentStance") if props.get("CurrentStance") is not None else m_st)
                if not battle_started and m_st > 0.0:
                    v2_wave0_max_stance.setdefault(iu, m_st)
                enemy_states[iu] = {
                    "name": enemy_names[iu],
                    "current_hp": c_hp,
                    "max_hp": max(1.0, m_hp),
                    "current_toughness": c_st,
                    "max_toughness": m_st,
                    "buffs": enemy_states.get(iu, {}).get("buffs", {}),
                }

        elif ev == "OnUpdateWave":
            _finalize_open_action()
            new_wave = int(data.get("wave") or cur_wave or 1)
            if battle_started and new_wave > cur_wave:
                wave_avs_list.append(round(max(0.0, cur_av - wave_start_av_val), 2))
                wave_start_av_val = cur_av
                wave_start_av_by_wave[new_wave] = cur_av
                enemy_states.clear()
                wave_had_operable = False
                cur_player_turn_actor = None
                cur_player_turn_acted = False
            cur_wave = new_wave

        elif ev == "OnTurnBegin":
            battle_started = True
            cur_av = float(data.get("action_value", cur_av) or 0.0)
            cur_cycle = int(data.get("cycle") if data.get("cycle") is not None else _cycle_of_av(cur_av))
            cur_wave = int(data.get("wave") or cur_wave or 1)
            owner = data.get("turn_owner") if isinstance(data.get("turn_owner"), Mapping) else {}
            cur_turn_owner_team = str(owner.get("team") or "")
            cur_turn_owner_uid = int(owner["uid"]) if owner.get("uid") is not None else None
            if cur_turn_owner_team == "Player" and cur_turn_owner_uid is not None and cur_turn_owner_uid in ally_states:
                cur_player_turn_actor = _resolve_ally_name(cur_turn_owner_uid)
                cur_player_turn_acted = False
            else:
                cur_player_turn_actor = None
                cur_player_turn_acted = False

        elif ev == "OnTurnEnd":
            _finalize_open_action()
            owner = data.get("turn_owner") if isinstance(data.get("turn_owner"), Mapping) else {}
            oteam = str(owner.get("team") or "")
            ouid = owner.get("uid")
            if ouid is not None:
                iu = int(ouid)
                if oteam == "Player":
                    ended_name = _resolve_ally_name(iu)
                    if cur_player_turn_actor == ended_name:
                        cur_player_turn_actor = None
                        cur_player_turn_acted = False
                    if last_ally_turn is not None and last_ally_turn.get("actor") == ended_name:
                        last_ally_turn["turn_ended"] = True
                st_map = ally_states.get(iu) if oteam == "Player" else enemy_states.get(iu)
                if st_map and st_map.get("buffs"):
                    nxt_buffs: Dict[str, Dict[str, Any]] = {}
                    for bname, binfo in st_map["buffs"].items():
                        lt = binfo.get("life_time")
                        if lt is not None and float(lt) > 0.0:
                            rem = float(lt) - 1.0
                            if rem > 0.0:
                                binfo["life_time"] = rem
                                nxt_buffs[bname] = binfo
                        else:
                            nxt_buffs[bname] = binfo
                    st_map["buffs"] = nxt_buffs

        elif ev in ("OnModifierAdd", "OnModifierStack"):
            mod_name = str(data.get("modifier_name") or "").strip()
            if ev == "OnModifierAdd" and not battle_started and v2_enter_battle_owner_uid == 0:
                behavior_flags = tuple(str(f) for f in (data.get("behavior_flags") or ()) if f)
                if (
                    mod_name.startswith("StageAbility_MazeCommon_EnterBattle_")
                    and mod_name.endswith("_Modifier")
                    and mod_name != "StageAbility_MazeCommon_EnterBattle_MarkTeamLeader"
                ) or ("STAT_TriggerBattleCharacter" in behavior_flags):
                    owner_eb = data.get("owner") if isinstance(data.get("owner"), Mapping) else {}
                    if owner_eb.get("team") == "Player" and owner_eb.get("uid") is not None:
                        v2_enter_battle_owner_uid = int(owner_eb["uid"])
            st_meta = statuses_dict.get(mod_name)
            if st_meta and st_meta.get("name"):
                owner = data.get("owner") if isinstance(data.get("owner"), Mapping) else {}
                oteam = str(owner.get("team") or "")
                ouid = owner.get("uid")
                if ouid is not None:
                    iu = int(ouid)
                    target_st = ally_states.get(iu) if oteam == "Player" else enemy_states.get(iu)
                    if target_st is not None:
                        cname = str(st_meta["name"])
                        raw_life = data.get("life")
                        lt_val = float(raw_life) if raw_life is not None and int(raw_life) > 0 else None
                        raw_layer = int(data.get("layer") or 0)
                        caster_ref = data.get("caster") if isinstance(data.get("caster"), Mapping) else {}
                        target_st["buffs"][cname] = {
                            "id": mod_name,
                            "name": cname,
                            "type": str(st_meta.get("type") or "Other"),
                            "layer": max(1, raw_layer),
                            "life_time": lt_val,
                            "caster": str(caster_ref.get("name") or ""),
                        }

        elif ev == "OnStatChange":
            ent_ref = data.get("entity") if isinstance(data.get("entity"), Mapping) else {}
            prop = data.get("property") if isinstance(data.get("property"), Mapping) else {}
            ptype = str(prop.get("type") or "")
            pval = prop.get("value")
            if pval is None:
                continue
            fval = float(pval)
            eteam = str(ent_ref.get("team") or "")
            euid_raw = ent_ref.get("uid")
            if euid_raw is None:
                continue
            euid = int(euid_raw)
            if not battle_started:
                if eteam == "Enemy" and euid > 0 and ptype == "CurrentStance":
                    v2_pre_battle_stance.setdefault(euid, fval)
                continue
            if eteam == "Player" and euid in ally_states:
                ast = ally_states[euid]
                if ptype == "CurrentHP":
                    ast["current_hp"] = max(0.0, fval)
                elif ptype == "MaxHP":
                    ast["max_hp"] = max(1.0, fval)
                elif ptype == "Shield":
                    ast["shield"] = max(0.0, fval)
                elif ptype == "CurrentSP" and not ast.get("uses_special_sp", False):
                    max_en = float(ast["max_energy"] or 0.0)
                    if fval < -1e-6:
                        prev_en = float(ast["energy"])
                        if euid not in pending_ult_cost:
                            pending_ult_cost[euid] = prev_en
                        if euid in ult_ready_since:
                            rec_r = dict(ult_ready_since.pop(euid))
                            rec_r["spent_av"] = cur_av
                            pending_ult_ready_since[euid] = rec_r
                        ast["energy"] = max(0.0, min(max_en, prev_en + fval))
                        last_sp_raw[euid] = fval
                    elif abs(fval) <= 1e-6:
                        last_sp_raw[euid] = 0.0
                    else:
                        cur_en = float(ast["energy"])
                        if fval > cur_en + 1e-6:
                            ast["energy"] = max(0.0, min(max_en, fval))
                            last_sp_raw[euid] = fval
                        elif abs(fval - last_sp_raw.get(euid, -1.0)) <= 1e-6 and fval > 35.0:
                            pass
                        else:
                            ast["energy"] = max(0.0, min(max_en, cur_en + fval))
                            last_sp_raw[euid] = fval
                        thresh = float(ast.get("ult_threshold") or max_en)
                        if thresh > 0.0 and float(ast["energy"]) >= thresh - 1e-3 and euid not in ult_ready_since:
                            ult_ready_since[euid] = {
                                "turn_seq": ally_turn_seq,
                                "operable_seq": ally_operable_seq,
                                "wave": cur_wave,
                                "av": cur_av,
                            }
                elif ptype == "CurrentSpecialSP" and ast.get("uses_special_sp", False):
                    if fval < -1e-6:
                        prev_en = float(ast["energy"])
                        if euid not in pending_ult_cost:
                            pending_ult_cost[euid] = prev_en
                        if euid in ult_ready_since:
                            rec_r = dict(ult_ready_since.pop(euid))
                            rec_r["spent_av"] = cur_av
                            pending_ult_ready_since[euid] = rec_r
                        ast["energy"] = max(0.0, prev_en + fval)
                        ast["last_special_cost"] = abs(fval)
                    else:
                        ast["energy"] = max(0.0, fval)
                        thresh = float(ast.get("ult_threshold") or 0.0)
                        if thresh > 0.0 and float(ast["energy"]) >= thresh - 1e-3 and euid not in ult_ready_since:
                            ult_ready_since[euid] = {
                                "turn_seq": ally_turn_seq,
                                "operable_seq": ally_operable_seq,
                                "wave": cur_wave,
                                "av": cur_av,
                            }
            elif eteam == "Enemy" and euid in enemy_states:
                est = enemy_states[euid]
                if ptype == "CurrentHP":
                    est["current_hp"] = max(0.0, fval)
                elif ptype == "MaxHP":
                    est["max_hp"] = max(1.0, fval)
                elif ptype in ("CurrentStance", "Stance"):
                    est["current_toughness"] = max(0.0, fval)

        elif ev == "OnUseSkill":
            skill = data.get("skill") if isinstance(data.get("skill"), Mapping) else {}
            sk_type = str(skill.get("type") or "Unknown")
            sk_id = int(skill.get("skill_config_id") or 0)
            avatar = data.get("avatar") if isinstance(data.get("avatar"), Mapping) else {}
            caster = data.get("caster") if isinstance(data.get("caster"), Mapping) else {}

            if sk_type in ("Maze", "MazeNormal") or not battle_started:
                if avatar.get("team") == "Player" and avatar.get("uid") is not None:
                    tname = _resolve_ally_name(int(avatar["uid"]))
                    if tname and tname not in technique_users:
                        technique_users.append(tname)
                continue

            if sk_id <= 0 and not skill.get("name"):
                continue

            _finalize_open_action()

            is_battle_event = (
                caster.get("entity_type") in ("BattleEvent", "LevelEntity")
                or avatar.get("team") == "Neutral"
            )
            is_enemy = avatar.get("team") == "Enemy" and not is_battle_event
            is_aha = bool(
                is_battle_event
                and (
                    "阿哈" in str(skill.get("name") or "")
                    or "Elation" in str(sk_type)
                    or sk_id in (7000101, 70001)
                )
            )
            side = "system" if is_battle_event else ("enemy" if is_enemy else "ally")

            actor_uid = int(avatar["uid"]) if avatar.get("uid") is not None else None
            if is_battle_event:
                actor = "阿哈时刻" if is_aha else str(caster.get("name") or skill.get("name") or "关卡机制")
            elif is_enemy:
                actor = _resolve_enemy_name(actor_uid)
            else:
                actor = _resolve_ally_name(actor_uid)

            sk_dict_entry = skills_dict.get(str(sk_id)) or {}
            sk_name = str(skill.get("name") or sk_dict_entry.get("name") or sk_type)

            targets_out: List[str] = []
            sel_ref = data.get("selected_target")
            sel_tgt = _resolve_entity_name(sel_ref)
            if sel_tgt:
                targets_out.append(sel_tgt)
            raw_targets = data.get("targets") or ()
            sub_targets = data.get("sub_targets") or ()
            unique_ally_uids = set()
            target_teams = set()
            for t in (*raw_targets, *sub_targets):
                if isinstance(t, Mapping) and t.get("team"):
                    target_teams.add(str(t.get("team")))
                tn = _resolve_entity_name(t)
                if tn and tn not in targets_out:
                    targets_out.append(tn)
                if (
                    isinstance(t, Mapping)
                    and t.get("team") == "Player"
                    and not bool(t.get("is_servant"))
                    and t.get("entity_type") != "Servant"
                    and t.get("uid") is not None
                ):
                    unique_ally_uids.add(int(t["uid"]))
            if isinstance(sel_ref, Mapping) and sel_ref.get("team"):
                target_teams.add(str(sel_ref.get("team")))

            sk_eff = str(sk_dict_entry.get("effect") or "")
            sk_tag = str(sk_dict_entry.get("tag") or "")
            if (
                is_enemy
                and sk_eff != "AoEAttack"
                and sk_tag != "群攻"
                and isinstance(sel_ref, Mapping)
                and sel_ref.get("team") == "Player"
                and not bool(sel_ref.get("is_servant"))
                and sel_ref.get("entity_type") != "Servant"
                and sel_tgt
                and len(unique_ally_uids) < max(2, len(ally_order))
            ):
                observed_enemy_targets.append(sel_tgt)
            if is_aha or sk_eff == "AoEAttack" or sk_tag == "群攻":
                target_scope = "all_enemies"
            elif sk_eff == "Blast" or sk_tag == "扩散" or bool(sub_targets):
                target_scope = "blast"
            elif sk_eff == "Bounce" or sk_tag == "弹射":
                target_scope = "bounce"
            elif sk_eff == "SingleAttack" or sk_tag == "单攻":
                target_scope = "single_enemy"
            elif target_teams and target_teams == {"Player"}:
                if len(unique_ally_uids) >= 2:
                    target_scope = "all_allies"
                elif sel_tgt and sel_tgt == actor and len(targets_out) <= 1:
                    target_scope = "self"
                else:
                    target_scope = "single_ally"
            elif targets_out and target_teams == {"Enemy"}:
                target_scope = "blast" if len(targets_out) >= 2 and sel_tgt else "single_enemy"
            else:
                target_scope = ""

            is_explicit_single_ally_target = False
            if (
                isinstance(sel_ref, Mapping)
                and sel_ref.get("team") == "Player"
                and not bool(sel_ref.get("is_servant"))
                and sel_ref.get("entity_type") != "Servant"
                and sel_tgt
                and sel_tgt != actor
                and len(unique_ally_uids) <= 1
            ):
                sel_uid = sel_ref.get("uid")
                if sel_uid is None or actor_uid is None or int(sel_uid) != actor_uid:
                    is_explicit_single_ally_target = True

            is_ult = sk_type == "Ultra"
            is_servant = sk_type == "Servant"
            is_followup = sk_type in ("Insert", "Follow-Up")
            is_natural_turn = (
                not is_enemy
                and not is_battle_event
                and sk_type in ("Normal", "BPSkill")
                and cur_turn_owner_team == "Player"
            )

            turn_idx_for_actor: Optional[int] = None
            ult_idx_for_actor: Optional[int] = None
            if side == "ally":
                if sk_type in ("Normal", "BPSkill"):
                    turn_idx_for_actor = turn_counter_by_actor.get(actor, 0) + 1
                    turn_counter_by_actor[actor] = turn_idx_for_actor
                    tok = "skill" if sk_type == "BPSkill" else "basic"
                    observed_turn_tokens.setdefault(actor, []).append(tok)
                    if is_explicit_single_ally_target:
                        observed_turn_targets.setdefault(actor, {})[turn_idx_for_actor] = sel_tgt
                    ally_turn_seq += 1
                    ally_operable_seq += 1
                    wave_had_operable = True
                    cur_ult_burst_av = None
                    is_extra_turn = not is_natural_turn
                    if cur_player_turn_actor == actor:
                        cur_player_turn_acted = True
                    last_ally_turn = {
                        "actor": actor,
                        "action": turn_idx_for_actor,
                        "wave": cur_wave,
                        "av": cur_av,
                        "turn_ended": is_extra_turn,
                        "is_extra": is_extra_turn,
                    }
                    last_operable_ally = {"kind": "turn", **last_ally_turn}
                elif is_ult:
                    ult_idx_for_actor = ult_counter_by_actor.get(actor, 0) + 1
                    ult_counter_by_actor[actor] = ult_idx_for_actor
                    if is_explicit_single_ally_target:
                        observed_ult_targets.setdefault(actor, {})[ult_idx_for_actor] = sel_tgt

                    ready_info: Optional[Dict[str, Any]] = None
                    if actor_uid is not None:
                        pend = pending_ult_ready_since.pop(actor_uid, None)
                        if pend is not None and abs(cur_av - float(pend.get("spent_av", cur_av))) <= 0.05:
                            ready_info = pend
                        cur_r = ult_ready_since.pop(actor_uid, None)
                        if ready_info is None:
                            ready_info = cur_r

                    slot_index_by_name = {
                        ally_states[u]["name"]: idx
                        for idx, u in enumerate(ally_order)
                        if u in ally_states
                    }
                    if ready_info is not None:
                        crossed_wave = cur_wave > int(ready_info["wave"])
                        elapsed_turns = ally_turn_seq - int(ready_info["turn_seq"])
                        elapsed_operable = ally_operable_seq - int(ready_info["operable_seq"])
                        elapsed_av = cur_av - float(ready_info["av"])
                        reversed_slot_ult = bool(
                            (not crossed_wave)
                            and elapsed_turns == 0
                            and elapsed_operable > 0
                            and last_operable_ally is not None
                            and last_operable_ally.get("kind") == "ult"
                            and last_operable_ally.get("actor") != actor
                            and int(last_operable_ally.get("wave") or 0) == cur_wave
                            and abs(cur_av - float(last_operable_ally.get("av") or 0.0)) <= 0.08
                            and slot_index_by_name.get(str(last_operable_ally.get("actor")), 999)
                            > slot_index_by_name.get(actor, 999)
                        )
                        held_to_turn_begin = bool(
                            elapsed_av > 0.08
                            and cur_player_turn_actor is not None
                            and not cur_player_turn_acted
                        )
                        was_held = crossed_wave or (elapsed_turns > 0) or reversed_slot_ult or held_to_turn_begin
                        if was_held:
                            inferred_anchor: Optional[UltAnchor] = None
                            if crossed_wave and not wave_had_operable:
                                inferred_anchor = UltAnchor(window="wave_start", wave=cur_wave)
                            elif cur_player_turn_actor is not None and not cur_player_turn_acted:
                                next_t = turn_counter_by_actor.get(cur_player_turn_actor, 0) + 1
                                inferred_anchor = UltAnchor(
                                    window="turn_begin",
                                    actor=cur_player_turn_actor,
                                    action=next_t,
                                    wave=(cur_wave if cur_wave > 1 else None),
                                )
                            elif (
                                last_operable_ally is not None
                                and last_operable_ally.get("kind") == "ult"
                                and last_operable_ally.get("actor") != actor
                                and int(last_operable_ally.get("wave") or 0) == cur_wave
                                and abs(cur_av - float(last_operable_ally.get("av") or 0.0)) <= 0.08
                            ):
                                inferred_anchor = UltAnchor(
                                    window="after_ultimate",
                                    actor=str(last_operable_ally["actor"]),
                                    action=int(last_operable_ally["action"]),
                                    wave=(cur_wave if cur_wave > 1 else None),
                                )
                            elif last_ally_turn is not None and (
                                int(last_ally_turn.get("wave") or 0) == cur_wave or not crossed_wave
                            ):
                                in_turn = (
                                    cur_player_turn_actor == last_ally_turn.get("actor") and cur_player_turn_acted
                                ) or bool(last_ally_turn.get("is_extra"))
                                win = "after_action" if in_turn else "turn_end"
                                inferred_anchor = UltAnchor(
                                    window=win,
                                    actor=str(last_ally_turn["actor"]),
                                    action=int(last_ally_turn["action"]),
                                    wave=(cur_wave if cur_wave > 1 else None),
                                )
                            elif crossed_wave:
                                if (
                                    last_ally_ult is not None
                                    and last_ally_ult.get("actor") != actor
                                    and int(last_ally_ult.get("wave") or 0) == cur_wave
                                ):
                                    inferred_anchor = UltAnchor(
                                        window="after_ultimate",
                                        actor=str(last_ally_ult["actor"]),
                                        action=int(last_ally_ult["action"]),
                                        wave=cur_wave,
                                    )
                                else:
                                    inferred_anchor = UltAnchor(window="wave_start", wave=cur_wave)
                            if inferred_anchor is not None:
                                observed_ult_delays.setdefault(actor, {})[ult_idx_for_actor] = inferred_anchor

                    ally_operable_seq += 1
                    wave_had_operable = True
                    if (
                        cur_ult_burst_av is not None
                        and cur_wave == cur_ult_burst_wave
                        and abs(cur_av - cur_ult_burst_av) <= 0.08
                    ):
                        if actor not in ult_bursts[-1]:
                            ult_bursts[-1].append(actor)
                    else:
                        ult_bursts.append([actor])
                        cur_ult_burst_wave = cur_wave
                    cur_ult_burst_av = cur_av
                    last_ally_ult = {
                        "actor": actor,
                        "action": ult_idx_for_actor,
                        "wave": cur_wave,
                        "av": cur_av,
                    }
                    last_operable_ally = {"kind": "ult", **last_ally_ult}
                    if actor_uid is not None and actor_uid in ally_states and ally_states[actor_uid].get("uses_special_sp"):
                        ast_u = ally_states[actor_uid]
                        if float(ast_u.get("last_special_cost") or 0.0) > 0.0:
                            ast_u["ult_threshold"] = min(
                                float(ast_u["ult_threshold"]),
                                float(ast_u["last_special_cost"]),
                            )
                        if float(ast_u.get("energy") or 0.0) >= float(ast_u["ult_threshold"]) - 1e-3:
                            ult_ready_since[actor_uid] = {
                                "turn_seq": ally_turn_seq,
                                "operable_seq": ally_operable_seq,
                                "wave": cur_wave,
                                "av": cur_av,
                            }

            action_id = int(data.get("action_id") or 0)
            entry_idx = len(timeline)
            en_before_snap: Dict[int, float] = {uid: float(st["energy"]) for uid, st in ally_states.items()}
            if is_ult and actor_uid is not None and actor_uid in pending_ult_cost:
                en_before_snap[actor_uid] = float(pending_ult_cost.pop(actor_uid))

            timeline.append(
                {
                    "seq": entry_idx + 1,
                    "av": round(cur_av, 2),
                    "cycle": cur_cycle,
                    "wave": cur_wave,
                    "side": side,
                    "actor": actor,
                    "actor_uid": actor_uid,
                    "is_enemy": is_enemy,
                    "is_ult": is_ult,
                    "is_aha": is_aha,
                    "is_extra": False if is_natural_turn else (side == "ally" and sk_type in ("Normal", "BPSkill")),
                    "is_followup": is_followup or is_servant,
                    "operable": bool(side == "ally" and (turn_idx_for_actor is not None or ult_idx_for_actor is not None)),
                    "action_type": sk_type,
                    "skill_id": sk_id,
                    "skill_name": sk_name,
                    "targets": targets_out,
                    "target_scope": target_scope,
                    "damage": 0.0,
                    "damage_by_type": {},
                    "damage_by_target": {},
                    "turn_index_for_actor": turn_idx_for_actor,
                    "ult_index_for_actor": ult_idx_for_actor,
                    "sp_after": None,
                    "sp_delta": 0,
                    "energy_changes": [],
                    "heal_total": 0.0,
                    "shield_total": 0.0,
                    "state_after": None,
                    "note": "阿哈时刻" if is_aha else ("忆灵技" if is_servant else ""),
                }
            )
            open_action_idx = entry_idx
            open_action_en_before = en_before_snap
            if action_id > 0 and action_id not in action_idx_by_action_id:
                action_idx_by_action_id[action_id] = entry_idx

        elif ev == "OnDamage" and battle_started:
            attacker = data.get("attacker") if isinstance(data.get("attacker"), Mapping) else {}
            atk_detail = data.get("attacker_detail") if isinstance(data.get("attacker_detail"), Mapping) else {}
            tgt_ref = data.get("target") if isinstance(data.get("target"), Mapping) else {}
            tgt_name = _resolve_entity_name(tgt_ref)
            tgt_uid_raw = tgt_ref.get("uid")
            if tgt_ref.get("team") == "Enemy" and tgt_uid_raw is not None and data.get("hp_final") is not None:
                euid_t = int(tgt_uid_raw)
                if euid_t in enemy_states:
                    enemy_states[euid_t]["current_hp"] = max(0.0, float(data.get("hp_final") or 0.0))

            dmg_eff = str(data.get("skill_effect") or "")
            aid = int(data.get("action_id") or 0)
            idx = action_idx_by_action_id.get(aid)
            if idx is not None and dmg_eff in ("AoEAttack", "Blast", "SingleAttack", "Bounce"):
                r_cur = timeline[idx]
                if not r_cur.get("target_scope"):
                    eff_map = {"AoEAttack": "all_enemies", "Blast": "blast", "SingleAttack": "single_enemy", "Bounce": "bounce"}
                    r_cur["target_scope"] = eff_map[dmg_eff]

            if attacker.get("team") != "Player":
                if idx is not None and tgt_name and tgt_name not in timeline[idx]["targets"]:
                    timeline[idx]["targets"].append(tgt_name)
                continue
            dmg = max(0.0, float(data.get("damage") or 0.0))
            if dmg <= 0.0:
                continue
            total_player_damage += dmg
            uid_raw = attacker.get("uid")
            owner_name = _resolve_ally_name(int(uid_raw)) if uid_raw is not None else "关卡机制"
            if atk_detail.get("entity_type") in ("BattleEvent", "LevelEntity"):
                owner_name = "阿哈 / 关卡机制"
            damage_by_owner[owner_name] = round(damage_by_owner.get(owner_name, 0.0) + dmg, 2)
            dtype = str(data.get("type") or "Direct")
            damage_by_type[dtype] = round(damage_by_type.get(dtype, 0.0) + dmg, 2)

            if idx is not None:
                row = timeline[idx]
                row["damage"] = round(float(row["damage"]) + dmg, 2)
                dbt = row["damage_by_type"]
                dbt[dtype] = round(float(dbt.get(dtype, 0.0)) + dmg, 2)
                if tgt_name:
                    dbtgt = row["damage_by_target"]
                    dbtgt[tgt_name] = round(float(dbtgt.get(tgt_name, 0.0)) + dmg, 2)
                    if tgt_name not in row["targets"]:
                        row["targets"].append(tgt_name)
            elif dtype == "DoT":
                # 回合初持续伤害：若上一条仍为当前 AV 的 DoT 汇总则合并，否则追加一条 DoT 节点
                if (
                    timeline
                    and timeline[-1].get("action_type") == "DoT"
                    and abs(float(timeline[-1]["av"]) - round(cur_av, 2)) < 0.02
                    and timeline[-1].get("actor") == owner_name
                ):
                    row = timeline[-1]
                    row["damage"] = round(float(row["damage"]) + dmg, 2)
                    dbt = row["damage_by_type"]
                    dbt[dtype] = round(float(dbt.get(dtype, 0.0)) + dmg, 2)
                    if tgt_name:
                        dbtgt = row.setdefault("damage_by_target", {})
                        dbtgt[tgt_name] = round(float(dbtgt.get(tgt_name, 0.0)) + dmg, 2)
                        if tgt_name not in row["targets"]:
                            row["targets"].append(tgt_name)
                else:
                    entry_idx = len(timeline)
                    timeline.append(
                        {
                            "seq": entry_idx + 1,
                            "av": round(cur_av, 2),
                            "cycle": cur_cycle,
                            "wave": cur_wave,
                            "side": "ally",
                            "actor": owner_name,
                            "actor_uid": int(uid_raw) if uid_raw is not None else None,
                            "is_enemy": False,
                            "is_ult": False,
                            "is_aha": False,
                            "is_extra": False,
                            "is_followup": True,
                            "operable": False,
                            "action_type": "DoT",
                            "skill_id": 0,
                            "skill_name": "持续伤害结算",
                            "targets": [tgt_name] if tgt_name else [],
                            "target_scope": "single_enemy" if tgt_name else "",
                            "damage": round(dmg, 2),
                            "damage_by_type": {dtype: round(dmg, 2)},
                            "damage_by_target": {tgt_name: round(dmg, 2)} if tgt_name else {},
                            "turn_index_for_actor": None,
                            "ult_index_for_actor": None,
                            "sp_after": None,
                            "sp_delta": 0,
                            "energy_changes": [],
                            "heal_total": 0.0,
                            "shield_total": 0.0,
                            "state_after": _snapshot_v2_state(),
                            "note": "DoT",
                        }
                    )

        elif ev == "OnBattleEnd":
            _finalize_open_action()
            if not stage_id and data.get("stage_id"):
                stage_id = int(data.get("stage_id") or 0)
            battle_end_total_damage = float(data.get("total_damage") or 0.0)
            battle_end_av = float(data.get("action_value", cur_av) or cur_av)
            battle_end_cycle = int(data.get("cycle") if data.get("cycle") is not None else _cycle_of_av(battle_end_av))

    _finalize_open_action()

    if not pre_battle_team or not any(has_complete_pre_battle_panel(pb) for pb in pre_battle_team):
        raise ValueError("该日志不是完整的 Veritas V2 格式（缺少 team_pre_battle 战前面板）。")

    # 补齐 light_cone_id / rank / enhanced_id 字段以供后续自由仿真与手动排轴使用
    enriched_pb_team: List[Dict[str, Any]] = []
    for pb in pre_battle_team:
        item = deepcopy(pb)
        uid = int(item.get("uid") or item.get("avatar_id") or 0)
        if "light_cone_id" not in item and uid in lc_id_map:
            item["light_cone_id"] = lc_id_map[uid]
        if "light_cone_rank" not in item and uid in lc_rank_map:
            item["light_cone_rank"] = lc_rank_map[uid]
        if "enhanced_id" not in item and uid in enhanced_map:
            item["enhanced_id"] = enhanced_map[uid]
        enriched_pb_team.append(item)

    characters = [
        _build_character_card(pb, slot_idx=idx, tmap=tmap, char_db=char_db)
        for idx, pb in enumerate(enriched_pb_team)
    ]

    # 构建基线声明式 RotationPlan
    member_plans: List[MemberPlan] = []
    for ch in characters:
        cname = ch["name"]
        toks = observed_turn_tokens.get(cname, [])
        base_rot = _best_rotation_for_sequence(toks)
        cycle_str = ROTATION_PRESETS[base_rot]
        sparse_actions: Dict[int, str] = {}
        for idx0, tok in enumerate(toks):
            expected = "skill" if cycle_str[idx0 % len(cycle_str)] == "E" else "basic"
            if tok != expected:
                sparse_actions[idx0 + 1] = tok
        raw_turn_tgts = observed_turn_targets.get(cname, {})
        raw_ult_tgts = observed_ult_targets.get(cname, {})
        all_ally_tgts = list(raw_turn_tgts.values()) + list(raw_ult_tgts.values())
        default_tgt: Optional[str] = None
        sparse_turn_tgts: Dict[int, str] = {}
        sparse_ult_tgts: Dict[int, str] = {}
        if all_ally_tgts:
            default_tgt = Counter(all_ally_tgts).most_common(1)[0][0]
            sparse_turn_tgts = {k: v for k, v in raw_turn_tgts.items() if v != default_tgt}
            sparse_ult_tgts = {k: v for k, v in raw_ult_tgts.items() if v != default_tgt}
        member_plans.append(
            MemberPlan(
                member=cname,
                rotation=base_rot,
                actions=sparse_actions,
                targets=sparse_turn_tgts,
                default_target=default_tgt,
                ult_targets=sparse_ult_tgts,
                ult_delays=observed_ult_delays.get(cname, {}),
            )
        )
    default_slot_names = [ch["name"] for ch in characters]
    slot_rank = {name: i for i, name in enumerate(default_slot_names)}
    edge_weights: Dict[Tuple[str, str], int] = {}
    for burst in ult_bursts:
        if len(burst) < 2:
            continue
        for i in range(len(burst)):
            for j in range(i + 1, len(burst)):
                if burst[i] in slot_rank and burst[j] in slot_rank and burst[i] != burst[j]:
                    pair = (burst[i], burst[j])
                    edge_weights[pair] = edge_weights.get(pair, 0) + 1

    inferred_ult_order: Optional[Tuple[str, ...]] = None
    if edge_weights and len(default_slot_names) >= 2:
        clean_edges: Dict[Tuple[str, str], int] = {}
        for a in default_slot_names:
            for b in default_slot_names:
                if a >= b:
                    continue
                w_ab = edge_weights.get((a, b), 0)
                w_ba = edge_weights.get((b, a), 0)
                if w_ab > w_ba:
                    clean_edges[(a, b)] = w_ab - w_ba
                elif w_ba > w_ab:
                    clean_edges[(b, a)] = w_ba - w_ab
                elif w_ab > 0:
                    if slot_rank[a] < slot_rank[b]:
                        clean_edges[(a, b)] = w_ab
                    else:
                        clean_edges[(b, a)] = w_ba
        if clean_edges:
            remaining = set(default_slot_names)
            ordered: List[str] = []
            while remaining:
                indeg = {
                    n: sum(1 for (u, v) in clean_edges if u in remaining and v == n)
                    for n in remaining
                }
                zero_in = [n for n in remaining if indeg[n] == 0]
                if zero_in:
                    pick = min(zero_in, key=lambda n: slot_rank[n])
                else:
                    pick = min(
                        remaining,
                        key=lambda n: (
                            sum(w for (u, v), w in clean_edges.items() if u in remaining and v == n),
                            slot_rank[n],
                        ),
                    )
                ordered.append(pick)
                remaining.remove(pick)
            if ordered != default_slot_names:
                inferred_ult_order = tuple(ordered)

    inferred_plan = RotationPlan(
        members=tuple(member_plans),
        aim="boss",
        ult_order=inferred_ult_order,
    ).to_canonical_dict()

    final_av = battle_end_av if battle_end_av is not None else cur_av
    final_wave_av = round(max(0.0, float(final_av) - wave_start_av_val), 2)
    wave_avs_out = wave_avs_list + [final_wave_av]
    final_total_dmg = (
        battle_end_total_damage
        if battle_end_total_damage is not None and battle_end_total_damage > 0.0
        else total_player_damage
    )
    stage_meta = (tmap.get("stages") or {}).get(str(stage_id)) or {}
    stage_name = str(stage_meta.get("name") or (f"关卡 {stage_id}" if stage_id else "未知关卡"))
    stage_loader = getattr(assets.stage_factory, "stage_loader", None)
    challenge_mode = (
        stage_loader.detect_challenge_mode(stage_id)
        if stage_loader is not None and stage_id > 0
        else str(stage_meta.get("mode") or "Other")
    )
    scoring_mode = default_scoring_mode_for_challenge(challenge_mode)
    if challenge_mode == "MoC":
        prior_cycles_by_wave: Dict[int, int] = {1: 0}
        for w_idx in range(2, len(wave_avs_list) + 2):
            prior_cycles_by_wave[w_idx] = prior_cycles_by_wave[w_idx - 1] + wave_cycle_from_elapsed(
                wave_avs_list[w_idx - 2]
            )
        for row in timeline:
            w_num = int(row.get("wave") or 1)
            w_start = wave_start_av_by_wave.get(w_num, 0.0)
            row["cycle"] = prior_cycles_by_wave.get(w_num, 0) + wave_cycle_from_elapsed(
                max(0.0, float(row["av"]) - w_start)
            )
        final_cycle = sum(wave_cycle_from_elapsed(w_av) for w_av in wave_avs_out)
    else:
        for row in timeline:
            row["cycle"] = wave_cycle_from_elapsed(float(row["av"]))
        final_cycle = wave_cycle_from_elapsed(float(final_av))

    auto_extra_mb_ids, entry_element, entry_toughness, entry_actor_uid = resolve_v2_maze_buffs_and_entry(
        maze_buff_ids,
        ally_order,
        v2_wave0_max_stance,
        v2_pre_battle_stance,
    )
    leader_uid: Optional[int] = (
        v2_enter_battle_owner_uid
        if v2_enter_battle_owner_uid > 0 and v2_enter_battle_owner_uid in ally_order
        else (entry_actor_uid if entry_actor_uid in ally_order else None)
    )
    if leader_uid is not None and entry_element and entry_element != "NoWeakness":
        base_maze_st = _get_skill_maze_show_stance(assets.loader, leader_uid)
        if base_maze_st > 0.0 and (
            entry_toughness > base_maze_st + 1e-3
            or (
                entry_toughness == 10.0
                and any(float(st) <= 1e-6 for st in v2_pre_battle_stance.values())
            )
        ):
            entry_toughness = float(base_maze_st)
    team_leader = _resolve_ally_name(leader_uid) if leader_uid is not None else None

    buff_dict = tmap.get("maze_buffs") or {}
    maze_buff_names = [
        str((buff_dict.get(str(bid)) or {}).get("name") or f"Buff#{bid}")
        for bid in maze_buff_ids
    ]

    return {
        "meta": {
            "filename": Path(filename).name,
            "stage_id": stage_id,
            "stage_name": stage_name,
            "challenge_mode": challenge_mode,
            "challenge_mode_label": challenge_mode_label(challenge_mode),
            "scoring_mode": scoring_mode,
            "scoring_mode_label": scoring_mode_label(scoring_mode),
            "maze_buff_ids": maze_buff_ids,
            "extra_maze_buff_ids": list(auto_extra_mb_ids),
            "maze_buff_names": maze_buff_names,
            "entry_element": entry_element,
            "entry_toughness": round(float(entry_toughness), 2),
            "team_leader": team_leader,
            "enemy_retarget_overrides": {str(i): name for i, name in enumerate(observed_enemy_targets)},
            "wave_count": max(max_waves, len(wave_avs_out)),
            "max_cycles": max_cycles,
            "final_av": round(float(final_av), 2),
            "final_cycle": int(final_cycle),
            "final_wave_av": final_wave_av,
            "wave_avs": wave_avs_out,
            "total_damage": round(float(final_total_dmg), 2),
            "dpav": round(float(final_total_dmg) / max(1.0, float(final_av)), 2),
            "turn_count": sum(1 for row in timeline if row.get("turn_index_for_actor") is not None),
            "ult_count": sum(1 for row in timeline if row["is_ult"]),
            "operable_count": sum(1 for row in timeline if row.get("operable")),
            "enemy_names": list(dict.fromkeys(enemy_names.values())),
            "technique_users": technique_users,
        },
        "pre_battle_team": enriched_pb_team,
        "characters": characters,
        "timeline": timeline,
        "damage_by_owner": damage_by_owner,
        "damage_by_type": damage_by_type,
        "inferred_plan": inferred_plan,
    }


def reconcile_v2_log_text(
    log_text: str,
    *,
    filename: str = "uploaded.jsonl",
) -> Dict[str, Any]:
    """将上传或选中的 V2 日志交由官方 VM `reconcile_log` 执行 `< 0.0001%` 精确对账复核。"""
    assets = get_engine_assets()
    base_name = Path(filename).name
    case = GOLDEN_CASES_BY_LOG.get(base_name)
    skill_levels_by_uid = case.skill_levels_by_uid if case is not None else None
    disabled_traces_by_uid = case.disabled_traces_by_uid if case is not None else None

    with tempfile.TemporaryDirectory() as tmp_dir:
        tmp_path = Path(tmp_dir) / (base_name or "uploaded.jsonl")
        tmp_path.write_text(log_text, encoding="utf-8")
        with get_simulation_lock():
            rep = reconcile_log(
                str(tmp_path),
                db=assets.char_db,
                loader=assets.loader,
                force_data_driven=True,
                skill_levels_by_uid=skill_levels_by_uid,
                disabled_traces_by_uid=disabled_traces_by_uid,
            )

    passed = (
        rep.turn_matched == rep.turn_total
        and rep.ult_matched == rep.ult_total
        and rep.sp_granted == 0
        and rep.ult_energy_granted == 0.0
        and rep.memoria_granted == 0.0
        and rep.forced_or_failed == 0
        and len(rep.enemy_hit_mismatches) == 0
        and rep.max_turn_err < 1e-6
        and (case is None or case.total_limit is None or rep.total_err < case.total_limit)
    )
    return {
        "stage_id": int(rep.meta.stage_id),
        "total_err": float(rep.total_err),
        "max_turn_err": float(rep.max_turn_err),
        "turn_matched": int(rep.turn_matched),
        "turn_total": int(rep.turn_total),
        "ult_matched": int(rep.ult_matched),
        "ult_total": int(rep.ult_total),
        "enemy_hit_mismatches_count": len(rep.enemy_hit_mismatches),
        "sp_granted": int(rep.sp_granted),
        "ult_energy_granted": float(rep.ult_energy_granted),
        "golden_total_damage": round(float(rep.golden_total_damage), 2),
        "sim_total_damage": round(float(rep.sim_total_damage), 2),
        "passed": bool(passed),
    }


def list_sample_logs() -> List[Dict[str, Any]]:
    """快速扫描 `battle_logs/*.jsonl` 首部元数据，返回前端可用的样本日志列表。"""
    assets = get_engine_assets()
    tmap = get_textmap_dict()
    stages_dict = tmap.get("stages") or {}
    logs_dir = assets.battle_logs_dir
    if not logs_dir.exists():
        return []

    out: List[Dict[str, Any]] = []
    for path in sorted(logs_dir.glob("*.jsonl"), reverse=True):
        mtime = path.stat().st_mtime
        cached = _SAMPLE_CACHE.get(path.name)
        if cached is not None and cached[0] == mtime:
            out.append(cached[1])
            continue

        stage_id = 0
        team_names: List[str] = []
        valid_v2 = False
        try:
            with path.open("r", encoding="utf-8") as fh:
                for line_no, raw in enumerate(fh):
                    if line_no >= 25:
                        break
                    s = raw.strip()
                    if not s:
                        continue
                    obj = json.loads(s)
                    ev = obj.get("event")
                    data = obj.get("data") or {}
                    if ev == "OnSetBattleLineup":
                        pb = data.get("team_pre_battle") or []
                        if pb and has_complete_pre_battle_panel(pb[0]):
                            valid_v2 = True
                        if not team_names:
                            team_names = [str(m.get("name") or f"UID_{m.get('uid')}") for m in pb if isinstance(m, Mapping)]
                    elif ev == "OnBattleBegin":
                        stage_id = int(data.get("stage_id") or stage_id or 0)
                        if not team_names:
                            pb = data.get("pre_battle_team") or []
                            if pb and has_complete_pre_battle_panel(pb[0]):
                                valid_v2 = True
                            team_names = [str(m.get("name") or f"UID_{m.get('uid')}") for m in pb if isinstance(m, Mapping)]
                        if stage_id and team_names:
                            break
        except Exception:
            continue

        if not valid_v2 or not team_names:
            continue

        g_case = GOLDEN_CASES_BY_LOG.get(path.name)
        if not stage_id and g_case is not None:
            stage_id = int(g_case.stage_id)
        stage_meta = (stages_dict.get(str(stage_id)) or {}) if stage_id else {}
        stage_name = str(stage_meta.get("name") or (f"关卡 {stage_id}" if stage_id else "未知关卡"))
        stage_loader = getattr(assets.stage_factory, "stage_loader", None)
        ch_mode = (
            stage_loader.detect_challenge_mode(stage_id)
            if stage_loader is not None and stage_id > 0
            else str(stage_meta.get("mode") or "Other")
        )
        sc_mode = default_scoring_mode_for_challenge(ch_mode)
        entry = {
            "filename": path.name,
            "stage_id": stage_id,
            "stage_name": stage_name,
            "challenge_mode": ch_mode,
            "challenge_mode_label": challenge_mode_label(ch_mode),
            "scoring_mode": sc_mode,
            "scoring_mode_label": scoring_mode_label(sc_mode),
            "team_names": team_names,
            "size_kb": round(path.stat().st_size / 1024.0, 1),
            "is_golden": g_case is not None,
        }
        _SAMPLE_CACHE[path.name] = (mtime, entry)
        out.append(entry)

    return out
