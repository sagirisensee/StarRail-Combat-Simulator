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
    modifiers_synced: int = 0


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


def _collect_rank_hashes(spec: Any, loader: Any = None) -> List[int]:
    """Extract unlocked eidolon / rank trigger hashes as `List[int]`."""
    if spec is None:
        return []
    raw = getattr(spec, "unlocked_ranks", None) or ()
    out: List[int] = []
    seen: Set[int] = set()
    for item in raw:
        try:
            if isinstance(item, int):
                if item not in seen:
                    seen.add(item)
                    out.append(item)
                if 1 <= item <= 6:
                    if loader is not None and hasattr(loader, "get_rank_trigger_hashes"):
                        for rh in loader.get_rank_trigger_hashes(item) or ():
                            rh_i = int(rh)
                            if rh_i not in seen:
                                seen.add(rh_i)
                                out.append(rh_i)
                    for rname in (f"Rank0{item}", f"Rank{item}"):
                        rh_i = int(hsr_kernel.dotnet_hash(rname))
                        if rh_i not in seen:
                            seen.add(rh_i)
                            out.append(rh_i)
            elif isinstance(item, str) and item:
                rh_i = int(hsr_kernel.dotnet_hash(item))
                if rh_i not in seen:
                    seen.add(rh_i)
                    out.append(rh_i)
        except (TypeError, ValueError):
            continue
    return out


