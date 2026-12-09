# coding: utf-8
"""Python -> Rust (`hsr_kernel`) V2 Golden-Case Bridge & Differential Verifier (Phase 3).

Exports an initialized Python `TurnSimulator` (built from official `TurnBasedGameData`
and Veritas V2 pre-battle panels) directly into `hsr_kernel.TurnSimulator`, including:
- All compiled `ConfigAbility` JSONs (characters, memosprites, enemies, battle events)
- All global modifiers & `TaskListTemplate` registries
- Full entity stats, white base stats, weaknesses, custom `damage_res`, monster metadata
- Per-entity `entity_dynamics` (hash -> float) & `unlocked_ranks` trigger hashes
- Stage metadata (`stage_type`, `elation_points`, `invasion_monster_params`)
"""

from __future__ import annotations

import json
import os
from dataclasses import dataclass
from typing import Any, Dict, List, Mapping, Optional, Sequence, Set, Tuple

import hsr_kernel


@dataclass
class BridgeExportStats:
    """Summary of objects exported from Python `TurnSimulator` into `hsr_kernel.TurnSimulator`."""

    entities_exported: int = 0
    abilities_loaded: int = 0
    global_modifiers_loaded: int = 0
    global_templates_loaded: int = 0
    dynamic_entries_loaded: int = 0
    rank_hashes_loaded: int = 0


def _extract_skill_abilities(spec: Any) -> Tuple[str, str, str, str]:
    """Extract `(basic, skill, ult, talent)` EntryAbility names from an `EntitySpec`."""
    basic = ""
    skill = ""
    ult = ""
    talent = ""
    cfg = getattr(spec, "config", None)
    if isinstance(cfg, Mapping):
        skill_list = cfg.get("SkillList") or []
        if isinstance(skill_list, list):
            for sk in skill_list:
                if not isinstance(sk, Mapping):
                    continue
                stype = str(sk.get("SkillType") or "")
                sname = str(sk.get("Name") or "")
                entry = str(sk.get("EntryAbility") or "")
                if not entry:
                    continue
                if (stype == "Normal" or (not stype and sname == "Skill01")) and not basic:
                    basic = entry
                elif stype in ("BPSkill", "Skill") and not skill:
                    skill = entry
                elif stype == "Servant" and not basic:
                    basic = entry
                    if not skill:
                        skill = entry
                elif stype == "Ultra" and not ult:
                    ult = entry
                elif stype in ("Talent", "Passive") and not talent:
                    talent = entry
    return basic, skill, ult, talent


def _collect_entity_dynamics(rt: Any, entity_name: str, spec: Any) -> Dict[int, float]:
    """Merge `spec.dynamic_floats` and live `rt.entity_dynamics[entity_name]` into `{int: float}`."""
    merged: Dict[int, float] = {}
    if spec is not None:
        raw_df = getattr(spec, "dynamic_floats", None) or {}
        if isinstance(raw_df, Mapping):
            for k, v in raw_df.items():
                try:
                    ki = int(k) if isinstance(k, int) else hsr_kernel.dotnet_hash(str(k))
                    merged[ki] = float(v)
                except (TypeError, ValueError):
                    continue
    ed = getattr(rt, "entity_dynamics", None) or {}
    ent_map = ed.get(entity_name)
    if isinstance(ent_map, Mapping):
        for k, v in ent_map.items():
            try:
                ki = int(k) if isinstance(k, int) else hsr_kernel.dotnet_hash(str(k))
                merged[ki] = float(v)
            except (TypeError, ValueError):
                continue
    return merged


def _collect_rank_hashes(spec: Any) -> List[int]:
    """Extract unlocked eidolon / rank trigger hashes as `List[int]`."""
    if spec is None:
        return []
    raw = getattr(spec, "unlocked_ranks", None) or ()
    out: List[int] = []
    for item in raw:
        try:
            if isinstance(item, int):
                out.append(item)
            elif isinstance(item, str) and item:
                out.append(hsr_kernel.dotnet_hash(item))
        except (TypeError, ValueError):
            continue
    return out