def export_sim_to_rust(
    py_sim: Any,
    *,
    crit_mode: str = "always",
    auto_ult: bool = False,
    sync_modifiers: bool = True,
) -> Tuple[hsr_kernel.TurnSimulator, BridgeExportStats]:
    """Export an initialized Python `TurnSimulator` into a pure-Rust `hsr_kernel.TurnSimulator`."""
    sp_mgr = getattr(py_sim, "sp", None) or getattr(py_sim, "sp_manager", None)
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

    scanned_gtpls: Set[str] = set()
    scanned_gmods: Set[str] = set()
    has_avatar_change: bool = False
    avatar_change_ids: Set[int] = set()

    def _collect_ability_refs(node: Any, out_queue: List[str]) -> None:
        nonlocal has_avatar_change
        if isinstance(node, Mapping):
            nt = node.get("$type", "")
            if nt in (
                "RPG.GameCore.TriggerAbility",
                "RPG.GameCore.TurnInsertAbility",
                "RPG.GameCore.TurnInsertAction",
                "RPG.GameCore.OwnerEntityAddAbility",
                "RPG.GameCore.AddStageAbilityByName",
            ):
                an = node.get("AbilityName")
                aval = an.get("Value") if isinstance(an, Mapping) else an
                if aval and str(aval) not in loaded_abilities:
                    out_queue.append(str(aval))
                for item in node.get("AbilityNameList") or ():
                    iv = item.get("Value") if isinstance(item, Mapping) else item
                    if iv and str(iv) not in loaded_abilities:
                        out_queue.append(str(iv))
            elif nt == "RPG.GameCore.TriggerParallelAbility":
                for p_ent in node.get("ParallelAbilityList") or ():
                    if isinstance(p_ent, Mapping):
                        an = p_ent.get("AbilityName")
                        aval = an.get("Value") if isinstance(an, Mapping) else an
                        if aval and str(aval) not in loaded_abilities:
                            out_queue.append(str(aval))
            elif nt == "RPG.GameCore.IncludeTaskListTemplate" and loader is not None:
                tn = node.get("Name")
                tval = str(tn.get("Value") if isinstance(tn, Mapping) else (tn or ""))
                if tval and tval not in scanned_gtpls:
                    scanned_gtpls.add(tval)
                    gtpl = (getattr(loader, "_global_tpl_by_name", None) or {}).get(tval)
                    if gtpl is not None:
                        _collect_ability_refs(gtpl, out_queue)
            elif nt == "RPG.GameCore.AddModifier" and loader is not None:
                mn = node.get("ModifierName")
                mval = str(mn.get("Value") if isinstance(mn, Mapping) else (mn or ""))
                if mval and mval not in scanned_gmods:
                    scanned_gmods.add(mval)
                    gmod = (getattr(loader, "_global_mod_by_name", None) or {}).get(mval)
                    if gmod is not None:
                        _collect_ability_refs(gmod, out_queue)
            elif nt == "RPG.GameCore.AttachAvatarChange":
                has_avatar_change = True
                nid = node.get("NewAvatarID")
                if isinstance(nid, Mapping) and "FixedValue" in nid:
                    fv = nid["FixedValue"]
                    if isinstance(fv, Mapping):
                        fv = fv.get("Value", 0)
                    try:
                        iv = int(round(float(fv)))
                        if iv > 0:
                            avatar_change_ids.add(iv)
                    except (TypeError, ValueError):
                        pass
                elif isinstance(nid, (int, float)) and int(nid) > 0:
                    avatar_change_ids.add(int(nid))
            for v in node.values():
                _collect_ability_refs(v, out_queue)
        elif isinstance(node, list):
            for item in node:
                _collect_ability_refs(item, out_queue)

    def _load_ability_recursive(start_name: str) -> None:
        if not start_name or start_name in loaded_abilities or loader is None:
            return
        queue: List[str] = [start_name]
        while queue:
            ab_name = queue.pop(0)
            if not ab_name or ab_name in loaded_abilities:
                continue
            ab_obj = loader.get_ability(ab_name)
            if not isinstance(ab_obj, Mapping):
                continue
            rsim.load_ability_json(ab_name, json.dumps(ab_obj, ensure_ascii=False))
            loaded_abilities.add(ab_name)
            stats.abilities_loaded += 1
            _collect_ability_refs(ab_obj, queue)

    def _load_ability_dict(ab_map: Mapping[str, Any]) -> None:
        extra_refs: List[str] = []
        for ab_name, ab_obj in ab_map.items():
            if not ab_name or ab_name in loaded_abilities or not isinstance(ab_obj, Mapping):
                continue
            rsim.load_ability_json(ab_name, json.dumps(ab_obj, ensure_ascii=False))
            loaded_abilities.add(ab_name)
            stats.abilities_loaded += 1
            _collect_ability_refs(ab_obj, extra_refs)
        for ref_ab in extra_refs:
            _load_ability_recursive(ref_ab)

    def _ab_has_damage(ab_name: str, seen: Set[str]) -> bool:
        if not ab_name or ab_name in seen or loader is None:
            return False
        seen.add(ab_name)
        ab_doc = loader.get_ability(ab_name)
        if not isinstance(ab_doc, Mapping):
            return False
        txt = json.dumps(ab_doc, ensure_ascii=False)
        if "RPG.GameCore.DamageByAttackProperty" in txt:
            return True
        refs: List[str] = []
        def _find_tr(node: Any) -> None:
            if isinstance(node, Mapping):
                if node.get("$type") == "RPG.GameCore.TriggerAbility":
                    an = node.get("AbilityName")
                    aval = an.get("Value") if isinstance(an, Mapping) else an
                    if aval and "Camera" not in str(aval):
                        refs.append(str(aval))
                for v in node.values():
                    _find_tr(v)
            elif isinstance(node, list):
                for it in node:
                    _find_tr(it)
        _find_tr(ab_doc.get("OnStart", []))
        return any(_ab_has_damage(r, seen) for r in refs)

    def _serialize_enemy_ai_spec(ai_spec: Any, char_cfg: Mapping[str, Any], has_one_more: bool) -> str:
        entry_by_key: Dict[str, str] = {}
        skill_tinfo_by_key: Dict[str, str] = {}
        for sk_cfg in char_cfg.get("SkillList") or ():
            if isinstance(sk_cfg, Mapping) and sk_cfg.get("Name"):
                sk_n = str(sk_cfg["Name"])
                if sk_cfg.get("EntryAbility"):
                    entry_by_key[sk_n] = str(sk_cfg["EntryAbility"])
                st_t = str(((sk_cfg.get("TargetInfo") or {}).get("TargetType")) or "")
                if st_t:
                    skill_tinfo_by_key[sk_n] = st_t
        skills_out: Dict[str, Any] = {}
        for sk_key, sk in (getattr(ai_spec, "skills_by_key", None) or {}).items():
            entry_ab = entry_by_key.get(str(sk_key), "")
            if entry_ab:
                _load_ability_recursive(entry_ab)
            tinfo = ""
            if entry_ab and loader is not None:
                ab_doc = loader.get_ability(entry_ab)
                if isinstance(ab_doc, Mapping):
                    tinfo = str((ab_doc.get("TargetInfo") or {}).get("TargetType", ""))
            sk_tinfo = str(getattr(sk, "target_type", None) or "")
            if tinfo in ("SkillTargetEntityList", "") and sk_tinfo:
                tinfo = sk_tinfo
            has_dmg = _ab_has_damage(entry_ab, set()) if entry_ab else (getattr(sk, "damage_type", None) is not None)
            skills_out[str(sk_key)] = {
                "trigger_key": str(sk_key),
                "skill_id": int(getattr(sk, "skill_id", 0) or 0),
                "entry_ability": entry_ab,
                "delay_ratio": float(getattr(sk, "delay_ratio", 1.0) or 1.0),
                "target_type": tinfo,
                "skill_target_type": skill_tinfo_by_key.get(str(sk_key), ""),
                "is_passive": bool(getattr(sk, "is_passive", False)),
                "has_damage": bool(has_dmg),
                "sp_hit_base": float(getattr(sk, "sp_hit_base", 0.0) or 0.0),
            }
        decs_out: List[Dict[str, Any]] = []
        for dec in getattr(ai_spec, "decisions", ()) or ():
            u_axes = [
                {
                    "skill_name": str(ax[0]),
                    "initial_cd": int(ax[1]),
                    "cd": int(ax[2]),
                    "check_score": float(ax[3]),
                }
                for ax in (getattr(dec, "usability_axes", ()) or ())
            ]
            decs_out.append({
                "decision_name": str(getattr(dec, "decision_name", "") or ""),
                "phase_condition": getattr(dec, "phase_condition", None),
                "phase_compare_type": str(getattr(dec, "phase_compare_type", "Equal") or "Equal"),
                "ai_flag_condition": getattr(dec, "ai_flag_condition", None),
                "next_ai_flag": getattr(dec, "next_ai_flag", None),
                "use_skills": [str(s) for s in (getattr(dec, "use_skills", ()) or ())],
                "condition_predicates": list(getattr(dec, "condition_predicates", ()) or ()),
                "root_task": dict(getattr(dec, "root_task", None) or {}),
                "success_score": float(getattr(dec, "success_score", 1.0) or 1.0),
                "usability_axes": u_axes,
            })
        payload = {
            "initial_ai_flag": int(getattr(ai_spec, "initial_ai_flag", 1) or 1),
            "has_one_more": bool(has_one_more),
            "decisions": decs_out,
            "skills_by_key": skills_out,
            "override_ai_skill_sequence": [int(x) for x in (getattr(ai_spec, "override_ai_skill_sequence", ()) or ())],
        }
        return json.dumps(payload, ensure_ascii=False)

    def _extract_blueprint_phase_fields(
        bp: Any,
    ) -> Tuple[int, Optional[List[float]], Optional[List[float]], float]:
        phase_hps = [float(x) for x in (getattr(bp, "phase_max_hps", None) or ())]
        phase_toughnesses = [float(x) for x in (getattr(bp, "phase_max_toughnesses", None) or ())]
        hp_val = float(phase_hps[0]) if phase_hps else float(getattr(bp, "base_hp", 10000.0))
        return max(1, len(phase_hps)), (phase_hps or None), (phase_toughnesses or None), hp_val

    def _collect_monster_blueprint_extras(
        bp: Any,
        stage_loader: Any,
    ) -> Tuple[Mapping[str, Any], List[str], Dict[int, float]]:
        char_cfg: Mapping[str, Any] = {}
        if stage_loader is not None:
            tpl_id = int(getattr(bp, "monster_template_id", 0) or 0)
            trow = stage_loader.monster_templates.get(tpl_id, {})
            jpath = stage_loader.resolve_monster_json_config_path(trow) or str(
                getattr(bp, "json_config_path", "") or ""
            )
            if jpath:
                char_cfg = stage_loader._load_char_config(jpath) or {}
        passive_starts: List[str] = []
        for ab in getattr(bp, "ability_list", ()) or ():
            if ab:
                _load_ability_recursive(str(ab))
        for ab in char_cfg.get("AbilityList") or ():
            if ab:
                _load_ability_recursive(str(ab))
        for sk_cfg in char_cfg.get("SkillList") or ():
            if not isinstance(sk_cfg, Mapping):
                continue
            entry = str(sk_cfg.get("EntryAbility") or "")
            if entry:
                _load_ability_recursive(entry)
                stype = str(sk_cfg.get("SkillType") or "")
                utype = str(sk_cfg.get("UseType") or "")
                sname = str(sk_cfg.get("Name") or "")
                if stype == "Passive" or utype == "Passive" or sname.startswith("PassiveSkill"):
                    if entry not in passive_starts:
                        passive_starts.append(entry)
        for sb in char_cfg.get("SkillAbilityList") or ():
            if isinstance(sb, Mapping):
                for ab in sb.get("AbilityList") or ():
                    if ab:
                        _load_ability_recursive(str(ab))
        _load_ability_recursive("Monster_Common_PassiveSkill_StanceBreak_Action")

        init_dyns: Dict[int, float] = {}
        custom_vals = char_cfg.get("CustomValues") or {}
        if isinstance(custom_vals, Mapping):
            for ck, cv in custom_vals.items():
                if ck == "AIFlag" or not isinstance(cv, (int, float)):
                    continue
                init_dyns[int(hsr_kernel.dotnet_hash(str(ck)))] = float(cv)
        floats = (char_cfg.get("DynamicValues") or {}).get("Floats") or {}
        if isinstance(floats, Mapping):
            _bp_max_phase = max(
                int(getattr(bp, "max_phase", 1) or 1),
                len(getattr(bp, "phase_max_hps", None) or ()),
            )
            if _bp_max_phase > 1:
                for pf in ("ChangePhase", "InsertCheck", "PhaseInsertCheck", "ChangePhaseCheck"):
                    h_pf = int(hsr_kernel.dotnet_hash(pf))
                    if str(h_pf) in floats and pf not in custom_vals:
                        init_dyns.setdefault(h_pf, 1.0)
            sk_map = getattr(bp, "skills_by_key", None) or {}
            for h_str, entry in floats.items():
                if not isinstance(entry, Mapping):
                    continue
                ri = entry.get("ReadInfo") or {}
                if ri.get("Type") != "SkillParam":
                    continue
                tkey = str(ri.get("TriggerKey", ""))
                idx = int(ri.get("Index", 0))
                sk_spec = sk_map.get(tkey)
                eff = getattr(sk_spec, "effective_params", None) or ()
                if 0 <= idx < len(eff):
                    init_dyns[int(h_str)] = float(eff[idx])
        return char_cfg, passive_starts, init_dyns

    loaded_gmod_docs: Dict[str, Mapping[str, Any]] = {}

    def _load_gmod_dict(gm_map: Mapping[str, Any]) -> None:
        for m_name, m_obj in gm_map.items():
            if not m_name or m_name in loaded_gmods or not isinstance(m_obj, Mapping):
                continue
            rsim.load_global_modifier_json(m_name, json.dumps(m_obj, ensure_ascii=False))
            loaded_gmods.add(m_name)
            loaded_gmod_docs[m_name] = m_obj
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

    # Also export global templates/modifiers/target_aliases cached on GameDataLoader
    if loader is not None:
        if hasattr(loader, "ensure_ability_index"):
            loader.ensure_ability_index()
        _load_gmod_dict(getattr(loader, "_global_mod_by_name", None) or {})
        _load_gtpl_dict(getattr(loader, "_global_tpl_by_name", None) or {})
        gtas = getattr(loader, "_global_target_aliases", None) or getattr(loader, "_global_target_alias_by_name", None) or {}
        for a_name, a_obj in gtas.items():
            if a_name and isinstance(a_obj, Mapping):
                rsim.load_global_target_alias_json(a_name, json.dumps(a_obj, ensure_ascii=False))

    # Export all abilities referenced by active VMModifierInstances (lightcones, relics, stage/enemy passives)
    me = getattr(rt, "modifier_engine", None) if rt is not None else None
    if me is not None and loader is not None:
        mod_extra_refs: List[str] = []
        for m in getattr(me, "by_uid", {}).values():
            if getattr(m, "_destroyed", False):
                continue
            ab_name = str(getattr(m, "ability_name", "") or "")
            if ab_name:
                _load_ability_recursive(ab_name)
            mdef = getattr(m, "modifier_def", None) or loaded_gmod_docs.get(str(getattr(m, "name", "") or ""))
            if isinstance(mdef, Mapping):
                _collect_ability_refs(mdef, mod_extra_refs)
        for ref_ab in mod_extra_refs:
            _load_ability_recursive(ref_ab)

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

        basic_sp_delta = 1
        skill_sp_delta = -1
        sp_bases_by_key: Dict[str, float] = {}
        sp_needs_by_key: Dict[str, float] = {}
        if not ent.is_enemy and not getattr(ent, "is_memosprite", False) and loader is not None:
            av_id = getattr(ent, "avatar_id", None)
            if av_id is not None:
                if hasattr(loader, "_ensure_avatars"):
                    loader._ensure_avatars()
                if hasattr(loader, "_ensure_avatar_skills"):
                    loader._ensure_avatar_skills()
                av_row = getattr(loader, "_avatars", {}).get(int(av_id))
                av_skills = getattr(loader, "_avatar_skills", {})
                if isinstance(av_row, Mapping):
                    for sid in av_row.get("SkillList") or ():
                        sk_row = av_skills.get((int(sid), 1))
                        if not isinstance(sk_row, Mapping):
                            continue
                        sk_key = sk_row.get("SkillTriggerKey")
                        if sk_key:
                            sp_base_raw = sk_row.get("SPBase")
                            if isinstance(sp_base_raw, Mapping) and "Value" in sp_base_raw:
                                try:
                                    sp_bases_by_key[str(sk_key)] = float(sp_base_raw["Value"])
                                except (TypeError, ValueError):
                                    pass
                            sp_need_raw = sk_row.get("SPNeed")
                            if isinstance(sp_need_raw, Mapping) and "Value" in sp_need_raw:
                                try:
                                    sp_needs_by_key[str(sk_key)] = float(sp_need_raw["Value"])
                                except (TypeError, ValueError):
                                    pass
                        if sk_key not in ("Skill01", "Skill02"):
                            continue
                        bp_need = sk_row.get("BPNeed")
                        bp_add = sk_row.get("BPAdd")
                        if isinstance(bp_need, Mapping) and float(bp_need.get("Value", 0.0)) > 0:
                            sp_cost = int(round(float(bp_need["Value"])))
                        elif isinstance(bp_add, Mapping) and float(bp_add.get("Value", 0.0)) > 0:
                            sp_cost = -int(round(float(bp_add["Value"])))
                        elif isinstance(bp_need, Mapping) and float(bp_need.get("Value", 0.0)) < 0 and not sk_row.get("HideInUI", False):
                            sp_cost = int(round(float(bp_need["Value"])))
                        else:
                            sp_cost = 0
                        if sk_key == "Skill01":
                            basic_sp_delta = -sp_cost
                        elif sk_key == "Skill02":
                            skill_sp_delta = -sp_cost
        elif getattr(ent, "is_memosprite", False) and loader is not None:
            sv_id = getattr(spec, "unit_id", None) if spec is not None else None
            if sv_id is not None:
                if hasattr(loader, "_ensure_servants"):
                    loader._ensure_servants()
                if hasattr(loader, "_ensure_servant_skills"):
                    loader._ensure_servant_skills()
                sv_row = getattr(loader, "_servants", {}).get(int(sv_id))
                sv_skills = getattr(loader, "_servant_skills", {})
                if isinstance(sv_row, Mapping):
                    for sid in sv_row.get("SkillIDList") or ():
                        sk_row = sv_skills.get((int(sid), 1))
                        if not isinstance(sk_row, Mapping):
                            continue
                        sk_key = sk_row.get("SkillTriggerKey")
                        if sk_key:
                            sp_base_raw = sk_row.get("SPBase")
                            if isinstance(sp_base_raw, Mapping) and "Value" in sp_base_raw:
                                try:
                                    sp_bases_by_key[str(sk_key)] = float(sp_base_raw["Value"])
                                except (TypeError, ValueError):
                                    pass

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
            basic_sp_delta=basic_sp_delta,
            skill_sp_delta=skill_sp_delta,
        )
        spawn_seq = int(getattr(ent, "_spawn_seq", 0) or 0)
        if spawn_seq > 0 and hasattr(rsim, "set_entity_spawn_seq"):
            rsim.set_entity_spawn_seq(name, spawn_seq)
        if sp_bases_by_key and spec is not None:
            _sp_cfg = getattr(spec, "config", None)
            if isinstance(_sp_cfg, Mapping):
                for _sa in _sp_cfg.get("SkillAbilityList") or ():
                    if isinstance(_sa, Mapping):
                        _sk_k = str(_sa.get("Skill") or "")
                        if _sk_k in sp_bases_by_key:
                            _sp_v = sp_bases_by_key[_sk_k]
                            for _ab_n in _sa.get("AbilityList") or ():
                                if _ab_n:
                                    sp_bases_by_key.setdefault(str(_ab_n), _sp_v)
                for _sk in _sp_cfg.get("SkillList") or ():
                    if isinstance(_sk, Mapping):
                        _sk_k = str(_sk.get("Name") or "")
                        _ab_n = str(_sk.get("EntryAbility") or "")
                        if _sk_k in sp_bases_by_key and _ab_n:
                            sp_bases_by_key.setdefault(_ab_n, sp_bases_by_key[_sk_k])
        if sp_bases_by_key:
            rsim.set_skill_sp_bases(name, sp_bases_by_key)
        if sp_needs_by_key and hasattr(rsim, "set_skill_sp_needs"):
            rsim.set_skill_sp_needs(name, sp_needs_by_key)
        if spec is not None:
            cfg = getattr(spec, "config", None)
            if isinstance(cfg, Mapping):
                by_key: Dict[str, str] = {}
                target_infos: Dict[str, str] = {}
                for sk in cfg.get("SkillList") or []:
                    if isinstance(sk, Mapping):
                        sk_name = str(sk.get("Name") or "")
                        sk_entry = str(sk.get("EntryAbility") or "")
                        if sk_name and sk_entry:
                            by_key[sk_name] = sk_entry
                        t_info = sk.get("TargetInfo")
                        if sk_name and isinstance(t_info, Mapping) and t_info:
                            target_infos[sk_name] = json.dumps(t_info)
                if by_key:
                    rsim.set_skill_abilities_by_key(name, by_key)
                if target_infos:
                    rsim.set_skill_target_infos(name, target_infos)
                elation_skills = []
                for sk in cfg.get("SkillList") or []:
                    if isinstance(sk, Mapping) and str(sk.get("SkillType") or "") == "Elation":
                        sk_name = str(sk.get("Name") or "")
                        sk_entry = str(sk.get("EntryAbility") or "")
                        if not sk_entry:
                            continue
                        sk_id = 0
                        sp_base = float(sp_bases_by_key.get(sk_name, 0.0))
                        raw_atk_type = ""
                        if rt is not None and hasattr(rt, "executor"):
                            sk_id, sp_base_res, raw_atk_type = rt.executor._resolve_insert_skill_full_meta(name, sk_entry)
                            if sp_base <= 0.0:
                                sp_base = float(sp_base_res)
                        eff_atk = raw_atk_type or ("Unknown" if getattr(ent, "is_battle_event", False) else "ElationDamage")
                        prio_val = loader.get_elation_skill_priority(sk_id) if (loader is not None and sk_id > 0) else 9999
                        t_type = str((sk.get("TargetInfo") or {}).get("TargetType") or "")
                        has_stat_8_1 = any(
                            isinstance(tg, Mapping) and int(tg.get("EnumIndex", 0) or 0) == 8 and int(tg.get("Value", 0) or 0) == 1
                            for tg in (sk.get("Tags") or ())
                        )
                        elation_skills.append((
                            sk_name,
                            sk_entry,
                            int(sk_id),
                            float(sp_base),
                            eff_atk,
                            int(prio_val),
                            t_type,
                            bool(has_stat_8_1),
                        ))
                if elation_skills:
                    rsim.set_elation_skills(name, elation_skills)
                ordered_skill_list = [
                    (str(sk.get("EntryAbility") or ""), str(sk.get("SkillType") or ""))
                    if isinstance(sk, Mapping)
                    else ("", "")
                    for sk in (cfg.get("SkillList") or [])
                ]
                if ordered_skill_list:
                    rsim.set_skill_list(name, ordered_skill_list)
                hold_turn_keys = [
                    str(sk.get("Name") or "")
                    for sk in (cfg.get("SkillList") or ())
                    if isinstance(sk, Mapping) and "FakeSkillConfig" in sk
                ]
                if hold_turn_keys:
                    rsim.set_hold_turn_skills(name, hold_turn_keys)
                skill_props_map: Dict[str, Dict[str, float]] = {}
                if loader is not None:
                    try:
                        if bool(getattr(spec, "is_servant", False)):
                            loader._ensure_servants()
                            loader._ensure_servant_skills()
                            sv_row = loader._servants.get(spec.unit_id, {}) or {}
                            skill_ids = sv_row.get("SkillIDList", ())
                            skill_map = loader._servant_skills
                        else:
                            loader._ensure_avatar_skills()
                            av_row = loader.get_avatar_config(
                                spec.unit_id, enhanced=getattr(spec, "enhanced", False)
                            )
                            skill_ids = (av_row or {}).get("SkillList", ())
                            skill_map = loader._avatar_skills
                        for sid in skill_ids:
                            if not isinstance(sid, (int, float)):
                                continue
                            row = skill_map.get((int(sid), 1)) or skill_map.get((int(sid), 0))
                            if not isinstance(row, Mapping):
                                continue
                            sk_key = str(row.get("SkillTriggerKey") or "")
                            if not sk_key:
                                continue
                            props: Dict[str, float] = {}
                            for pk, pv in row.items():
                                if isinstance(pv, Mapping):
                                    pv = pv.get("Value")
                                if isinstance(pv, bool) or not isinstance(pv, (int, float)):
                                    continue
                                props[str(pk)] = float(pv)
                            if props:
                                skill_props_map[sk_key] = props
                    except Exception:
                        skill_props_map = {}
                if skill_props_map:
                    rsim.set_skill_props(name, skill_props_map)
                skill_tags_map: Dict[str, List[Tuple[int, int]]] = {}
                for sk in cfg.get("SkillList") or []:
                    if not isinstance(sk, Mapping):
                        continue
                    sk_n = str(sk.get("Name") or sk.get("Skill") or sk.get("SkillTriggerKey") or "")
                    for tg in sk.get("Tags") or ():
                        if isinstance(tg, Mapping):
                            pair = (int(tg.get("EnumIndex", 0) or 0), int(tg.get("Value", 0) or 0))
                            lst = skill_tags_map.setdefault(sk_n, [])
                            if pair not in lst:
                                lst.append(pair)
                dyn_skill_tags = (getattr(rt, "entity_skill_tags", None) or {}).get(name) or {}
                for sk_n, tset in dyn_skill_tags.items():
                    lst = skill_tags_map.setdefault(str(sk_n), [])
                    for pair in tset:
                        p = (int(pair[0]), int(pair[1]))
                        if p not in lst:
                            lst.append(p)
                if skill_tags_map:
                    rsim.set_skill_tags(name, skill_tags_map)

        # Configure extended metadata & full secondary stats
        raw_res = getattr(ent, "damage_res", None) or {}
        dres: Dict[str, float] = {}
        if isinstance(raw_res, Mapping):
            for rk, rv in raw_res.items():
                try:
                    dres[str(rk)] = float(rv)
                except (TypeError, ValueError):
                    continue

        raw_bounds = getattr(ent, "_reinit_property_bounds", None) or {}
        reinit_zero_props: List[str] = []
        if isinstance(raw_bounds, Mapping):
            for bk, bv in raw_bounds.items():
                if (
                    isinstance(bv, (tuple, list))
                    and len(bv) == 2
                    and bv[0] == 0.0
                    and bv[1] == 0.0
                ):
                    reinit_zero_props.append(str(bk))

        avatar_base_type = ""
        damaging_control_skills: List[str] = []
        if (
            loader is not None
            and spec is not None
            and not getattr(spec, "is_servant", False)
            and getattr(spec, "unit_id", 0)
        ):
            av_cfg = loader.get_avatar_config(
                int(spec.unit_id), enhanced=bool(getattr(spec, "enhanced", False))
            )
            if isinstance(av_cfg, Mapping) and av_cfg.get("AvatarBaseType"):
                avatar_base_type = str(av_cfg["AvatarBaseType"])
            if isinstance(av_cfg, Mapping):
                loader._ensure_avatar_skills()
                rev_atk = {
                    "Normal": "ControlSkill01",
                    "BPSkill": "ControlSkill02",
                    "Ultra": "ControlSkill03",
                }
                damaging_effects = {"SingleAttack", "Blast", "AoEAttack", "Bounce"}
                seen_ctrl: set[str] = set()
                for sid in av_cfg.get("SkillList") or ():
                    row = loader._avatar_skills.get((int(sid), 1), {})
                    atk_t = str(
                        row.get("AttackType")
                        or ("Normal" if row.get("SkillTriggerKey") == "Skill01" else "")
                    )
                    ctrl_k = rev_atk.get(atk_t)
                    if ctrl_k and str(row.get("SkillEffect") or "") in damaging_effects:
                        seen_ctrl.add(ctrl_k)
                damaging_control_skills = sorted(seen_ctrl)
        if not avatar_base_type:
            avatar_base_type = str(
                getattr(ent, "avatar_base_type", "") or getattr(ent, "path", "") or ""
            )

        rsim.configure_entity_meta(
            name=name,
            avatar_id=int(getattr(ent, "avatar_id", 0) or 0),
            monster_id=int(getattr(ent, "monster_id", 0) or 0),
            monster_template_id=int(getattr(ent, "monster_template_id", 0) or 0),
            monster_rank=str(getattr(ent, "monster_rank", "") or ""),
            monster_phase=int(getattr(ent, "monster_phase", 1) or 1),
            max_phase=max(
                int(getattr(ent, "max_phase", 1) or 1),
                len(getattr(ent, "phase_max_hps", None) or ()),
            ),
            avatar_base_type=avatar_base_type,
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
            is_stage_controller=bool(getattr(ent, "_is_stage_controller", False)),
            have_action_delay=bool(getattr(ent, "have_action_delay", True)),
            uses_special_sp=bool(getattr(ent, "uses_special_sp", False)),
            master_name=getattr(ent, "master_name", None) or getattr(ent, "summoner_name", None),
            damage_res=dres or None,
            reinit_zero_props=reinit_zero_props or None,
            custom_value_tag_hashes=[int(h) for h in (getattr(ent, "custom_value_tag_hashes", None) or ())] or None,
            damaging_control_skills=damaging_control_skills or None,
            elation_echo_point_max=(
                float(getattr(ent, "_elation_echo_point_max"))
                if getattr(ent, "_elation_echo_point_max", None) is not None
                else None
            ),
            phase_max_hps=(
                [float(x) for x in (getattr(ent, "phase_max_hps", None) or ())]
                or None
            ),
            phase_max_toughnesses=(
                [float(x) for x in (getattr(ent, "phase_max_toughnesses", None) or ())]
                or None
            ),
            stance_count=max(1, int(getattr(ent, "max_stance_count", getattr(ent, "stance_count", 1)) or 1)),
        )
        stats.entities_exported += 1
        if getattr(ent, "is_memosprite", False):
            _is_pc = bool(
                getattr(getattr(ent, "kit", None), "is_player_controlled", False)
                or ((getattr(spec, "config", None) or {}) if spec is not None else {}).get("IsPlayerControlled", False)
            )
            if _is_pc:
                rsim.set_entity_player_controlled(name, True)

        # 3. Export entity dynamics & unlocked rank hashes
        dyns = _collect_entity_dynamics(rt, name, spec)
        if dyns:
            rsim.set_entity_dynamics(name, dyns)
            stats.dynamic_entries_loaded += len(dyns)

        ranks = _collect_rank_hashes(spec, loader=loader)
        if ranks:
            rsim.set_rank_activated(name, ranks)
            stats.rank_hashes_loaded += len(ranks)

        if spec is not None and hasattr(rsim, "set_non_negative_dynamics"):
            c_floats = ((getattr(spec, "config", None) or {}).get("DynamicValues") or {}).get("Floats") or {}
            non_neg = [
                int(h_str)
                for h_str, f_def in c_floats.items()
                if isinstance(f_def, Mapping) and (f_def.get("ReadInfo") or {}).get("Type") == "None"
            ]
            if non_neg:
                rsim.set_non_negative_dynamics(name, non_neg)

    # 4. Export __LEVEL__ dynamics, equip_dynamics, control_skill_mapping & stage metadata
    if rt is not None:
        appended_ids = sorted(
            int(aid) for aid in (getattr(rt, "appended_global_avatar_ids", None) or ()) if int(aid) > 0
        )
        if appended_ids and hasattr(rsim, "set_appended_global_avatar_ids"):
            rsim.set_appended_global_avatar_ids(appended_ids)
            if loader is not None and hasattr(rsim, "set_appended_global_avatar_props"):
                try:
                    promo_rows = loader._read_excel("AvatarPromotionConfig.json") or ()
                    best_by_aid: Dict[int, Tuple[int, Mapping[str, Any]]] = {}
                    aid_set = set(appended_ids)
                    for row in promo_rows:
                        if not isinstance(row, Mapping):
                            continue
                        aid = int(row.get("AvatarID") or 0)
                        if aid not in aid_set:
                            continue
                        promo = int(row.get("Promotion") or 0)
                        prev = best_by_aid.get(aid)
                        if prev is None or promo > prev[0]:
                            best_by_aid[aid] = (promo, row)
                    def _pnum(v: Any) -> float:
                        if isinstance(v, Mapping):
                            return float(v.get("Value", 0.0) or 0.0)
                        return float(v or 0.0)
                    appended_props: Dict[int, Dict[str, float]] = {}
                    for aid, (_, brow) in best_by_aid.items():
                        lv_steps = max(0, int(brow.get("MaxLevel") or 80) - 1)
                        appended_props[aid] = {
                            "BaseSpeed": _pnum(brow.get("SpeedBase")),
                            "BaseHP": _pnum(brow.get("HPBase")) + _pnum(brow.get("HPAdd")) * lv_steps,
                            "BaseAttack": _pnum(brow.get("AttackBase")) + _pnum(brow.get("AttackAdd")) * lv_steps,
                            "BaseDefence": _pnum(brow.get("DefenceBase")) + _pnum(brow.get("DefenceAdd")) * lv_steps,
                        }
                    if appended_props:
                        rsim.set_appended_global_avatar_props(appended_props)
                except Exception:
                    pass
        lvl_dyns = _collect_entity_dynamics(rt, "__LEVEL__", None)
        if lvl_dyns:
            rsim.set_entity_dynamics("__LEVEL__", lvl_dyns)
            stats.dynamic_entries_loaded += len(lvl_dyns)
        for (eq_ent, eq_ab), eq_map in (getattr(rt, "equip_dynamics", None) or {}).items():
            if isinstance(eq_map, Mapping):
                parsed_eq: Dict[int, float] = {}
                for ek, ev in eq_map.items():
                    try:
                        eki = int(ek) if isinstance(ek, int) else hsr_kernel.dotnet_hash(str(ek))
                        parsed_eq[eki] = float(ev)
                    except (TypeError, ValueError):
                        continue
                if parsed_eq:
                    rsim.set_equip_dynamics(str(eq_ent), str(eq_ab), parsed_eq)
                    stats.dynamic_entries_loaded += len(parsed_eq)
        _BUILTIN_STANCE_HASHES = (1659254037, 1182064154, -1315627076)
        for sp_ent, sp in entity_specs.items():
            stance_lists = getattr(sp, "ability_stance_lists", None) or {}
            for ab_nm, ssl in stance_lists.items():
                stance_map: Dict[int, float] = {}
                for idx_h, h_val in enumerate(_BUILTIN_STANCE_HASHES):
                    if idx_h < len(ssl) and float(ssl[idx_h]) > 0.0:
                        stance_map[h_val] = float(ssl[idx_h])
                if stance_map:
                    rsim.set_equip_dynamics(str(sp_ent), str(ab_nm), stance_map)
                    stats.dynamic_entries_loaded += len(stance_map)
        for ck, cv in (getattr(rt, "control_skill_mapping", None) or {}).items():
            if isinstance(ck, tuple) and len(ck) == 2 and cv:
                rsim.set_control_skill_mapping(str(ck[0]), str(ck[1]), str(cv))

        _dir_inv = getattr(py_sim, "_stage_director", None)
        _runner_meta = getattr(_dir_inv, "runner", None) if _dir_inv is not None else getattr(py_sim, "_stage_runner", None)
        _built_meta = getattr(_runner_meta, "built_stage", None) if _runner_meta is not None else None
        _src_spec_meta = getattr(_built_meta, "source_spec", None) if _built_meta is not None else None
        stage_type = str(
            getattr(py_sim, "stage_type", "")
            or getattr(_built_meta, "stage_type", "")
            or ""
        )
        stage_id = int(
            getattr(_built_meta, "stage_id", 0)
            or getattr(_src_spec_meta, "stage_id", 0)
            or getattr(py_sim, "stage_id", 0)
            or 0
        )
        elation_pts = float(getattr(rt, "elation_points", 0.0) or 0.0)
        inv_info = (
            getattr(_dir_inv, "_stage_invasion_info", None)
            if _dir_inv is not None
            else None
        ) or getattr(py_sim, "_stage_invasion_info", None)
        inv_params: List[float] = []
        inv_rules: Dict[int, List[bool]] = {}
        if isinstance(inv_info, Mapping):
            raw_p = inv_info.get("monster_params") or inv_info.get("params") or ()
            inv_params = [float(x) for x in raw_p]
            raw_r = inv_info.get("monster_rules") or {}
            if isinstance(raw_r, Mapping):
                for rk, rv in raw_r.items():
                    try:
                        inv_rules[int(rk)] = [bool(x) for x in (rv or ())]
                    except (TypeError, ValueError):
                        pass
        rsim.set_stage_meta(
            stage_type=stage_type,
            elation_points=elation_pts,
            invasion_params=inv_params,
            stage_id=stage_id,
        )
        raw_counts = getattr(py_sim, "_invasion_spawn_counts", None) or {}
        inv_counts = (
            {int(k): int(v) for k, v in raw_counts.items()}
            if isinstance(raw_counts, Mapping)
            else {}
        )
        raw_decided = getattr(py_sim, "_invasion_entity_decided", None) or {}
        inv_decided = (
            {str(k): bool(v) for k, v in raw_decided.items()}
            if isinstance(raw_decided, Mapping)
            else {}
        )
        if inv_rules or inv_counts or inv_decided:
            rsim.set_invasion_state(
                monster_rules=inv_rules or None,
                spawn_counts=inv_counts or None,
                decided=inv_decided or None,
            )

    # 4b. Export enemy AI specs (initial enemies) & stage wave summon blueprints
    director = getattr(py_sim, "_stage_director", None)
    runner = getattr(director, "runner", None) if director is not None else None
    factory = getattr(runner, "factory", None) if runner is not None else None
    stage_loader = getattr(factory, "stage_loader", None) if factory is not None else None
    ai_loader = getattr(factory, "ai_loader", None) if factory is not None else None
    if ai_loader is None and stage_loader is not None:
        from simulator.vm.stage_ai import StageAILoader
        ai_loader = StageAILoader(stage_loader=stage_loader)

    for ent in getattr(py_sim, "entities", ()):
        if not getattr(ent, "is_enemy", False):
            continue
        kit = getattr(ent, "kit", None)
        ai_spec = getattr(kit, "ai_spec", None) if kit is not None else None
        if ai_spec is None or runner is None:
            continue
        try:
            mrs = runner.get_enemy_state(str(ent.name))
        except Exception:
            continue
        char_cfg, _pstarts, init_dyns = _collect_monster_blueprint_extras(mrs.blueprint, stage_loader)
        existing_dyns = _collect_entity_dynamics(rt, str(ent.name), entity_specs.get(str(ent.name)))
        missing_dyns = {k: v for k, v in init_dyns.items() if k not in existing_dyns}
        if missing_dyns:
            rsim.set_entity_dynamics(str(ent.name), missing_dyns)
            stats.dynamic_entries_loaded += len(missing_dyns)
        ai_json = _serialize_enemy_ai_spec(
            ai_spec,
            char_cfg,
            bool(getattr(kit, "has_one_more", False)),
        )
        rsim.set_enemy_ai_json(str(ent.name), ai_json)

    built_stage = getattr(runner, "built_stage", None) if runner is not None else None
    if built_stage is not None:
        waves = getattr(built_stage, "waves", ()) or ()
        src_waves = getattr(getattr(built_stage, "source_spec", None), "waves", ()) or ()
        wave_idx = int(getattr(getattr(runner, "state", None), "wave_index", 0) or 0)
        if 0 <= wave_idx < len(waves):
            s_bps = getattr(waves[wave_idx], "summon_blueprints", None) or {}
            src_summons = (
                getattr(src_waves[wave_idx], "summon_monsters", None) or {}
                if 0 <= wave_idx < len(src_waves)
                else {}
            )
            for mid, bp in s_bps.items():
                ab_list = [str(a) for a in (getattr(bp, "ability_list", None) or ())]
                char_cfg, passive_starts, init_dyns = _collect_monster_blueprint_extras(bp, stage_loader)
                src_sm = src_summons.get(mid) or src_summons.get(int(getattr(bp, "monster_id", mid)))
                if src_sm is not None:
                    for ck, cv in (getattr(src_sm, "custom_values", None) or {}).items():
                        if ck == "AIFlag" or not isinstance(cv, (int, float)):
                            continue
                        ki = int(ck) if isinstance(ck, int) else int(hsr_kernel.dotnet_hash(str(ck)))
                        init_dyns[ki] = float(cv)
                bp_tag_hashes = [
                    int(hsr_kernel.dotnet_hash(str(t)))
                    for t in (getattr(bp, "custom_value_tags", None) or ())
                    if t
                ]
                ai_json_bp: Optional[str] = None
                bp_ai_spec = getattr(bp, "ai_spec", None)
                if bp_ai_spec is None and ai_loader is not None and stage_loader is not None:
                    try:
                        c_spec = stage_loader.compile_monster(
                            int(getattr(bp, "monster_id", mid)),
                            int(getattr(bp, "level", 80)),
                        )
                        bp_ai_spec = ai_loader.compile_monster_ai(c_spec)
                    except Exception:
                        bp_ai_spec = None
                if bp_ai_spec is not None:
                    bp_rank = str(getattr(bp, "rank", "") or "")
                    has_om = False
                    if bp_rank in ("Elite", "LittleBoss", "Boss", "BigBoss"):
                        q_om: List[str] = [str(a) for a in ab_list if a]
                        for a in char_cfg.get("AbilityList") or ():
                            if a:
                                q_om.append(str(a))
                        for sk_c in char_cfg.get("SkillList") or ():
                            if isinstance(sk_c, Mapping) and sk_c.get("EntryAbility"):
                                q_om.append(str(sk_c["EntryAbility"]))
                        for sb_c in char_cfg.get("SkillAbilityList") or ():
                            if isinstance(sb_c, Mapping):
                                for a in sb_c.get("AbilityList") or ():
                                    if a:
                                        q_om.append(str(a))
                        seen_om: Set[str] = set()
                        resolved_om = False
                        found_om = False
                        def _scan_om(node: Any) -> bool:
                            if node == "OneMorePerTurn":
                                return True
                            if isinstance(node, Mapping):
                                nt = node.get("$type", "")
                                if nt == "RPG.GameCore.TriggerAbility":
                                    an = node.get("AbilityName")
                                    av = an.get("Value") if isinstance(an, Mapping) else an
                                    if av and str(av) not in seen_om:
                                        q_om.append(str(av))
                                elif nt == "RPG.GameCore.TriggerParallelAbility":
                                    for pe in node.get("ParallelAbilityList") or ():
                                        if isinstance(pe, Mapping):
                                            an = pe.get("AbilityName")
                                            av = an.get("Value") if isinstance(an, Mapping) else an
                                            if av and str(av) not in seen_om:
                                                q_om.append(str(av))
                                return any(_scan_om(v) for v in node.values())
                            if isinstance(node, list):
                                return any(_scan_om(it) for it in node)
                            return False
                        while q_om and loader is not None:
                            ab_n = q_om.pop(0)
                            if not ab_n or ab_n in seen_om:
                                continue
                            seen_om.add(ab_n)
                            ab_d = loader.get_ability(ab_n)
                            if not ab_d:
                                continue
                            resolved_om = True
                            if _scan_om(ab_d):
                                found_om = True
                                break
                        has_om = found_om if resolved_om else (bp_rank in ("Elite", "Boss", "BigBoss"))
                    ai_json_bp = _serialize_enemy_ai_spec(bp_ai_spec, char_cfg, has_om)
                max_ph, phase_hps_opt, phase_ts_opt, hp_val = _extract_blueprint_phase_fields(bp)
                dres_bp = {
                    str(k): float(v)
                    for k, v in (getattr(bp, "damage_res", None) or {}).items()
                }
                rsim.register_summon_blueprint(
                    monster_id=int(getattr(bp, "monster_id", mid)),
                    monster_template_id=int(getattr(bp, "monster_template_id", 0)),
                    name=str(getattr(bp, "name", f"Monster_{mid}")),
                    rank=str(getattr(bp, "rank", "") or ""),
                    level=int(getattr(bp, "level", 80)),
                    max_hp=hp_val,
                    base_atk=float(getattr(bp, "base_atk", 500.0)),
                    base_def=float(getattr(bp, "base_def", 500.0)),
                    base_speed=float(getattr(bp, "base_speed", 100.0)),
                    max_toughness=float(getattr(bp, "max_toughness", 30.0)),
                    initial_distance=float(getattr(bp, "initial_distance", 10000.0)),
                    initial_delay_ratio=float(getattr(bp, "initial_delay_ratio", 1.0)),
                    is_boss=bool(getattr(bp, "is_boss", False)),
                    weaknesses=[str(w) for w in (getattr(bp, "weaknesses", None) or ())],
                    damage_res=dres_bp or None,
                    effect_res=float(getattr(bp, "effect_res", 0.10)),
                    ability_list=ab_list,
                    passive_start_abilities=passive_starts,
                    initial_dynamics=init_dyns or None,
                    custom_value_tag_hashes=bp_tag_hashes or None,
                    ai_json=ai_json_bp,
                    max_phase=max_ph,
                    phase_max_hps=phase_hps_opt,
                    phase_max_toughnesses=phase_ts_opt,
                    stance_count=max(1, int(getattr(bp, "max_stance_count", getattr(bp, "stance_count", 1)) or 1)),
                )
            src_spec_inf = getattr(built_stage, "source_spec", None)
            if getattr(src_spec_inf, "stage_infinite_group_id", None) is not None:
                st_inf = getattr(runner, "state", None)
                src_w_inf = src_waves[wave_idx] if 0 <= wave_idx < len(src_waves) else None
                max_field_inf = int(getattr(src_w_inf, "max_teammate_count", 5) or 5)
                rsim.configure_infinite_wave(
                    True,
                    int(getattr(st_inf, "infinite_wave_cursor", 0) or 0),
                    int(getattr(st_inf, "infinite_wave_max_count", len(waves[wave_idx].enemies)) or 0),
                    max_field_inf,
                    [int(s) for s in (getattr(st_inf, "recorded_formation_slots", None) or ())],
                )
                for bp in getattr(waves[wave_idx], "enemies", ()) or ():
                    mid_inf = int(getattr(bp, "monster_id", 0) or 0)
                    ab_list_inf = [str(a) for a in (getattr(bp, "ability_list", None) or ())]
                    char_cfg_inf, passive_starts_inf, init_dyns_inf = _collect_monster_blueprint_extras(bp, stage_loader)
                    bp_tag_hashes_inf = [
                        int(hsr_kernel.dotnet_hash(str(t)))
                        for t in (getattr(bp, "custom_value_tags", None) or ())
                        if t
                    ]
                    ai_json_inf: Optional[str] = None
                    bp_ai_inf = getattr(bp, "ai_spec", None)
                    if bp_ai_inf is None and ai_loader is not None and stage_loader is not None and mid_inf > 0:
                        try:
                            c_spec_inf = stage_loader.compile_monster(mid_inf, int(getattr(bp, "level", 80)))
                            bp_ai_inf = ai_loader.compile_monster_ai(c_spec_inf)
                        except Exception:
                            bp_ai_inf = None
                    if bp_ai_inf is not None:
                        bp_rank_inf = str(getattr(bp, "rank", "") or "")
                        has_om_inf = bp_rank_inf in ("Elite", "Boss", "BigBoss")
                        ai_json_inf = _serialize_enemy_ai_spec(bp_ai_inf, char_cfg_inf, has_om_inf)
                    max_ph_inf, phase_hps_inf_opt, phase_ts_inf_opt, hp_val_inf = _extract_blueprint_phase_fields(bp)
                    dres_inf = {
                        str(k): float(v)
                        for k, v in (getattr(bp, "damage_res", None) or {}).items()
                    }
                    rsim.add_infinite_wave_enemy(
                        monster_id=mid_inf,
                        monster_template_id=int(getattr(bp, "monster_template_id", 0) or 0),
                        elite_group=int(getattr(bp, "elite_group", 0) or 0),
                        name=str(getattr(bp, "name", f"Monster_{mid_inf}")),
                        rank=str(getattr(bp, "rank", "") or ""),
                        level=int(getattr(bp, "level", 80)),
                        max_hp=hp_val_inf,
                        base_atk=float(getattr(bp, "base_atk", 500.0)),
                        base_def=float(getattr(bp, "base_def", 500.0)),
                        base_speed=float(getattr(bp, "base_speed", 100.0)),
                        max_toughness=float(getattr(bp, "max_toughness", 30.0)),
                        initial_distance=float(getattr(bp, "initial_distance", 10000.0)),
                        initial_delay_ratio=float(getattr(bp, "initial_delay_ratio", 1.0)),
                        is_boss=bool(getattr(bp, "is_boss", False)),
                        weaknesses=[str(w) for w in (getattr(bp, "weaknesses", None) or ())],
                        damage_res=dres_inf or None,
                        effect_res=float(getattr(bp, "effect_res", 0.10)),
                        ability_list=ab_list_inf,
                        passive_start_abilities=passive_starts_inf,
                        initial_dynamics=init_dyns_inf or None,
                        custom_value_tag_hashes=bp_tag_hashes_inf or None,
                        ai_json=ai_json_inf,
                        max_phase=max_ph_inf,
                        phase_max_hps=phase_hps_inf_opt,
                        phase_max_toughnesses=phase_ts_inf_opt,
                        stance_count=max(1, int(getattr(bp, "max_stance_count", getattr(bp, "stance_count", 1)) or 1)),
                    )

            # Export current wave's active wave_ability and all pending future waves (wave_idx + 1 ..)
            if 0 <= wave_idx < len(src_waves):
                cur_wa = getattr(src_waves[wave_idx], "wave_ability", None)
                if cur_wa:
                    rsim.set_active_wave_ability(str(cur_wa))
            if wave_idx + 1 < len(waves):
                challenge_mode_mw = str(getattr(src_spec_inf, "challenge_mode", "Other") or "Other")
                is_inf_stage_mw = getattr(src_spec_inf, "stage_infinite_group_id", None) is not None
                is_moc_stage_mw = (
                    challenge_mode_mw == "MoC"
                    if challenge_mode_mw != "Other"
                    else (not is_inf_stage_mw and str(getattr(built_stage, "stage_type", "") or "") == "Challenge")
                )
                def _build_bp_payload(bp_obj: Any, mid_fallback: int, src_monster_obj: Any = None, name_override: Optional[str] = None) -> Dict[str, Any]:
                    mid_v = int(getattr(bp_obj, "monster_id", mid_fallback) or mid_fallback)
                    ab_l = [str(a) for a in (getattr(bp_obj, "ability_list", None) or ())]
                    ccfg, pstarts, idyns = _collect_monster_blueprint_extras(bp_obj, stage_loader)
                    if src_monster_obj is not None:
                        for ck, cv in (getattr(src_monster_obj, "custom_values", None) or {}).items():
                            if ck == "AIFlag" or not isinstance(cv, (int, float)):
                                continue
                            ki = int(ck) if isinstance(ck, int) else int(hsr_kernel.dotnet_hash(str(ck)))
                            idyns[ki] = float(cv)
                    tag_h = [
                        int(hsr_kernel.dotnet_hash(str(t)))
                        for t in (getattr(bp_obj, "custom_value_tags", None) or ())
                        if t
                    ]
                    ai_j: Optional[str] = None
                    bp_ai = getattr(bp_obj, "ai_spec", None)
                    if bp_ai is None and ai_loader is not None and stage_loader is not None and mid_v > 0:
                        try:
                            c_sp = stage_loader.compile_monster(mid_v, int(getattr(bp_obj, "level", 80)))
                            bp_ai = ai_loader.compile_monster_ai(c_sp)
                        except Exception:
                            bp_ai = None
                    if bp_ai is not None:
                        bp_rk = str(getattr(bp_obj, "rank", "") or "")
                        has_om_v = bp_rk in ("Elite", "Boss", "BigBoss")
                        if bp_rk in ("Elite", "LittleBoss", "Boss", "BigBoss") and loader is not None:
                            q_v: List[str] = [str(a) for a in ab_l if a]
                            for a in ccfg.get("AbilityList") or ():
                                if a:
                                    q_v.append(str(a))
                            for sk_c in ccfg.get("SkillList") or ():
                                if isinstance(sk_c, Mapping) and sk_c.get("EntryAbility"):
                                    q_v.append(str(sk_c["EntryAbility"]))
                            for sb_c in ccfg.get("SkillAbilityList") or ():
                                if isinstance(sb_c, Mapping):
                                    for a in sb_c.get("AbilityList") or ():
                                        if a:
                                            q_v.append(str(a))
                            seen_v: Set[str] = set()
                            res_v = False
                            fnd_v = False
                            def _scan_v(node: Any) -> bool:
                                if node == "OneMorePerTurn":
                                    return True
                                if isinstance(node, Mapping):
                                    nt = node.get("$type", "")
                                    if nt == "RPG.GameCore.TriggerAbility":
                                        an = node.get("AbilityName")
                                        av = an.get("Value") if isinstance(an, Mapping) else an
                                        if av and str(av) not in seen_v:
                                            q_v.append(str(av))
                                    elif nt == "RPG.GameCore.TriggerParallelAbility":
                                        for pe in node.get("ParallelAbilityList") or ():
                                            if isinstance(pe, Mapping):
                                                an = pe.get("AbilityName")
                                                av = an.get("Value") if isinstance(an, Mapping) else an
                                                if av and str(av) not in seen_v:
                                                    q_v.append(str(av))
                                    return any(_scan_v(v) for v in node.values())
                                if isinstance(node, list):
                                    return any(_scan_v(it) for it in node)
                                return False
                            while q_v:
                                ab_n = q_v.pop(0)
                                if not ab_n or ab_n in seen_v:
                                    continue
                                seen_v.add(ab_n)
                                ab_d = loader.get_ability(ab_n)
                                if not ab_d:
                                    continue
                                res_v = True
                                if _scan_v(ab_d):
                                    fnd_v = True
                                    break
                            if res_v:
                                has_om_v = fnd_v
                        ai_j = _serialize_enemy_ai_spec(bp_ai, ccfg, has_om_v)
                    max_ph_v, ph_hps_opt, ph_ts_opt, hp_v = _extract_blueprint_phase_fields(bp_obj)
                    dres_v = {str(k): float(v) for k, v in (getattr(bp_obj, "damage_res", None) or {}).items()}
                    return {
                        "monster_id": mid_v,
                        "monster_template_id": int(getattr(bp_obj, "monster_template_id", 0) or 0),
                        "name": name_override or str(getattr(bp_obj, "name", f"Monster_{mid_v}")),
                        "rank": str(getattr(bp_obj, "rank", "") or ""),
                        "level": int(getattr(bp_obj, "level", 80)),
                        "max_hp": hp_v,
                        "base_atk": float(getattr(bp_obj, "base_atk", 500.0)),
                        "base_def": float(getattr(bp_obj, "base_def", 500.0)),
                        "base_speed": float(getattr(bp_obj, "base_speed", 100.0)),
                        "max_toughness": float(getattr(bp_obj, "max_toughness", 30.0)),
                        "initial_distance": float(getattr(bp_obj, "initial_distance", 10000.0)),
                        "initial_delay_ratio": float(getattr(bp_obj, "initial_delay_ratio", 1.0)),
                        "is_boss": bool(getattr(bp_obj, "is_boss", False)),
                        "weaknesses": [str(w) for w in (getattr(bp_obj, "weaknesses", None) or ())],
                        "damage_res": dres_v or None,
                        "effect_res": float(getattr(bp_obj, "effect_res", 0.10)),
                        "ability_list": ab_l,
                        "passive_start_abilities": pstarts,
                        "initial_dynamics": idyns or None,
                        "custom_value_tag_hashes": tag_h or None,
                        "ai_json": ai_j,
                        "max_phase": max_ph_v,
                        "phase_max_hps": ph_hps_opt,
                        "phase_max_toughnesses": ph_ts_opt,
                        "stance_count": max(1, int(getattr(bp_obj, "max_stance_count", getattr(bp_obj, "stance_count", 1)) or 1)),
                    }
                for fw_idx in range(wave_idx + 1, len(waves)):
                    fw = waves[fw_idx]
                    src_fw = src_waves[fw_idx] if fw_idx < len(src_waves) else None
                    fw_ab = getattr(src_fw, "wave_ability", None) if src_fw is not None else None
                    if fw_ab:
                        _load_ability_recursive(str(fw_ab))
                    fw_ab_params = [float(x) for x in (getattr(src_fw, "wave_ability_params", None) or ())] if src_fw is not None else []
                    fw_clear_prev = bool(getattr(src_fw, "clear_previous_ability", False)) if src_fw is not None else False
                    fw_max_cnt = int(getattr(src_fw, "max_monster_count", 0) or 0) if src_fw is not None else 0
                    if fw_max_cnt <= 0:
                        fw_max_cnt = len(getattr(fw, "enemies", ()) or ())
                    fw_max_fld = int(getattr(src_fw, "max_teammate_count", 5) or 5) if src_fw is not None else 5
                    rsim.configure_pending_wave(
                        wave_index=fw_idx,
                        is_moc=is_moc_stage_mw,
                        is_infinite_wave=is_inf_stage_mw,
                        infinite_wave_max_count=fw_max_cnt,
                        infinite_wave_max_field=fw_max_fld,
                        wave_ability=str(fw_ab) if fw_ab else None,
                        wave_ability_params=fw_ab_params,
                        clear_previous_ability=fw_clear_prev,
                    )
                    fw_enemies = list(getattr(fw, "enemies", ()) or ())
                    fw_src_monsters = list(getattr(src_fw, "monsters", ()) or ()) if src_fw is not None else []
                    fw_spawned_names: List[Optional[str]] = [None] * len(fw_enemies)
                    if not is_inf_stage_mw and hasattr(fw, "spawn_entities"):
                        try:
                            fw_spawned_names = [str(e.name) for e in fw.spawn_entities()]
                        except Exception:
                            fw_spawned_names = [None] * len(fw_enemies)
                    for e_i, bp_fw in enumerate(fw_enemies):
                        src_m = fw_src_monsters[e_i] if e_i < len(fw_src_monsters) else None
                        nm_ov = fw_spawned_names[e_i] if e_i < len(fw_spawned_names) else None
                        pl = _build_bp_payload(bp_fw, 0, src_monster_obj=src_m, name_override=nm_ov)
                        rsim.add_pending_wave_enemy(
                            wave_index=fw_idx,
                            elite_group=int(getattr(bp_fw, "elite_group", 0) or 0),
                            **pl,
                        )
                    fw_sbps = getattr(fw, "summon_blueprints", None) or {}
                    fw_src_summons = getattr(src_fw, "summon_monsters", None) or {} if src_fw is not None else {}
                    for smid, sbp in fw_sbps.items():
                        src_sm_fw = fw_src_summons.get(smid) or fw_src_summons.get(int(getattr(sbp, "monster_id", smid)))
                        pl_s = _build_bp_payload(sbp, int(smid), src_monster_obj=src_sm_fw)
                        rsim.add_pending_wave_summon_blueprint(wave_index=fw_idx, **pl_s)

    # 4b. Export BattleEventBlueprints (from built_stage, wave monsters, and CreateBattleEvent scan)
    if loader is not None:
        from .stage_factory import normalize_element as _norm_elem

        def _collect_create_be_ids(obj: Any, out_ids: set[int]) -> None:
            if isinstance(obj, Mapping):
                if obj.get("$type") == "RPG.GameCore.CreateBattleEvent":
                    ev_spec = obj.get("EventID")
                    if isinstance(ev_spec, Mapping):
                        fv = ev_spec.get("FixedValue")
                        val = fv.get("Value") if isinstance(fv, Mapping) else fv
                        if isinstance(val, (int, float)) and int(round(val)) > 0:
                            out_ids.add(int(round(val)))
                    elif isinstance(ev_spec, (int, float)) and int(round(ev_spec)) > 0:
                        out_ids.add(int(round(ev_spec)))
                for v in obj.values():
                    _collect_create_be_ids(v, out_ids)
            elif isinstance(obj, list):
                for item in obj:
                    _collect_create_be_ids(item, out_ids)

        be_ids_to_export: set[int] = set()
        compiled_be_by_id: dict[int, Any] = {}
        src_spec = None
        if runner is not None and getattr(runner, "built_stage", None) is not None:
            built_stage = runner.built_stage
            src_spec = getattr(built_stage, "source_spec", None)
            for be in getattr(built_stage, "battle_events", ()) or ():
                be_id = int(getattr(be, "battle_event_id", 0) or 0)
                if be_id > 0:
                    be_ids_to_export.add(be_id)
                    compiled_be_by_id.setdefault(be_id, be)
            if src_spec is not None:
                for be in getattr(src_spec, "battle_events", ()) or ():
                    be_id = int(getattr(be, "battle_event_id", 0) or 0)
                    if be_id > 0:
                        be_ids_to_export.add(be_id)
                        compiled_be_by_id.setdefault(be_id, be)
                for w in getattr(src_spec, "waves", ()) or ():
                    for m in getattr(w, "monsters", ()) or ():
                        for be in getattr(m, "battle_events", ()) or ():
                            be_id = int(getattr(be, "battle_event_id", 0) or 0)
                            if be_id > 0:
                                be_ids_to_export.add(be_id)
                                compiled_be_by_id.setdefault(be_id, be)

        # Scan loaded abilities and global modifiers for CreateBattleEvent IDs
        loader.ensure_ability_index()
        for ab_n in list(loaded_abilities):
            ab_doc = loader.get_ability(ab_n)
            if isinstance(ab_doc, Mapping):
                _collect_create_be_ids(ab_doc, be_ids_to_export)
        for m_doc in list(loaded_gmod_docs.values()):
            _collect_create_be_ids(m_doc, be_ids_to_export)
        if (
            getattr(director, "_has_cycle_aha_extra_turn", False)
            or getattr(py_sim, "_replay_interrupt_driver", None) is not None
        ):
            be_ids_to_export.add(70001)

        if be_ids_to_export:
            bec_by_id: dict[int, dict[str, Any]] = {}
            bed_by_id: dict[int, dict[str, Any]] = {}
            be_skills_rows: list[dict[str, Any]] = []
            try:
                for row in loader._read_excel("BattleEventConfig.json"):
                    bid = int(row.get("BattleEventID", 0) or 0)
                    if bid in be_ids_to_export:
                        bec_by_id[bid] = row
            except Exception:
                pass
            try:
                for row in loader._read_excel("BattleEventData.json"):
                    bid = int(row.get("BattleEventID", 0) or 0)
                    if bid in be_ids_to_export:
                        bed_by_id[bid] = row
            except Exception:
                pass
            try:
                be_skills_rows = list(loader._read_excel("BattleEventSkillConfig.json"))
            except Exception:
                be_skills_rows = []

            curve = getattr(src_spec, "hard_level_curve", None) if src_spec is not None else None
            stage_level = int(getattr(src_spec, "level", 80) or 80) if src_spec is not None else 80

            for be_id in sorted(be_ids_to_export):
                compiled_be = compiled_be_by_id.get(be_id)
                bec_row = bec_by_id.get(be_id, {})
                bed_row = bed_by_id.get(be_id, {})
                event_sub_type = str(
                    (getattr(compiled_be, "event_sub_type", "") if compiled_be is not None else "")
                    or bec_row.get("EventSubType", "")
                )
                ab_names: list[str] = []
                param_list: list[float] = []
                if compiled_be is not None:
                    ab_names = [str(a) for a in (getattr(compiled_be, "ability_names", None) or getattr(compiled_be, "ability_list", ()) or ()) if a]
                    param_list = [float(p) for p in (getattr(compiled_be, "param_list", ()) or ())]
                if not ab_names and bec_row:
                    ab_names = [str(a) for a in bec_row.get("AbilityList", []) if a]
                if not param_list and bec_row:
                    for p in bec_row.get("ParamList", []):
                        val = p.get("Value", 0.0) if isinstance(p, Mapping) else p
                        param_list.append(float(val or 0.0))

                char_cfg: dict[str, Any] = {}
                cfg_path = str(bed_row.get("Config", "") or "")
                if cfg_path:
                    try:
                        char_cfg = loader._read_json(cfg_path) or {}
                    except Exception:
                        char_cfg = {}

                skill_id_list = [int(s) for s in bed_row.get("SkillIDList", []) if isinstance(s, int)]
                skill_params: dict[str, list[float]] = {}
                skill_meta_by_key: dict[str, dict[str, Any]] = {}
                for row in be_skills_rows:
                    sid = int(row.get("SkillID", 0) or 0)
                    if (skill_id_list and sid in skill_id_list) or (not skill_id_list and sid // 100 == be_id):
                        tkey = str(row.get("SkillTriggerKey", "") or "")
                        if not tkey:
                            continue
                        plist = [
                            float(p.get("Value", 0.0) if isinstance(p, Mapping) else (p or 0.0))
                            for p in row.get("ParamList", [])
                        ]
                        skill_params.setdefault(tkey, plist)
                        if tkey not in skill_meta_by_key:
                            skill_meta_by_key[tkey] = {
                                "skill_id": sid,
                                "attack_type": str(row.get("AttackType") or "Normal"),
                            }

                init_dyn: dict[int, float] = {}
                for h_str, entry in (char_cfg.get("DynamicValues") or {}).get("Floats", {}).items():
                    if not isinstance(entry, Mapping):
                        continue
                    ri = entry.get("ReadInfo") or {}
                    rtype = ri.get("Type")
                    idx = int(ri.get("Index", 0) or 0)
                    if rtype == "SkillParam":
                        tkey = str(ri.get("TriggerKey", "") or "")
                        plist = skill_params.get(tkey, [])
                        if 0 <= idx < len(plist):
                            init_dyn[int(h_str)] = float(plist[idx])
                    elif rtype == "BattleEvent":
                        if 0 <= idx < len(param_list):
                            init_dyn[int(h_str)] = float(param_list[idx])

                overrides: dict[str, float] = {}
                for ov in bec_row.get("OverrideProperty") or ():
                    if isinstance(ov, Mapping) and ov.get("PropertyType"):
                        ov_v = ov.get("Value", 0.0)
                        overrides[str(ov["PropertyType"])] = float(
                            ov_v.get("Value", 0.0) if isinstance(ov_v, Mapping) else (ov_v or 0.0)
                        )
                raw_spd = bec_row.get("Speed")
                top_spd = float(raw_spd.get("Value", 0.0) if isinstance(raw_spd, Mapping) else (raw_spd or 0.0))
                is_dummy = event_sub_type in ("DummyCharacter", "Elation", "SelectAvatar")
                base_hp = overrides.get("BaseHP", 1000.0) if is_dummy else 1000.0
                base_atk = overrides.get("BaseAttack", 100.0) if is_dummy else 100.0
                if compiled_be is not None and float(getattr(compiled_be, "effective_speed", 0.0) or 0.0) > 0.0 and not is_dummy:
                    eff_spd = float(compiled_be.effective_speed)
                    eff_hp, eff_atk = base_hp, base_atk
                else:
                    ov_spd = overrides.get("BaseSpeed", 0.0)
                    if bool(bec_row.get("HardLevel", False)) and curve is not None:
                        eff_hp = base_hp * float(curve.hp_ratio) if is_dummy else base_hp
                        eff_atk = base_atk * float(curve.atk_ratio) if is_dummy else base_atk
                    else:
                        eff_hp, eff_atk = base_hp, base_atk
                    if top_spd > 0.0 and not is_dummy:
                        eff_spd = top_spd
                    elif ov_spd > 0.0:
                        eff_spd = (
                            ov_spd * float(curve.speed_ratio)
                            if (bool(bec_row.get("HardLevel", False)) and curve is not None)
                            else ov_spd
                        )
                    elif top_spd > 0.0:
                        eff_spd = top_spd
                    else:
                        eff_spd = 140.0

                eff_level = stage_level if is_dummy else (
                    int(curve.level) if (bool(bec_row.get("HardLevel", False)) and curve is not None) else 80
                )
                have_action_delay = bool(char_cfg.get("HaveActionDelay", True)) if char_cfg else True
                max_sp_val = float(char_cfg.get("MaxSP", 0.0) or overrides.get("MaxSP", 0.0) or 0.0) if char_cfg else float(overrides.get("MaxSP", 0.0) or 0.0)
                elem = (_norm_elem(str(char_cfg.get("DamageType", ""))) or "Quantum") if is_dummy else ""

                passive_entries: list[str] = []
                collect_ab_names: list[str] = list(ab_names)
                skills_export: dict[str, tuple[int, str, str, str, bool]] = {}
                be_elation_skills: list[tuple[str, str, int, float, str, int, str, bool]] = []
                be_skill_list: list[tuple[str, str]] = []
                be_skill_tags: dict[str, list[tuple[int, int]]] = {}
                default_skill_key = "Skill01"
                if char_cfg:
                    for a in char_cfg.get("AbilityList", []):
                        if isinstance(a, str) and a:
                            collect_ab_names.append(a)
                    for sa in char_cfg.get("SkillAbilityList", []):
                        if isinstance(sa, Mapping):
                            for a in sa.get("AbilityList", []):
                                if isinstance(a, str) and a:
                                    collect_ab_names.append(a)
                    for sk_entry in char_cfg.get("SkillList", []):
                        if not isinstance(sk_entry, Mapping):
                            be_skill_list.append(("", ""))
                            continue
                        sk_name = str(sk_entry.get("Name", "") or "")
                        entry_ab = str(sk_entry.get("EntryAbility", "") or "")
                        sk_type = str(sk_entry.get("SkillType", "") or "")
                        be_skill_list.append((entry_ab, sk_type))
                        for tg in sk_entry.get("Tags") or ():
                            if isinstance(tg, Mapping):
                                pair = (int(tg.get("EnumIndex", 0) or 0), int(tg.get("Value", 0) or 0))
                                lst = be_skill_tags.setdefault(sk_name, [])
                                if pair not in lst:
                                    lst.append(pair)
                        if entry_ab:
                            collect_ab_names.append(entry_ab)
                            if entry_ab.endswith("_Phase01"):
                                collect_ab_names.append(entry_ab.replace("_Phase01", "_Phase02"))
                            if (sk_type == "Passive" or sk_name.startswith(("SkillP", "Passive"))) and entry_ab not in passive_entries:
                                passive_entries.append(entry_ab)
                            if sk_name:
                                meta = skill_meta_by_key.get(sk_name, {})
                                skills_export[sk_name] = (
                                    int(meta.get("skill_id", 0) or 0),
                                    entry_ab,
                                    sk_type,
                                    str(meta.get("attack_type", "Normal") or "Normal"),
                                    bool(sk_entry.get("AlwaysAutoLock", False)),
                                )
                                if default_skill_key == "Skill01" and sk_name != "Skill01" and sk_type != "Passive" and "Skill01" not in skills_export:
                                    default_skill_key = sk_name
                                if sk_type == "Elation":
                                    be_sk_id = int(meta.get("skill_id", 0) or 0)
                                    be_atk = str(meta.get("attack_type") or "") or "Unknown"
                                    be_prio = loader.get_elation_skill_priority(be_sk_id) if (loader is not None and be_sk_id > 0) else 9999
                                    be_t_type = str((sk_entry.get("TargetInfo") or {}).get("TargetType") or "")
                                    be_stat_8_1 = any(
                                        isinstance(tg, Mapping) and int(tg.get("EnumIndex", 0) or 0) == 8 and int(tg.get("Value", 0) or 0) == 1
                                        for tg in (sk_entry.get("Tags") or ())
                                    )
                                    be_elation_skills.append((
                                        sk_name,
                                        entry_ab,
                                        be_sk_id,
                                        0.0,
                                        be_atk,
                                        int(be_prio),
                                        be_t_type,
                                        bool(be_stat_8_1),
                                    ))

                if compiled_be is not None:
                    _load_ability_dict(getattr(compiled_be, "abilities", None) or {})
                for ab_n in collect_ab_names:
                    _load_ability_recursive(ab_n)
                    ab_doc = loader.get_ability(ab_n)
                    if isinstance(ab_doc, Mapping):
                        floats = (ab_doc.get("DynamicValues") or {}).get("Floats") or {}
                        if isinstance(floats, Mapping):
                            for h_str, entry in floats.items():
                                if isinstance(entry, Mapping):
                                    ri = entry.get("ReadInfo") or {}
                                    if ri.get("Type") == "BattleEvent":
                                        idx = int(ri.get("Index", 0) or 0)
                                        if 0 <= idx < len(param_list):
                                            init_dyn[int(h_str)] = float(param_list[idx])

                rsim.register_battle_event_blueprint(
                    event_id=be_id,
                    event_sub_type=event_sub_type,
                    team=str(
                        (getattr(compiled_be, "team", "") if compiled_be is not None else "")
                        or bec_row.get("Team", "TeamNeutral")
                        or "TeamNeutral"
                    ),
                    level=eff_level,
                    base_speed=eff_spd,
                    base_atk=eff_atk,
                    max_hp=eff_hp,
                    max_sp=max_sp_val,
                    element=elem,
                    have_action_delay=have_action_delay,
                    ability_list=ab_names,
                    passive_start_abilities=passive_entries,
                    initial_dynamics=init_dyn or None,
                    skills=skills_export or None,
                    default_skill_key=default_skill_key,
                    elation_skills=be_elation_skills or None,
                    skill_list=be_skill_list or None,
                    skill_tags=be_skill_tags or None,
                )

    # 4c. Export ServantBlueprints for allies with servant_id
    if loader is not None:
        from ..golden.models import SERVANT_NAMES
        seen_servants: set[int] = set()
        for ent in getattr(py_sim, "entities", ()):
            if getattr(ent, "is_enemy", False) or getattr(ent, "is_memosprite", False):
                continue
            spec = entity_specs.get(str(ent.name))
            sv_id = getattr(spec, "servant_id", None) if spec is not None else None
            if not sv_id:
                av_id = getattr(ent, "avatar_id", None)
                if av_id:
                    cand_sv = 10000 + int(av_id)
                    loader._ensure_servants()
                    if cand_sv in getattr(loader, "_servants", {}):
                        sv_id = cand_sv
            if not sv_id or int(sv_id) in seen_servants:
                continue
            sv_id_int = int(sv_id)
            seen_servants.add(sv_id_int)
            eidolon = int(getattr(ent, "eidolon", 0) or (getattr(spec, "eidolon", 0) if spec is not None else 0) or 0)
            owner_aid = int(getattr(ent, "avatar_id", 0) or (sv_id_int - 10000))
            sv_spec = loader.load_servant(sv_id_int, owner_avatar_id=owner_aid, eidolon=eidolon)
            inh = loader.get_servant_base_inheritance(sv_id_int, eidolon=eidolon)
            _load_ability_dict(getattr(sv_spec, "abilities", None) or {})
            sv_cfg = getattr(sv_spec, "config", None) or {}
            sv_ab_list = [str(a) for a in (sv_cfg.get("AbilityList") or ()) if a]
            sv_passive_starts: List[str] = []
            sv_by_key: Dict[str, str] = {}
            for sk in sv_cfg.get("SkillList") or ():
                if not isinstance(sk, Mapping):
                    continue
                sk_name = str(sk.get("Name") or "")
                sk_entry = str(sk.get("EntryAbility") or "")
                if sk_entry:
                    _load_ability_recursive(sk_entry)
                    if sk_name:
                        sv_by_key[sk_name] = sk_entry
                    if sk.get("SkillType") == "Passive" or sk.get("UseType") == "Passive" or sk_name.startswith("PassiveSkill"):
                        if sk_entry not in sv_passive_starts:
                            sv_passive_starts.append(sk_entry)
            for sb in sv_cfg.get("SkillAbilityList") or ():
                if isinstance(sb, Mapping):
                    for ab in sb.get("AbilityList") or ():
                        if ab:
                            _load_ability_recursive(str(ab))
            sv_basic_ab = sv_by_key.get("Skill01", "") or sv_by_key.get("Skill02", "")
            sv_skill_ab = sv_by_key.get("Skill02", "") or sv_basic_ab
            sv_dyns = {
                int(k): float(v)
                for k, v in (getattr(sv_spec, "dynamic_floats", None) or {}).items()
                if isinstance(v, (int, float))
            }
            sv_sp_bases: Dict[str, float] = {}
            if hasattr(loader, "_ensure_servants"):
                loader._ensure_servants()
            if hasattr(loader, "_ensure_servant_skills"):
                loader._ensure_servant_skills()
            sv_row = getattr(loader, "_servants", {}).get(sv_id_int)
            sv_skills = getattr(loader, "_servant_skills", {})
            sv_skill_ids_by_key: Dict[str, int] = {}
            if isinstance(sv_row, Mapping):
                for sid in sv_row.get("SkillIDList") or ():
                    sk_row = sv_skills.get((int(sid), 1))
                    if not isinstance(sk_row, Mapping):
                        continue
                    sk_key = sk_row.get("SkillTriggerKey")
                    if sk_key:
                        sv_skill_ids_by_key[str(sk_key)] = int(sid)
                        sp_base_raw = sk_row.get("SPBase")
                        if isinstance(sp_base_raw, Mapping) and "Value" in sp_base_raw:
                            try:
                                sv_sp_bases[str(sk_key)] = float(sp_base_raw["Value"])
                            except (TypeError, ValueError):
                                pass
            if sv_sp_bases and isinstance(sv_cfg, Mapping):
                for _sa in sv_cfg.get("SkillAbilityList") or ():
                    if isinstance(_sa, Mapping):
                        _sk_k = str(_sa.get("Skill") or "")
                        if _sk_k in sv_sp_bases:
                            _sp_v = sv_sp_bases[_sk_k]
                            for _ab_n in _sa.get("AbilityList") or ():
                                if _ab_n:
                                    sv_sp_bases.setdefault(str(_ab_n), _sp_v)
                for _sk in sv_cfg.get("SkillList") or ():
                    if isinstance(_sk, Mapping):
                        _sk_k = str(_sk.get("Name") or "")
                        _ab_n = str(_sk.get("EntryAbility") or "")
                        if _sk_k in sv_sp_bases and _ab_n:
                            sv_sp_bases.setdefault(_ab_n, sv_sp_bases[_sk_k])
            sv_name = SERVANT_NAMES.get(sv_id_int, f"Servant_{sv_id_int}")
            rsim.register_servant_blueprint(
                servant_id=sv_id_int,
                name=sv_name,
                hp_base=float(inh.get("hp_base", 0.0)),
                hp_inherit=float(inh.get("hp_inherit", 0.5)),
                speed_base=float(inh.get("speed_base", 0.0)),
                speed_inherit=float(inh.get("speed_inherit", 1.0)),
                ability_list=sv_ab_list,
                passive_start_abilities=sv_passive_starts,
                initial_dynamics=sv_dyns or None,
                basic_ability=sv_basic_ab,
                skill_ability=sv_skill_ab,
                skill_abilities_by_key=sv_by_key or None,
                skill_sp_bases=sv_sp_bases or None,
                skill_ids_by_key=sv_skill_ids_by_key or None,
                is_player_controlled=bool(sv_cfg.get("IsPlayerControlled", False)),
            )

    # 4a2. Register AvatarChange (ActivityAvatarConfig) blueprints when AttachAvatarChange is referenced
    if has_avatar_change and loader is not None and hasattr(rsim, "register_avatar_change_blueprint"):
        if hasattr(loader, "ensure_ability_index"):
            loader.ensure_ability_index()
        try:
            ac_rows = loader._read_excel("ActivityAvatarConfig.json")
            ac_sk_rows = loader._read_excel("ActivityAvatarSkillConfig.json")
        except Exception:
            ac_rows = []
            ac_sk_rows = []
        for row in ac_rows:
            aid = int(row.get("AvatarID", 0) or 0)
            if aid <= 0:
                continue
            if avatar_change_ids and aid not in avatar_change_ids:
                continue
            jp = str(row.get("JsonPath", "") or "")
            try:
                ac_char_cfg = loader._read_json(jp) if jp else {}
            except Exception:
                ac_char_cfg = {}
            ac_skill_ids = [int(s) for s in (row.get("SkillList") or ()) if isinstance(s, int)]
            ac_skill_params: Dict[str, List[float]] = {}
            ac_skill_sp_cost: Dict[str, int] = {}
            ac_skill_id_map: Dict[str, int] = {}
            for srow in ac_sk_rows:
                sid = int(srow.get("SkillID", 0) or 0)
                if (ac_skill_ids and sid in ac_skill_ids) or (not ac_skill_ids and sid // 100 == aid):
                    tkey = str(srow.get("SkillTriggerKey", "") or "")
                    if tkey and tkey not in ac_skill_params:
                        ac_skill_params[tkey] = [
                            float(p.get("Value", 0.0) if isinstance(p, Mapping) else (p or 0.0))
                            for p in (srow.get("ParamList") or ())
                        ]
                        ac_skill_id_map[tkey] = sid
                        bp_need = srow.get("BPNeed")
                        bp_add = srow.get("BPAdd")
                        if isinstance(bp_need, Mapping) and float(bp_need.get("Value", 0.0)) > 0:
                            ac_skill_sp_cost[tkey] = int(round(float(bp_need["Value"])))
                        elif isinstance(bp_add, Mapping) and float(bp_add.get("Value", 0.0)) > 0:
                            ac_skill_sp_cost[tkey] = -int(round(float(bp_add["Value"])))
            ac_dyn_floats: Dict[int, float] = {}
            for h_str, entry in ((ac_char_cfg.get("DynamicValues") or {}).get("Floats") or {}).items():
                if not isinstance(entry, Mapping):
                    continue
                ri = entry.get("ReadInfo") or {}
                if ri.get("Type") == "SkillParam":
                    tkey = str(ri.get("TriggerKey", "") or "")
                    idx = int(ri.get("Index", 0) or 0)
                    plist = ac_skill_params.get(tkey, [])
                    if 0 <= idx < len(plist):
                        ac_dyn_floats[int(h_str)] = float(plist[idx])
            skill01_ab = ""
            passive_ab = ""
            ac_ab_names: List[str] = []
            for sk_entry in ac_char_cfg.get("SkillList") or ():
                if not isinstance(sk_entry, Mapping):
                    continue
                sn = str(sk_entry.get("Name", "") or "")
                ea = str(sk_entry.get("EntryAbility", "") or "")
                if ea:
                    ac_ab_names.append(ea)
                    if sn == "Skill01" and not skill01_ab:
                        skill01_ab = ea
                    elif sn in ("SkillP01", "PassiveSkill01") and not passive_ab:
                        passive_ab = ea
            for extra_ab in (
                skill01_ab,
                skill01_ab.replace("_Phase01", "_Phase02") if skill01_ab else "",
                passive_ab,
            ):
                if extra_ab and extra_ab not in ac_ab_names:
                    ac_ab_names.append(extra_ab)
            for ab_n in ac_ab_names:
                _load_ability_recursive(ab_n)
            rsim.register_avatar_change_blueprint(
                avatar_id=aid,
                skill01_ability=skill01_ab,
                skill01_sp_cost=int(ac_skill_sp_cost.get("Skill01", 0)),
                skill01_id=int(ac_skill_id_map.get("Skill01", aid * 100 + 1)),
                passive_ability=passive_ab,
                initial_dynamics=ac_dyn_floats or None,
            )

    # 4b. Sync official StatusConfig tables (StatusType & CanDispel by ModifierName)
    if loader is not None and hasattr(rsim, "set_modifier_status_tables"):
        loader._ensure_status_config_tables()
        rsim.set_modifier_status_tables(
            dict(getattr(loader, "_status_type_by_mod", None) or {}),
            dict(getattr(loader, "_can_dispel_by_mod", None) or {}),
        )

    # 5. Sync live VMModifierInstances (post-init techniques, passives, lightcones, relics, stage halos)
    if sync_modifiers and me is not None:
        live_mods = sorted(
            (m for m in getattr(me, "by_uid", {}).values() if not getattr(m, "_destroyed", False)),
            key=lambda m: int(getattr(m, "_spawn_order", 0) or 0),
        )
        for m in live_mods:
            st_type = ""
            try:
                st_type = str(me.get_modifier_status_type(m) or "")
            except Exception:
                st_type = str((getattr(m, "config", None) or {}).get("StatusType") or "")
            dyn_vals = {
                int(k): float(v)
                for k, v in (getattr(m, "dynamic_values", None) or {}).items()
                if isinstance(v, (int, float))
            }
            props = {
                str(k): float(v)
                for k, v in (getattr(m, "properties", None) or {}).items()
                if isinstance(v, (int, float))
            }
            cprops = {
                str(k): float(v)
                for k, v in (getattr(m, "convert_properties", None) or {}).items()
                if isinstance(v, (int, float))
            }
            cstrs = {
                str(k): str(v)
                for k, v in (getattr(m, "custom_strings", None) or {}).items()
                if v is not None
            }
            sub_links = [
                (str(t), str(n), int(u))
                for (t, n, u) in (getattr(m, "sub_modifier_links", None) or ())
            ]
            sw_raw = getattr(m, "stacked_weaknesses", None) or {}
            sw_arg = {
                str(tid): [(str(op), [str(el) for el in elems]) for (op, elems) in ops]
                for tid, ops in sw_raw.items()
                if ops
            } or None
            wrd_raw = getattr(m, "weak_resistance_deltas", None) or {}
            wrd_arg = {
                str(tid): [(str(k1), str(k2), float(dv)) for (k1, k2, dv) in ops]
                for tid, ops in wrd_raw.items()
                if ops
            } or None
            ssr_raw = getattr(m, "stacked_status_resistance", None) or {}
            ssr_arg = {
                str(tid): [(str(k1), float(dv)) for (k1, dv) in ops]
                for tid, ops in ssr_raw.items()
                if ops
            } or None
            dst_raw = getattr(m, "_disabled_skill_types", None) or ()
            dst_arg = [str(s) for s in dst_raw] or None
            lt_raw = getattr(m, "life_time", None)
            rsim.restore_modifier_instance(
                uid=int(getattr(m, "uid", 0) or 0),
                spawn_order=int(getattr(m, "_spawn_order", 0) or 0),
                name=str(getattr(m, "name", "") or ""),
                caster_id=str(getattr(m, "caster_id", "") or ""),
                owner_id=str(getattr(m, "owner_id", "") or ""),
                ability_name=str(getattr(m, "ability_name", "") or ""),
                layer=int(getattr(m, "layer", 1) or 1),
                max_layer=int(getattr(m, "max_layer", 1) or 1),
                life_time=float(lt_raw) if lt_raw is not None else None,
                life_step_moment=str(getattr(m, "life_step_moment", "TurnEnd") or "TurnEnd"),
                stacking=str(getattr(m, "stacking", "ReplaceByCaster") or "ReplaceByCaster"),
                status_type=st_type,
                behavior_flags=[str(f) for f in (getattr(m, "behavior_flags", None) or ())],
                dynamic_values=dyn_vals or None,
                properties=props or None,
                convert_properties=cprops or None,
                custom_strings=cstrs or None,
                sub_modifier_links=sub_links,
                is_halo=bool(getattr(m, "is_halo", False)),
                halo_parent_uid=int(m.halo_parent_uid) if getattr(m, "halo_parent_uid", None) is not None else None,
                shield_value=float(getattr(m, "shield_value", 0.0) or 0.0),
                shield_max=float(getattr(m, "shield_max", 0.0) or 0.0),
                team_block_rate=float(getattr(m, "team_block_rate", 1.0) if getattr(m, "team_block_rate", None) is not None else 1.0),
                team_block_max=float(getattr(m, "team_block_max", 0.0) or 0.0),
                team_block_cur=float(getattr(m, "team_block_cur", 0.0) or 0.0),
                team_block_predicate_json=(
                    json.dumps(getattr(m, "team_block_predicate"), ensure_ascii=False)
                    if getattr(m, "team_block_predicate", None) is not None
                    else None
                ),
                stacked_weaknesses=sw_arg,
                weak_resistance_deltas=wrd_arg,
                stacked_status_resistance=ssr_arg,
                disabled_skill_types=dst_arg,
            )
            stats.modifiers_synced += 1

    # 6. Sync live runtime entity state, battle_started, ready_queue & staged inserts
    if sync_modifiers:
        _stage_director = getattr(py_sim, "_stage_director", None)
        _stage_runner = getattr(_stage_director, "runner", None) if _stage_director is not None else None
        _port = getattr(py_sim, "port", None)
        for ent in getattr(py_sim, "entities", ()):
            raw_hp = getattr(ent, "current_hp", 0.0)
            raw_en = getattr(ent, "energy", 0.0)
            raw_tg = getattr(ent, "current_toughness", 0.0)
            raw_dist = getattr(ent, "distance_remaining", 10000.0)
            raw_sh = getattr(ent, "shield", 0.0)
            raw_locks = getattr(ent, "_locked_hp_thresholds", None)
            locks_dict = (
                {str(k): float(v) for k, v in raw_locks.items()}
                if isinstance(raw_locks, dict) and raw_locks
                else {}
            )
            if _stage_runner is not None:
                try:
                    _mrs = _stage_runner.get_enemy_state(str(ent.name))
                    _lhr = getattr(_mrs, "lock_hp_ratio", None)
                    if _lhr is not None and float(_lhr) > 0.0:
                        _max_hp = (
                            float(_port.max_hp(str(ent.name)))
                            if _port is not None
                            else float(getattr(ent, "max_hp", 0.0) or 0.0)
                        )
                        if _max_hp > 0.0:
                            locks_dict["__lock_hp_stage__"] = max(1.0, _max_hp * float(_lhr))
                except KeyError:
                    pass
            locks_arg = locks_dict if locks_dict else None
            raw_bw = getattr(ent, "_base_weaknesses", None)
            bw_arg = [str(w) for w in raw_bw] if raw_bw is not None else None
            raw_pw = getattr(ent, "_protected_weaknesses", None)
            pw_arg = [str(w) for w in raw_pw] if raw_pw else None
            raw_bdr = getattr(ent, "_base_damage_res", None)
            bdr_arg = (
                {str(k): float(v) for k, v in raw_bdr.items()}
                if isinstance(raw_bdr, dict)
                else None
            )
            rsim.set_entity_runtime_state(
                name=str(ent.name),
                current_hp=0.0 if raw_hp is None else float(raw_hp),
                energy=0.0 if raw_en is None else float(raw_en),
                current_toughness=0.0 if raw_tg is None else float(raw_tg),
                is_broken=bool(getattr(ent, "is_broken", False)),
                distance_remaining=10000.0 if raw_dist is None else float(raw_dist),
                shield=0.0 if raw_sh is None else float(raw_sh),
                locked_hp_thresholds=locks_arg,
                max_red_stance=float(getattr(ent, "max_red_stance", 0.0) or 0.0),
                current_red_stance=float(getattr(ent, "current_red_stance", 0.0) or 0.0),
                red_stance_count=int(getattr(ent, "red_stance_count", 0) or 0),
                base_red_stance_count=int(getattr(ent, "base_red_stance_count", 0) or 0),
                red_stance_active=bool(getattr(ent, "red_stance_active", False)),
                base_weaknesses=bw_arg,
                protected_weaknesses=pw_arg,
                base_damage_res=bdr_arg,
                toughness_locked=bool(getattr(ent, "toughness_locked", False)),
                current_stance_count=int(getattr(ent, "current_stance_count", 1) or 0),
                max_stance_count=max(1, int(getattr(ent, "max_stance_count", 1) or 1)),
            )
        rsim.set_battle_started(bool(getattr(py_sim, "battle_started", False)))
        ready_q = [str(n) for n in (getattr(py_sim, "_ready_queue", None) or ())]
        natural_due = [str(n) for n in (getattr(py_sim, "_natural_due_names", None) or ())]
        rsim.sync_ready_queue(ready_q, natural_due)
        rsim.seed_property_watches()
        hp_shared = getattr(getattr(py_sim, "vm_runtime", None), "hp_shared_groups", None)
        if hp_shared:
            rsim.set_hp_shared_groups({str(k): str(v) for k, v in hp_shared.items()})
        boost_pts = getattr(getattr(py_sim, "vm_runtime", None), "entity_boost_points", None)
        if boost_pts:
            rsim.set_entity_boost_points({str(k): float(v) for k, v in boost_pts.items()})
        named_tgts = getattr(getattr(py_sim, "vm_runtime", None), "named_targets", None)
        if named_tgts:
            rsim.set_named_targets({str(k): [str(x) for x in v] for k, v in named_tgts.items() if v})
        sk_prop_ovs = getattr(getattr(py_sim, "vm_runtime", None), "skill_property_overrides", None)
        if sk_prop_ovs:
            rsim.set_skill_property_overrides({
                str(owner): [
                    (
                        str(ov.get("SkillName", "") or ""),
                        str(ov.get("PropertyType", "") or ""),
                        str(ov.get("OperatorType", "Set") or "Set"),
                        float(ov.get("Value", 0.0) or 0.0),
                        bool(ov.get("Persistent", False)),
                    )
                    for ov in ov_list
                    if isinstance(ov, dict)
                ]
                for owner, ov_list in sk_prop_ovs.items()
                if ov_list
            })
        sched = getattr(py_sim, "scheduler", None)
        if sched is not None:
            for intent in getattr(sched, "_staging_intents", None) or ():
                caster = str(getattr(intent, "actor_id", "") or getattr(intent, "caster_name", "") or "")
                ab = str(getattr(intent, "name", "") or getattr(intent, "ability_name", "") or "")
                prio = str(getattr(intent, "priority_key", "") or getattr(intent, "priority", "Normal") or "Normal")
                cat_obj = getattr(intent, "category", None)
                cat_name = str(getattr(cat_obj, "name", cat_obj) or "FOLLOW_UP")
                kind_obj = getattr(intent, "action_kind", None)
                kind_name = str(getattr(kind_obj, "name", kind_obj) or "SKILL")
                cb_obj = getattr(intent, "callback", None)
                cb_name = str(getattr(cb_obj, "__name__", "") or "")
                if caster and ab:
                    if cat_name == "AUTO_SKILL" or cb_name == "_run_avatar_insert_action":
                        rsim.schedule_insert_action(
                            caster,
                            ab,
                            action_kind=kind_name,
                            category=cat_name,
                            target_ids=[],
                        )
                    else:
                        _load_ability_recursive(ab)
                        sk_t = str(getattr(intent, "skill_type", "") or "FollowUp")
                        atk_t = str(getattr(intent, "skill_type", "") or "Insert")
                        rsim.schedule_insert_ability(
                            caster,
                            ab,
                            target_ids=[],
                            priority_key=prio,
                            dynamic_values=getattr(intent, "dynamic_values", None),
                            custom_strings=getattr(intent, "custom_strings", None),
                            skill_type=sk_t,
                            attack_type=atk_t,
                            category=cat_name,
                        )

    if loader is not None and hasattr(rsim, "set_character_id_groups"):
        loader.get_character_id_group("")
        raw_groups = getattr(loader, "_character_id_groups", None) or {}
        if raw_groups:
            rsim.set_character_id_groups(
                {str(k): [int(x) for x in v] for k, v in raw_groups.items()}
            )

    if hasattr(rsim, "set_maze_buff_abilities"):
        from simulator.vm.stage_data_loader import StageDataLoader

        sdl = getattr(rt, "_cached_stage_loader", None) if rt is not None else None
        if sdl is None:
            sdl = StageDataLoader(load_textmap=False)
            if rt is not None:
                setattr(rt, "_cached_stage_loader", sdl)
        mb_rows = sdl._try_read_excel_json("MazeBuff.json") or ()
        amb_rows = sdl._try_read_excel_json("AvatarMazeBuff.json") or ()
        mb_lookup: Dict[int, Tuple[str, List[float]]] = {}
        for row in amb_rows:
            if not isinstance(row, Mapping):
                continue
            rid = int(row.get("ID") or 0)
            ab_key = str(row.get("InBattleBindingKey") or "")
            if rid <= 0 or not ab_key:
                continue
            if rid not in mb_lookup or int(row.get("Lv") or 0) == 1:
                params = [
                    float(p.get("Value", 0.0)) if isinstance(p, Mapping) else float(p)
                    for p in (row.get("ParamList") or ())
                ]
                mb_lookup[rid] = (ab_key, params)
        for row in mb_rows:
            if not isinstance(row, Mapping):
                continue
            rid = int(row.get("ID") or 0)
            ab_key = str(row.get("InBattleBindingKey") or "")
            if rid <= 0 or not ab_key:
                continue
            params = [
                float(p.get("Value", 0.0)) if isinstance(p, Mapping) else float(p)
                for p in (row.get("ParamList") or ())
            ]
            mb_lookup[rid] = (ab_key, params)

        # Discover any MazeBuff IDs referenced in loaded abilities / global templates
        # (e.g. ShowBattleCardBuffSelection) and recursively load their InBattleBindingKey abilities.
        referenced_mb_ids: Set[int] = set()
        has_card_buff_sel = False

        def _scan_for_card_buff(obj: Any) -> None:
            nonlocal has_card_buff_sel
            if isinstance(obj, Mapping):
                if obj.get("$type") == "RPG.GameCore.ShowBattleCardBuffSelection":
                    has_card_buff_sel = True
                v = obj.get("Value")
                if isinstance(v, (int, float)) and not isinstance(v, bool):
                    iv = int(v)
                    if iv == v and iv in mb_lookup:
                        referenced_mb_ids.add(iv)
                for x in obj.values():
                    if isinstance(x, (Mapping, list, tuple)):
                        _scan_for_card_buff(x)
            elif isinstance(obj, (list, tuple)):
                for x in obj:
                    if isinstance(x, (Mapping, list, tuple)):
                        _scan_for_card_buff(x)

        if loader is not None:
            for t_name in loaded_gtpls:
                t_obj = (getattr(loader, "_global_tpl_by_name", None) or {}).get(t_name)
                if t_obj is not None:
                    _scan_for_card_buff(t_obj)
            for ab_name in list(loaded_abilities):
                ab_obj = loader.get_ability(ab_name)
                if ab_obj is not None:
                    _scan_for_card_buff(ab_obj)

        if has_card_buff_sel and loader is not None:
            for rid in referenced_mb_ids:
                ab_key, _params = mb_lookup[rid]
                _load_ability_recursive(ab_key)

        mb_entries: List[Tuple[int, List[Tuple[str, List[float]]]]] = [
            (rid, [(ab_key, params)])
            for rid, (ab_key, params) in mb_lookup.items()
            if ab_key in loaded_abilities
        ]
        if mb_entries:
            rsim.set_maze_buff_abilities(mb_entries)

    if hasattr(rsim, "set_common_skill_pools") and loader is not None:
        referenced_pools: Set[str] = set()

        def _scan_for_common_pools(obj: Any) -> None:
            if isinstance(obj, Mapping):
                if obj.get("$type") == "EOCFKGFAPHJ":
                    pn = str(obj.get("MBDAKKKPKCG") or "")
                    if pn:
                        referenced_pools.add(pn)
                for x in obj.values():
                    if isinstance(x, (Mapping, list, tuple)):
                        _scan_for_common_pools(x)
            elif isinstance(obj, (list, tuple)):
                for x in obj:
                    if isinstance(x, (Mapping, list, tuple)):
                        _scan_for_common_pools(x)

        for t_name in loaded_gtpls:
            t_obj = (getattr(loader, "_global_tpl_by_name", None) or {}).get(t_name)
            if t_obj is not None:
                _scan_for_common_pools(t_obj)
        for ab_name in list(loaded_abilities):
            ab_obj = loader.get_ability(ab_name)
            if ab_obj is not None:
                _scan_for_common_pools(ab_obj)
        for m_doc in list(loaded_gmod_docs.values()):
            _scan_for_common_pools(m_doc)

        if referenced_pools:
            pools_out: Dict[str, List[Dict[str, Any]]] = {}
            for pn in sorted(referenced_pools):
                pool = loader.get_common_skill_pool(pn, strict=False)
                if not isinstance(pool, Mapping):
                    continue
                defs: List[Dict[str, Any]] = []
                for sk_entry in (pool.get("SkillList") or ()):
                    if not isinstance(sk_entry, Mapping):
                        continue
                    cfg = sk_entry.get("Config") or {}
                    sk_ab = sk_entry.get("SkillAbility") or {}
                    sk_name = str(cfg.get("Name") or sk_ab.get("Skill") or sk_entry.get("Name") or "")
                    if not sk_name:
                        continue
                    entry_ab = str(cfg.get("EntryAbility") or sk_entry.get("EntryAbility") or "")
                    ab_list = [str(a) for a in (sk_ab.get("AbilityList") or sk_entry.get("AbilityList") or ()) if a]
                    if not entry_ab and ab_list:
                        entry_ab = ab_list[0]
                    if entry_ab:
                        _load_ability_recursive(entry_ab)
                    for ab_nm in ab_list:
                        _load_ability_recursive(ab_nm)
                    t_info = cfg.get("TargetInfo") or sk_entry.get("TargetInfo") or {}
                    t_type = str(t_info.get("TargetType") or "") if isinstance(t_info, Mapping) else ""
                    defs.append({
                        "skill_id": int(sk_entry.get("SkillID") or 0),
                        "skill_name": sk_name,
                        "skill_type": str(cfg.get("SkillType") or sk_entry.get("SkillType") or "Ultra"),
                        "entry_ability": entry_ab,
                        "ability_list": ab_list,
                        "target_type": t_type,
                        "usable_conditions": list(cfg.get("UsableConditions") or sk_entry.get("UsableConditions") or ()),
                    })
                if defs:
                    pools_out[pn] = defs
            if pools_out:
                rsim.set_common_skill_pools(json.dumps(pools_out, ensure_ascii=False))

    return rsim, stats


def build_v2_case_pair(
    log_filename: str,
    *,
    root_dir: Optional[str] = None,
    crit_mode: str = "always",
    sync_modifiers: bool = True,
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
    py_sim.crit_mode = crit_mode
    rust_sim, export_stats = export_sim_to_rust(
        py_sim,
        crit_mode=crit_mode,
        auto_ult=False,
        sync_modifiers=sync_modifiers,
    )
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


def verify_live_stat_parity(py_sim: Any, rust_sim: hsr_kernel.TurnSimulator) -> Dict[str, Any]:
    """Compare live post-init dynamic stats (including all active VM Modifiers) between Python and Rust."""
    from simulator.status import StatType

    mismatches: List[str] = []
    checked = 0
    port = py_sim.port
    stat_pairs = [
        ("SPEED", StatType.SPEED, lambda e: float(e.speed)),
        ("ATK_BASE", StatType.ATK_BASE, lambda e: float(e.atk)),
        ("DEF", StatType.DEF, lambda e: float(e.defense)),
        ("MAX_HP_PERCENT", StatType.MAX_HP_PERCENT, lambda e: float(port.max_hp(e.name))),
        ("CRIT_RATE", StatType.CRIT_RATE, lambda e: float(e.crit_rate)),
        ("CRIT_DMG", StatType.CRIT_DMG, lambda e: float(e.crit_dmg)),
        ("BREAK_EFFECT", StatType.BREAK_EFFECT, lambda e: float(port.stat(e.name, StatType.BREAK_EFFECT))),
        ("ERR", StatType.ERR, lambda e: float(port.stat(e.name, StatType.ERR))),
        ("ELATION", StatType.ELATION, lambda e: float(port.stat(e.name, StatType.ELATION))),
        ("DMG_BOOST", StatType.DMG_BOOST, lambda e: float(port.stat(e.name, StatType.DMG_BOOST))),
        ("RES_PEN", StatType.RES_PEN, lambda e: float(port.stat(e.name, StatType.RES_PEN))),
        ("VULNERABILITY", StatType.VULNERABILITY, lambda e: float(port.stat(e.name, StatType.VULNERABILITY))),
    ]
    for ent in getattr(py_sim, "entities", ()):
        for st_name, _st_enum, py_fn in stat_pairs:
            py_val = py_fn(ent)
            rs_val = float(rust_sim.entity_stat(ent.name, st_name))
            checked += 1
            if abs(py_val - rs_val) > 1e-5 * max(1.0, abs(py_val)):
                mismatches.append(f"{ent.name}.{st_name}: py={py_val:.6f} vs rs={rs_val:.6f}")
    return {"checked": checked, "mismatches": mismatches}


def verify_bridge_invariants(py_sim: Any, rust_sim: hsr_kernel.TurnSimulator) -> Dict[str, Any]:
    """Bidirectional t=0 bridge invariant check: roster, HP/energy/toughness/distance, SP/AV, modifiers, and live stats."""
    from collections import Counter

    mismatches: List[str] = []
    py_names = [e.name for e in getattr(py_sim, "entities", ())] 
    rs_names = list(rust_sim.entity_names())
    if py_names != rs_names:
        mismatches.append(f"roster: py={py_names} vs rs={rs_names}")

    py_sp = int(getattr(getattr(py_sim, "sp", None), "current_sp", 0))
    rs_sp = int(rust_sim.current_sp)
    if py_sp != rs_sp:
        mismatches.append(f"world.SP: py={py_sp} vs rs={rs_sp}")

    py_av = float(getattr(py_sim, "current_av", 0.0))
    rs_av = float(rust_sim.current_av)
    if abs(py_av - rs_av) > 1e-6:
        mismatches.append(f"world.AV: py={py_av:.6f} vs rs={rs_av:.6f}")

    me = getattr(getattr(py_sim, "vm_runtime", None), "modifier_engine", None)
    for ent in getattr(py_sim, "entities", ()):
        st = rust_sim.entity_state(ent.name)
        if st is None:
            mismatches.append(f"{ent.name}: missing in rust_sim")
            continue
        rs_hp, rs_en, rs_tgh, rs_dist, rs_brk = st
        for field, pv, rv in (
            ("current_hp", float(ent.current_hp), float(rs_hp)),
            ("energy", float(getattr(ent, "energy", 0.0)), float(rs_en)),
            ("current_toughness", float(getattr(ent, "current_toughness", 0.0)), float(rs_tgh)),
            ("distance_remaining", float(getattr(ent, "distance_remaining", 0.0)), float(rs_dist)),
        ):
            if abs(pv - rv) > 1e-4 * max(1.0, abs(pv)):
                mismatches.append(f"{ent.name}.{field}: py={pv:.6f} vs rs={rv:.6f}")
        if bool(getattr(ent, "is_broken", False)) != bool(rs_brk):
            mismatches.append(f"{ent.name}.is_broken: py={ent.is_broken} vs rs={rs_brk}")
        if me is not None:
            py_mods = Counter(
                m.name for m in me.get_modifiers(ent.name) if not getattr(m, "_destroyed", False)
            )
            rs_mods = Counter(rust_sim.entity_modifiers(ent.name))
            if py_mods != rs_mods:
                only_py = dict(py_mods - rs_mods)
                only_rs = dict(rs_mods - py_mods)
                mismatches.append(f"{ent.name}.modifiers: only_py={only_py} only_rs={only_rs}")

    stat_res = verify_live_stat_parity(py_sim, rust_sim)
    mismatches.extend(stat_res.get("mismatches", []))
    return {"checked_entities": len(py_names), "checked_stats": stat_res.get("checked", 0), "mismatches": mismatches}