def export_sim_to_rust(
    py_sim: Any,
    *,
    crit_mode: str = "always",
    auto_ult: bool = False,
) -> Tuple[hsr_kernel.TurnSimulator, BridgeExportStats]:
    """Export an initialized Python `TurnSimulator` into a pure-Rust `hsr_kernel.TurnSimulator`."""
    sp_mgr = getattr(py_sim, "sp_manager", None)
    init_sp = int(getattr(sp_mgr, "current_sp", 3)) if sp_mgr is not None else 3
    max_sp = int(getattr(sp_mgr, "max_sp", 5)) if sp_mgr is not None else 5

    rsim = hsr_kernel.TurnSimulator(
        crit_mode=crit_mode,
        auto_ult=auto_ult,
        initial_sp=init_sp,
        max_sp=max_sp,
    )
    stats = BridgeExportStats()

    rt = getattr(py_sim, "vm_runtime", None)
    entity_specs: Mapping[str, Any] = getattr(rt, "entity_specs", {}) if rt is not None else {}
    loader = getattr(rt, "loader", None) if rt is not None else None

    loaded_abilities: Set[str] = set()
    loaded_gmods: Set[str] = set()
    loaded_gtpls: Set[str] = set()

    def _load_ability_dict(ab_map: Mapping[str, Any]) -> None:
        for ab_name, ab_obj in ab_map.items():
            if not ab_name or ab_name in loaded_abilities or not isinstance(ab_obj, Mapping):
                continue
            rsim.load_ability_json(ab_name, json.dumps(ab_obj, ensure_ascii=False))
            loaded_abilities.add(ab_name)
            stats.abilities_loaded += 1

    def _load_gmod_dict(gm_map: Mapping[str, Any]) -> None:
        for m_name, m_obj in gm_map.items():
            if not m_name or m_name in loaded_gmods or not isinstance(m_obj, Mapping):
                continue
            rsim.load_global_modifier_json(m_name, json.dumps(m_obj, ensure_ascii=False))
            loaded_gmods.add(m_name)
            stats.global_modifiers_loaded += 1

    def _load_gtpl_dict(gt_map: Mapping[str, Any]) -> None:
        for t_name, t_obj in gt_map.items():
            if not t_name or t_name in loaded_gtpls:
                continue
            if isinstance(t_obj, (list, Mapping)):
                rsim.load_global_template_json(t_name, json.dumps(t_obj, ensure_ascii=False))
                loaded_gtpls.add(t_name)
                stats.global_templates_loaded += 1

    # 1. Export all abilities, global modifiers, and global templates from entity specs
    for spec in entity_specs.values():
        _load_ability_dict(getattr(spec, "abilities", None) or {})
        _load_gmod_dict(getattr(spec, "global_modifiers", None) or {})
        _load_gtpl_dict(getattr(spec, "global_templates", None) or {})

    # Also export global templates/modifiers cached on GameDataLoader
    if loader is not None:
        _load_gmod_dict(getattr(loader, "_global_mod_by_name", None) or {})
        _load_gtpl_dict(getattr(loader, "_global_tpl_by_name", None) or {})

    # 2. Export all entities with full panel stats, white stats, weaknesses, damage_res, & metadata
    for ent in getattr(py_sim, "entities", ()):
        name = str(ent.name)
        spec = entity_specs.get(name)
        basic_ab, skill_ab, ult_ab, talent_ab = _extract_skill_abilities(spec)
        enemy_skills: List[str] = []
        if ent.is_enemy and spec is not None:
            cfg = getattr(spec, "config", None)
            if isinstance(cfg, Mapping):
                for sk in cfg.get("SkillList") or []:
                    if isinstance(sk, Mapping) and sk.get("EntryAbility"):
                        enemy_skills.append(str(sk["EntryAbility"]))

        raw_weak = getattr(ent, "weaknesses", None) or ()
        weaknesses = [str(w) for w in raw_weak]

        rsim.add_entity(
            name=name,
            base_speed=float(getattr(ent, "base_speed", 100.0)),
            max_hp=float(getattr(ent, "base_max_hp", 3000.0)),
            is_enemy=bool(getattr(ent, "is_enemy", False)),
            base_atk=float(getattr(ent, "base_atk", 1000.0)),
            base_white_atk=float(getattr(ent, "base_white_atk", 0.0)),
            base_crit_rate=float(getattr(ent, "base_crit_rate", 0.05)),
            base_crit_dmg=float(getattr(ent, "base_crit_dmg", 0.50)),
            level=int(getattr(ent, "level", 80)),
            element=str(getattr(ent, "element", "") or ""),
            weaknesses=weaknesses,
            max_toughness=float(getattr(ent, "max_toughness", 0.0)),
            max_energy=float(getattr(ent, "max_energy", 120.0)),
            initial_energy=float(getattr(ent, "energy", 0.0)),
            policy=str(getattr(ent, "policy", "E") or "E"),
            basic_ability=basic_ab,
            skill_ability=skill_ab,
            ult_ability=ult_ab,
            talent_ability=talent_ab,
            enemy_skills=enemy_skills,
        )

        # Configure extended metadata & full secondary stats
        raw_res = getattr(ent, "damage_res", None) or {}
        dres: Dict[str, float] = {}
        if isinstance(raw_res, Mapping):
            for rk, rv in raw_res.items():
                try:
                    dres[str(rk)] = float(rv)
                except (TypeError, ValueError):
                    continue

        rsim.configure_entity_meta(
            name=name,
            avatar_id=int(getattr(ent, "avatar_id", 0) or 0),
            monster_id=int(getattr(ent, "monster_id", 0) or 0),
            monster_template_id=int(getattr(ent, "monster_template_id", 0) or 0),
            monster_rank=str(getattr(ent, "monster_rank", "") or ""),
            monster_phase=int(getattr(ent, "monster_phase", 1) or 1),
            max_phase=int(getattr(ent, "max_phase", 1) or 1),
            avatar_base_type=str(getattr(ent, "avatar_base_type", "") or getattr(ent, "path", "") or ""),
            base_def=float(getattr(ent, "base_def", 600.0)),
            base_white_hp=float(getattr(ent, "base_white_hp", 0.0)),
            base_white_speed=float(getattr(ent, "base_white_speed", 0.0)),
            base_white_def=float(getattr(ent, "base_white_def", 0.0)),
            base_outgoing_healing=float(getattr(ent, "base_outgoing_healing", 0.0)),
            base_effect_res=float(getattr(ent, "base_effect_res", 0.10)),
            base_effect_hit_rate=float(getattr(ent, "base_effect_hit_rate", 0.0)),
            base_break_effect=float(getattr(ent, "base_break_effect", 0.0)),
            base_err=float(getattr(ent, "base_err", 1.0)),
            base_dmg_boost=float(getattr(ent, "base_dmg_boost", 0.0)),
            base_elem_dmg_boost=float(getattr(ent, "base_elem_dmg_boost", 0.0)),
            base_elation=float(getattr(ent, "base_elation", 0.0)),
            toughness_dmg_reduction=float(getattr(ent, "toughness_dmg_reduction", 0.10)),
            is_boss=bool(getattr(ent, "is_boss", False)),
            is_countdown=bool(getattr(ent, "is_countdown", False)),
            is_battle_event=bool(getattr(ent, "is_battle_event", False)),
            is_unselectable=bool(getattr(ent, "is_unselectable", False)),
            is_memosprite=bool(getattr(ent, "is_memosprite", False)),
            master_name=getattr(ent, "master_name", None),
            damage_res=dres or None,
        )
        stats.entities_exported += 1

        # 3. Export entity dynamics & unlocked rank hashes
        dyns = _collect_entity_dynamics(rt, name, spec)
        if dyns:
            rsim.set_entity_dynamics(name, dyns)
            stats.dynamic_entries_loaded += len(dyns)

        ranks = _collect_rank_hashes(spec)
        if ranks:
            rsim.set_rank_activated(name, ranks)
            stats.rank_hashes_loaded += len(ranks)

    # 4. Export __LEVEL__ dynamics & stage metadata
    if rt is not None:
        lvl_dyns = _collect_entity_dynamics(rt, "__LEVEL__", None)
        if lvl_dyns:
            rsim.set_entity_dynamics("__LEVEL__", lvl_dyns)
            stats.dynamic_entries_loaded += len(lvl_dyns)

        stage_type = str(getattr(py_sim, "stage_type", "") or "")
        elation_pts = float(getattr(rt, "elation_points", 0.0) or 0.0)
        inv_info = getattr(py_sim, "_stage_invasion_info", None)
        inv_params: List[float] = []
        if isinstance(inv_info, Mapping):
            raw_p = inv_info.get("params") or ()
            inv_params = [float(x) for x in raw_p]
        rsim.set_stage_meta(
            stage_type=stage_type,
            elation_points=elation_pts,
            invasion_params=inv_params,
        )

    return rsim, stats


def build_v2_case_pair(
    log_filename: str,
    *,
    root_dir: Optional[str] = None,
    crit_mode: str = "always",
) -> Tuple[Any, hsr_kernel.TurnSimulator, BridgeExportStats, Any]:
    """Build a matched `(py_sim, rust_sim, export_stats, meta)` pair for any V2 golden log."""
    from simulator.db.character_db import CharacterDB
    from simulator.vm.factory import build_vm_team
    from simulator.vm.loader import GameDataLoader
    from simulator.vm.reconcile.golden_cases import get_golden_case
    from simulator.vm.reconcile.metadata import extract_log_metadata
    from simulator.vm.reconcile.runner import build_stage_for_id

    if root_dir is None:
        root_dir = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
    log_path = os.path.join(root_dir, "battle_logs", log_filename)
    db = CharacterDB().load(os.path.join(root_dir, "data", "character_db_export.json"))
    loader = GameDataLoader()
    case = get_golden_case(log_filename)
    meta = extract_log_metadata(log_path, db=db)

    v2_pb = {
        int(pb["uid"]): pb
        for pb in (getattr(meta, "v2_pre_battle_team", ()) or ())
        if isinstance(pb, Mapping) and int(pb.get("uid") or 0) > 0
    }
    team = build_vm_team(
        [int(u) for u in meta.team_uids],
        db=db,
        loader=loader,
        loadouts=case.loadouts,
        enhanced_avatars=meta.enhanced_avatars,
        pre_battle_panels=v2_pb or None,
        display_names=getattr(meta, "v2_avatar_names", None) or None,
    )
    py_sim, _director, _mode = build_stage_for_id(
        meta.stage_id,
        team,
        technique_users=list(getattr(meta, "technique_users_from_log", ()) or ()),
        extra_maze_buff_ids=tuple(getattr(meta, "auto_extra_maze_buff_ids", ()) or ()),
        entry_element=meta.entry_element,
        entry_toughness=meta.entry_toughness,
        team_leader=meta.team_leader_name,
        initial_energies=meta.v2_pre_tech_initial_energies or None,
    )
    rust_sim, export_stats = export_sim_to_rust(py_sim, crit_mode=crit_mode, auto_ult=False)
    return py_sim, rust_sim, export_stats, meta


def verify_base_stat_parity(py_sim: Any, rust_sim: hsr_kernel.TurnSimulator) -> Dict[str, Any]:
    """Compare raw base/panel stats across all exported entities between Python and Rust."""
    mismatches: List[str] = []
    checked = 0
    stat_pairs = [
        ("SPEED", "base_speed"),
        ("ATK_BASE", "base_atk"),
        ("DEF", "base_def"),
        ("MAX_HP_PERCENT", "base_max_hp"),
        ("CRIT_RATE", "base_crit_rate"),
        ("CRIT_DMG", "base_crit_dmg"),
        ("BREAK_EFFECT", "base_break_effect"),
        ("ERR", "base_err"),
        ("ELATION", "base_elation"),
    ]
    for ent in getattr(py_sim, "entities", ()):
        for st_name, py_attr in stat_pairs:
            py_val = float(getattr(ent, py_attr, 0.0))
            rs_val = float(rust_sim.entity_stat(ent.name, st_name))
            checked += 1
            if abs(py_val - rs_val) > 1e-6 * max(1.0, abs(py_val)):
                mismatches.append(f"{ent.name}.{st_name}: py={py_val} vs rs={rs_val}")
    return {"checked": checked, "mismatches": mismatches}
