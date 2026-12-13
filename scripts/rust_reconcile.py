#!/usr/bin/env python3
# coding: utf-8
"""Direct Rust-to-Veritas-V2-log reconciliation runner.

Drives `hsr_kernel.TurnSimulator` directly along a real Veritas V2 JSONL battle
log timeline (without stepping Python combat) and compares turn-by-turn and total
damage directly against Ground Truth (GT) log damage.
"""

from __future__ import annotations

import argparse
import os
import sys
import time
from collections import defaultdict, deque
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Set, Tuple

ROOT_DIR = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
if ROOT_DIR not in sys.path:
    sys.path.insert(0, ROOT_DIR)

from collections.abc import Mapping

from simulator.db.character_db import CharacterDB
from simulator.golden import extract_timeline, parse_golden_jsonl
from simulator.golden.parser import extract_enemy_target_plan
from simulator.vm.factory import build_vm_team
from simulator.vm.loader import GameDataLoader
from simulator.vm.reconcile.golden_cases import GOLDEN_CASES, get_golden_case
from simulator.vm.reconcile.metadata import extract_log_metadata, extract_relic_set_pairs
from simulator.vm.reconcile.auto_rng import (
    attach_retarget_shuffle_provider,
    attach_v2_rng_truth_providers,
)
from simulator.vm.reconcile.runner import build_stage_for_id
from simulator.vm.rust_bridge import export_sim_to_rust


def _build_crit_oracle_entries(
    golden: Any,
    enemy_uid_map: Dict[int, str],
) -> List[Tuple[float, str, str, str, bool]]:
    entries: List[Tuple[float, str, str, str, bool]] = []
    for t in getattr(golden, "turns", ()) or ():
        av_f = float(getattr(t, "av", 0.0))
        for d in getattr(t, "damages", ()) or ():
            dtype_raw = str(getattr(d, "damage_type", "") or "")
            if dtype_raw in ("DoT", "Break", "True"):
                continue
            if getattr(d, "formula_type", None) in ("ByBreakDamage", "ByPureDamage"):
                continue
            gt_crit = getattr(d, "is_crit", None)
            if gt_crit is None:
                continue
            atk_base = str(getattr(d, "attacker", "") or "").replace(" (忆灵)", "")
            ab_nm = str(getattr(d, "ability_name", None) or "")
            t_uid = getattr(d, "target_uid", None)
            tgt_nm = (
                str(enemy_uid_map[int(t_uid)])
                if (t_uid is not None and int(t_uid) in enemy_uid_map)
                else str(getattr(d, "target_name", None) or "")
            )
            entries.append((av_f, atk_base, ab_nm, tgt_nm, bool(gt_crit)))
    return entries


def _build_enemy_target_plan_entries(
    target_plan: Sequence[Dict[str, Any]],
    enemy_uid_map: Dict[int, str],
    enemy_hits: Sequence[Any] = (),
) -> List[Tuple[float, str, List[List[str]]]]:
    hits_by_key: Dict[Tuple[float, int], deque] = defaultdict(deque)
    for h in enemy_hits or ():
        h_av = round(float(getattr(h, "av", 0.0) or 0.0), 2)
        h_uid = int(getattr(h, "enemy_uid", 0) or 0)
        hits_by_key[(h_av, h_uid)].append(h)
    entries: List[Tuple[float, str, List[List[str]]]] = []
    for p in target_plan:
        av = float(p.get("av", 0.0))
        e_uid = p.get("enemy_uid")
        e_uid_i = int(e_uid) if e_uid is not None else 0
        actor_name = (
            str(enemy_uid_map[e_uid_i])
            if (e_uid is not None and e_uid_i in enemy_uid_map)
            else ""
        )
        subs = p.get("sub_targets") or []
        if subs:
            sub_lists = [[str(x) for x in s] for s in subs]
        elif p.get("targets"):
            sub_lists = [[str(x) for x in p["targets"]]]
        else:
            sub_lists = []
        q = hits_by_key.get((round(av, 2), e_uid_i))
        if q:
            h = q.popleft()
            sub_recs = getattr(h, "sub_records", None) or []
            if sub_recs:
                while len(sub_lists) < len(sub_recs):
                    sub_lists.append([])
                for idx, sr in enumerate(sub_recs):
                    sr_sel = getattr(sr, "v2_selected_target", None)
                    sr_v2_hits = getattr(sr, "v2_hit_targets", None) or []
                    if sr_v2_hits:
                        # V2 OnDamage hit targets are ground truth; do not let
                        # V1 SP-heuristic entries precede them (e.g. master SP
                        # gain when a memosprite was actually hit).
                        ordered: List[str] = []
                        if sr_sel:
                            ordered.append(str(sr_sel))
                        for ht in sr_v2_hits:
                            hs = str(ht)
                            if hs and hs not in ordered:
                                ordered.append(hs)
                        sub_lists[idx] = ordered
                    else:
                        if sr_sel:
                            s = str(sr_sel)
                            sub_lists[idx] = [s] + [x for x in sub_lists[idx] if x != s]
                        sr_hits = getattr(sr, "hit_allies", None) or []
                        for ht in sr_hits:
                            hs = str(ht)
                            if hs and hs not in sub_lists[idx]:
                                sub_lists[idx].append(hs)
            else:
                v2_sel = getattr(h, "v2_selected_target", None)
                h_hits = getattr(h, "v2_hit_targets", None) or []
                if h_hits:
                    ordered = []
                    if v2_sel:
                        ordered.append(str(v2_sel))
                    for ht in h_hits:
                        hs = str(ht)
                        if hs and hs not in ordered:
                            ordered.append(hs)
                    if sub_lists:
                        sub_lists[0] = ordered
                    else:
                        sub_lists = [ordered]
                elif v2_sel:
                    s = str(v2_sel)
                    if sub_lists:
                        sub_lists[0] = [s] + [x for x in sub_lists[0] if x != s]
                    else:
                        sub_lists = [[s]]
        entries.append((av, actor_name, sub_lists))
    return entries


def _resolve_turn_owner(raw_owner: str, enemy_uid_map: Dict[int, str]) -> str:
    for pfx in ("UID_", "敌人#"):
        if raw_owner.startswith(pfx) and raw_owner[len(pfx):].isdigit():
            mapped = enemy_uid_map.get(int(raw_owner[len(pfx):]))
            if mapped:
                return str(mapped)
    return raw_owner


def reconcile_rust_case(
    log_filename: str,
    *,
    verbose: bool = False,
    max_steps: int = 1600,
    av_budget_override: Optional[float] = None,
    inspect_av: Optional[float] = None,
    av_window: float = 0.05,
) -> Dict[str, Any]:
    t0 = time.perf_counter()
    log_path = os.path.join(ROOT_DIR, "battle_logs", log_filename)
    db = CharacterDB().load(os.path.join(ROOT_DIR, "data", "character_db_export.json"))
    loader = GameDataLoader()
    case = get_golden_case(log_filename)
    meta = extract_log_metadata(log_path, db=db)

    v2_pb: Dict[int, Mapping[str, Any]] = {}
    for pb in (getattr(meta, "v2_pre_battle_team", ()) or ()):
        if isinstance(pb, Mapping):
            pu = int(pb.get("uid") or 0)
            if pu > 0:
                v2_pb[pu] = pb
    v2_relics_by_uid = getattr(meta, "v2_relic_sets_by_uid", None) or {}
    effective_loadouts = case.loadouts
    if effective_loadouts is None and v2_pb:
        auto_loadouts: Dict[int, Any] = {}
        for uid_raw in meta.team_uids:
            uid_i = int(uid_raw)
            pb = v2_pb.get(uid_i)
            if not pb:
                continue
            obs_rank = int(pb.get("rank") or 0)
            raw_lc = pb.get("light_cone_id")
            obs_lc_id = int(raw_lc) if (raw_lc is not None and int(raw_lc) > 0) else None
            obs_lc_rank = int(pb.get("light_cone_rank") or 1)
            obs_relics = (
                list(v2_relics_by_uid[uid_i])
                if uid_i in v2_relics_by_uid
                else extract_relic_set_pairs(pb.get("relic_sets"))
            )
            auto_loadouts[uid_i] = (uid_i, obs_rank, obs_lc_id, obs_lc_rank, obs_relics)
        if auto_loadouts:
            effective_loadouts = auto_loadouts

    team = build_vm_team(
        [int(u) for u in meta.team_uids],
        db=db,
        loader=loader,
        loadouts=effective_loadouts,
        enhanced_avatars=meta.enhanced_avatars,
        pre_battle_panels=v2_pb or None,
        display_names=getattr(meta, "v2_avatar_names", None) or None,
    )

    def _pre_battle_rng_hook(sim_inst: Any) -> None:
        attach_retarget_shuffle_provider(sim_inst, meta)
        if meta.v2_has_modifier_stream:
            attach_v2_rng_truth_providers(sim_inst, meta)

    py_sim, _director, _mode = build_stage_for_id(
        meta.stage_id,
        team,
        technique_users=list(getattr(meta, "technique_users_from_log", ()) or ()),
        extra_maze_buff_ids=tuple(getattr(meta, "auto_extra_maze_buff_ids", ()) or ()),
        entry_element=meta.entry_element,
        entry_toughness=meta.entry_toughness,
        team_leader=meta.team_leader_name,
        initial_energies=meta.v2_pre_tech_initial_energies or None,
        pre_battle_hook=_pre_battle_rng_hook,
    )
    py_sim.crit_mode = "always"
    rust_sim, _export_stats = export_sim_to_rust(
        py_sim,
        crit_mode="always",
        auto_ult=False,
        sync_modifiers=True,
    )
    golden = parse_golden_jsonl(log_path)
    timeline = extract_timeline(log_path)
    target_plan = extract_enemy_target_plan(log_path)

    enemy_uid_map: Dict[int, str] = {
        int(k): str(v) for k, v in (getattr(meta, "enemy_uid_map", None) or {}).items()
    }
    player_actors: Set[str] = {
        e.name
        for e in getattr(py_sim, "entities", ())
        if not getattr(e, "is_enemy", False)
        and not getattr(e, "is_countdown", False)
        and not getattr(e, "is_battle_event", False)
        and not getattr(e, "is_memosprite", False)
    }
    enemy_names: Set[str] = {
        e.name for e in getattr(py_sim, "entities", ()) if getattr(e, "is_enemy", False)
    }
    enemy_names.update(enemy_uid_map.values())
    countdown_names: Set[str] = {
        e.name for e in getattr(py_sim, "entities", ()) if getattr(e, "is_countdown", False)
    }
    battle_event_names: Set[str] = {
        e.name for e in getattr(py_sim, "entities", ()) if getattr(e, "is_battle_event", False)
    }
    memosprite_names: Set[str] = {
        e.name for e in getattr(py_sim, "entities", ()) if getattr(e, "is_memosprite", False)
    }

    # Attach V2 crit oracle, enemy target plan, enemy retarget oracle, & modifier oracle
    rust_sim.set_crit_oracle(_build_crit_oracle_entries(golden, enemy_uid_map))
    rust_sim.set_enemy_target_plan(
        _build_enemy_target_plan_entries(
            target_plan, enemy_uid_map, getattr(meta, "enemy_hits", ()) or ()
        )
    )
    if hasattr(rust_sim, "set_enemy_attack_skip_plan"):
        skip_entries: List[Tuple[float, str]] = []
        for h in getattr(meta, "enemy_hits", ()) or ():
            ename = enemy_uid_map.get(int(getattr(h, "enemy_uid", 0) or 0), "")
            if (
                ename
                and not getattr(h, "v2_hit_targets", None)
                and not getattr(h, "v2_selected_target", None)
                and not getattr(h, "hit_allies", None)
            ):
                skip_entries.append((float(getattr(h, "av", 0.0)), ename))
        if skip_entries:
            rust_sim.set_enemy_attack_skip_plan(skip_entries)
    if hasattr(rust_sim, "set_enemy_windwalk_plan"):
        ww_names = [
            enemy_uid_map[int(u)]
            for u in (getattr(meta, "windwalk_enemy_uids", ()) or ())
            if int(u) in enemy_uid_map
        ]
        ww_events = [
            (float(ww_av), enemy_uid_map[int(u)])
            for (ww_av, u) in (getattr(meta, "windwalk_events", ()) or ())
            if int(u) in enemy_uid_map
        ]
        if ww_names or ww_events:
            rust_sim.set_enemy_windwalk_plan(ww_names, ww_events)
    team_uid_map: Dict[int, str] = {}
    for row in getattr(meta, "v2_pre_battle_team", ()) or ():
        if isinstance(row, Mapping):
            uid_v = row.get("uid")
            nm_v = row.get("name")
            if uid_v is not None and nm_v:
                team_uid_map[int(uid_v)] = str(nm_v)
    for k_u, v_nm in (getattr(meta, "team_uid_map", None) or {}).items():
        team_uid_map.setdefault(int(k_u), str(v_nm))
    servant_rt_indices = set(getattr(meta, "servant_retarget_indices", ()) or ())
    rt_entries: List[Tuple[float, str, str, bool]] = []
    for idx_rt, (p_av, c_uid, v_uid) in enumerate(getattr(meta, "enemy_retarget_picks", ()) or ()):
        c_name = enemy_uid_map.get(int(c_uid)) or team_uid_map.get(int(c_uid), "")
        v_name = enemy_uid_map.get(int(v_uid), "")
        if c_name and v_name:
            rt_entries.append((float(p_av), c_name, v_name, idx_rt in servant_rt_indices))
    rust_sim.set_enemy_retarget_oracle(rt_entries)
    be_rt_entries: List[Tuple[float, str]] = []
    for a_av, hits in (getattr(meta, "v2_aha_damages", None) or {}).items():
        for v_nm, _dmg in hits:
            if v_nm:
                be_rt_entries.append((float(a_av), str(v_nm)))
    for h_av, v_uid in (getattr(meta, "neutral_enemy_hp_hits", ()) or ()):
        v_nm = enemy_uid_map.get(int(v_uid), "")
        if v_nm:
            be_rt_entries.append((float(h_av), str(v_nm)))
    if be_rt_entries and hasattr(rust_sim, "set_battle_event_retarget_oracle"):
        rust_sim.set_battle_event_retarget_oracle(be_rt_entries)
    be_act_entries: List[Tuple[float, int, int, str]] = [
        (float(b_av), int(b_id), int(b_sid), str(b_tgt or ""))
        for (b_av, b_id, b_sid, b_tgt) in (getattr(meta, "battle_event_actions", ()) or ())
    ]
    if be_act_entries and hasattr(rust_sim, "set_battle_event_action_plan"):
        rust_sim.set_battle_event_action_plan(be_act_entries)
    aha_turns_meta = list(getattr(meta, "aha_turns", ()) or ())
    if aha_turns_meta and hasattr(rust_sim, "set_replay_aha_plan"):
        py_dir = getattr(py_sim, "_stage_director", None)
        has_cycle_aha = bool(getattr(py_dir, "_has_cycle_aha_extra_turn", False))
        v2_aha_bounces = getattr(meta, "v2_aha_bounces", None) or {}
        aha_plan_entries: List[Tuple[float, float, List[Tuple[str, str, bool]]]] = []
        for rec in aha_turns_meta:
            rec_av = float(rec.av)
            flp = 0.0
            if has_cycle_aha and rec_av >= 149.95:
                rem = (rec_av - 150.0) % 100.0
                if rem <= 0.05 or rem >= 99.95:
                    flp = 20.0
            raw_bounces = (
                list(rec.resolved_bounces)
                if getattr(rec, "resolved_bounces", None)
                else list(v2_aha_bounces.get(round(rec_av, 2), ()))
            )
            bounces = [(str(s), str(t), bool(is_sv)) for (s, t, is_sv) in raw_bounces]
            aha_plan_entries.append((rec_av, flp, bounces))
        rust_sim.set_replay_aha_plan(aha_plan_entries)
    rc_draws = list(getattr(meta, "random_config_draws", ()) or ())
    if rc_draws and hasattr(rust_sim, "set_random_config_oracle"):
        rc_entries = [(float(d_av), int(d_uid), int(d_br)) for (d_av, d_uid, d_br) in rc_draws]
        inv_enemy_uids = [(str(v), int(k)) for k, v in (enemy_uid_map or {}).items()]
        rust_sim.set_random_config_oracle(rc_entries, inv_enemy_uids)
    if hasattr(rust_sim, "set_random_chance_oracle"):
        rch_entries = [
            (float(c_av), int(c_uid))
            for (c_av, c_uid) in (getattr(meta, "random_chance_triggers", ()) or ())
        ]
        rust_sim.set_random_chance_oracle(True, rch_entries)
    truth_state = getattr(py_sim, "_v2_rng_truth_state", None) or {}
    used_mods_init = truth_state.get("used_mods", set())
    used_tl_init = truth_state.get("used_timeline", set())
    mod_events: List[Tuple[float, str, str, str]] = [
        (float(ev[0]), str(ev[1] or ""), str(ev[2] or ""), str(ev[3] or ""))
        for idx_ev, ev in enumerate(getattr(meta, "v2_modifier_events", ()) or ())
        if idx_ev not in used_mods_init
    ]
    rust_sim.set_v2_modifier_oracle(bool(getattr(meta, "v2_has_modifier_stream", False)), mod_events)
    if hasattr(rust_sim, "set_v2_modifier_timeline"):
        tl_entries: List[Tuple[float, bool, str, str, str, int, List[str]]] = [
            (
                float(row[1]),
                str(row[2]) == "RESIST",
                str(row[3] or ""),
                str(row[4] or ""),
                str(row[5] or ""),
                int(row[6] or 0),
                [str(fl) for fl in (row[7] or ()) if fl],
            )
            for idx_tl, row in enumerate(getattr(meta, "v2_modifier_timeline", ()) or ())
            if idx_tl not in used_tl_init
        ]
        rust_sim.set_v2_modifier_timeline(tl_entries)

    av_budget = float(getattr(golden, "final_av", 0.0) or 0.0)
    if av_budget_override is not None:
        av_budget = min(av_budget, float(av_budget_override))

    turn_indices = [idx for idx, i in enumerate(timeline) if i.kind in ("basic", "skill")]
    ult_queue: deque = deque(
        [(idx, i) for idx, i in enumerate(timeline) if i.kind in ("ult", "common_ult")]
    )
    actor_queues: Dict[str, deque] = defaultdict(deque)
    servant_queues: Dict[str, deque] = defaultdict(deque)
    for idx, i in enumerate(timeline):
        if i.kind in ("basic", "skill"):
            actor_queues[i.actor].append((idx, i))
        elif i.kind == "spirit":
            servant_queues[i.actor].append((idx, i))

    fired_master: Set[int] = set()
    turns_matched = 0
    ults_matched = 0
    ults_total = sum(1 for _, i in ult_queue if i.kind == "ult")
    turns_total = len(turn_indices)

    player_enemy_targets = getattr(meta, "player_enemy_targets", None) or {}
    servant_targets_meta = getattr(meta, "servant_targets", None) or {}
    player_enemy_cursor: Dict[Tuple[float, str], int] = {}
    servant_target_cursor: Dict[Tuple[float, str], int] = {}
    servant_master_map: Dict[str, str] = {
        e.name: str(getattr(e, "master_name", "") or "")
        for e in getattr(py_sim, "entities", ())
        if getattr(e, "is_memosprite", False)
    }

    def _resolve_targets(item: Any) -> Optional[List[str]]:
        h_uids = getattr(item, "target_uids", None)
        if enemy_uid_map and h_uids:
            mapped = [enemy_uid_map[int(u)] for u in h_uids if int(u) in enemy_uid_map]
            if mapped:
                return mapped
        raw_tids = getattr(item, "target_ids", None)
        if raw_tids:
            return [str(t) for t in raw_tids]
        key_av = round(float(getattr(item, "av", 0.0)), 2)
        actor = str(getattr(item, "actor", "") or "")
        kind = str(getattr(item, "kind", "") or "")
        if kind == "spirit":
            master_name = servant_master_map.get(actor, actor)
            for (p_av, p_name), seq in servant_targets_meta.items():
                if p_name == master_name and abs(float(p_av) - key_av) <= 0.05 and seq:
                    idx = servant_target_cursor.get((p_av, p_name), 0)
                    servant_target_cursor[(p_av, p_name)] = idx + 1
                    if idx < len(seq) and seq[idx]:
                        return [str(seq[idx])]
                    return None
        elif kind in ("basic", "skill", "ult"):
            for (p_av, p_name), enames in player_enemy_targets.items():
                if p_name == actor and abs(float(p_av) - key_av) <= 0.05 and enames:
                    cur_idx = player_enemy_cursor.get((p_av, p_name), 0)
                    player_enemy_cursor[(p_av, p_name)] = cur_idx + 1
                    return [str(enames[min(cur_idx, len(enames) - 1)])]
        return None

    pre_resolved_targets: Dict[int, Optional[List[str]]] = {
        idx: _resolve_targets(item) for idx, item in enumerate(timeline)
    }
    replay_ults = [
        (
            int(u_idx),
            float(item.av),
            str(item.actor),
            str(getattr(item, "kind", "ult") or "ult"),
            int(getattr(item, "skill_id", 0) or 0),
            _resolve_turn_owner(str(getattr(item, "turn_owner", "") or ""), enemy_uid_map),
            int(getattr(item, "turn_seq", 0) or 0),
            bool(getattr(item, "between_enemy_sub_actions", False)),
            pre_resolved_targets.get(u_idx),
        )
        for u_idx, item in ult_queue
    ]
    replay_turn_meta = [
        (
            int(t_idx),
            float(timeline[t_idx].av),
            str(timeline[t_idx].actor),
            int(getattr(timeline[t_idx], "turn_seq", 0) or 0),
        )
        for t_idx in turn_indices
    ]
    from simulator.golden.models import SERVANT_NAMES

    from simulator.core import ActionKind

    servant_skill02_ids: Dict[str, int] = {}
    _loader = getattr(py_sim, "loader", None) or loader
    if _loader is not None:
        if hasattr(_loader, "_ensure_servants"):
            _loader._ensure_servants()
        if hasattr(_loader, "_ensure_servant_skills"):
            _loader._ensure_servant_skills()
        _sv_rows = getattr(_loader, "_servants", {}) or {}
        _sv_skills = getattr(_loader, "_servant_skills", {}) or {}
        for _sv_id, _sv_row in _sv_rows.items():
            if not isinstance(_sv_row, dict):
                continue
            _sv_name = SERVANT_NAMES.get(int(_sv_id), f"Servant_{_sv_id}")
            for _sid in _sv_row.get("SkillIDList") or ():
                _sk_row = _sv_skills.get((int(_sid), 1))
                if isinstance(_sk_row, dict) and _sk_row.get("SkillTriggerKey") == "Skill02":
                    servant_skill02_ids[_sv_name] = int(_sid)
    for _ent in getattr(py_sim, "entities", ()):
        if getattr(_ent, "is_memosprite", False) and getattr(_ent, "kit", None) is not None:
            if hasattr(_ent.kit, "_has_servant_skill02") and _ent.kit._has_servant_skill02():
                try:
                    _s2_def = _ent.kit.definition(ActionKind.SKILL)
                    if _s2_def is not None and int(getattr(_s2_def, "skill_id", 0) or 0) > 0:
                        servant_skill02_ids[_ent.name] = int(_s2_def.skill_id)
                except Exception:
                    pass

    replay_actor_actions = [
        (
            int(_idx),
            float(item.av),
            str(item.actor),
            str(item.kind),
            int(getattr(item, "skill_id", 0) or 0),
            pre_resolved_targets.get(_idx),
        )
        for q in actor_queues.values()
        for _idx, item in q
    ]
    replay_servant_actions = [
        (
            int(_idx),
            float(item.av),
            str(item.actor),
            str(item.kind),
            int(getattr(item, "skill_id", 0) or 0),
            pre_resolved_targets.get(_idx),
        )
        for sq in servant_queues.values()
        for _idx, item in sq
    ]
    rust_sim.set_replay_plan(
        replay_ults,
        replay_turn_meta,
        sorted(player_actors),
        sorted(enemy_names),
        replay_actor_actions,
        replay_servant_actions,
        servant_skill02_ids,
    )
    has_break_in_log = (
        any(getattr(d, "damage_type", "") == "Break" for t in golden.turns for d in t.damages)
        or ('"type": "Break"' in Path(log_path).read_text(encoding="utf-8", errors="ignore"))
    )
    rust_sim.set_record_break_damage(has_break_in_log)

    t_sim_start = time.perf_counter()

    rust_sim.drain_scheduler()

    head_u = rust_sim.peek_replay_ult()
    if head_u is not None and head_u[1] <= 1e-4 and head_u[3] == "环境/插队":
        rust_sim.replay_fire_due_ults(False)

    steps = 0
    idle_steps = 0
    while steps < max_steps:
        cur_av_now = float(rust_sim.current_av)
        head_u = rust_sim.peek_replay_ult()
        nxt_peek = rust_sim.peek_next_actor()
        land_peek = float(rust_sim.peek_landing_av())
        has_pending_spirit_at_budget = (
            nxt_peek is not None
            and nxt_peek not in player_actors
            and nxt_peek not in enemy_names
            and nxt_peek not in countdown_names
            and land_peek <= av_budget + 1e-4
        )
        if not (
            cur_av_now <= av_budget
            or (
                cur_av_now <= av_budget + 1e-4
                and (
                    rust_sim.replay_turns_matched() < len(turn_indices)
                    or (head_u is not None and head_u[1] <= av_budget)
                    or has_pending_spirit_at_budget
                )
            )
        ):
            break
        steps += 1
        if rust_sim.current_turn_entity() is None:
            while True:
                now0 = float(rust_sim.current_av)
                land_av = float(rust_sim.peek_landing_av())
                ult_av: Optional[float] = None
                head_u = rust_sim.peek_replay_ult()
                if head_u is not None:
                    cand_ult = float(head_u[1])
                    if now0 < cand_ult <= land_av and cand_ult <= av_budget + 1e-4:
                        nxt = rust_sim.peek_next_actor()
                        blocked_enemy = (
                            cand_ult >= land_av - 0.25
                            and nxt is not None
                            and (
                                nxt in enemy_names
                                or nxt in countdown_names
                                or nxt in battle_event_names
                                or nxt.startswith("BattleEvent_")
                            )
                        )
                        cand_turn_owner = str(head_u[3] or "")
                        blocked_player_owner = (
                            cand_ult >= land_av - 0.25
                            and nxt is not None
                            and nxt not in enemy_names
                            and nxt not in countdown_names
                            and nxt not in battle_event_names
                            and not nxt.startswith("BattleEvent_")
                            and cand_turn_owner == nxt
                        )
                        head_u_at_cand = rust_sim.peek_replay_ult(cand_ult)
                        is_blocked_at_cand = bool(head_u_at_cand[4]) if head_u_at_cand is not None else False
                        if not blocked_enemy and not blocked_player_owner and not (cand_ult >= land_av - 0.25 and is_blocked_at_cand):
                            ult_av = cand_ult
                aha_av: Optional[float] = (
                    rust_sim.peek_next_aha_av(now0, land_av)
                    if hasattr(rust_sim, "peek_next_aha_av")
                    else None
                )
                if aha_av is not None and aha_av > av_budget + 1e-4:
                    aha_av = None
                if ult_av is None and aha_av is None:
                    break
                if aha_av is not None and (ult_av is None or aha_av <= ult_av + 1e-6):
                    rust_sim.advance_clock(aha_av - now0)
                    rust_sim.fire_due_aha_turns()
                    rust_sim.replay_fire_due_ults(False)
                else:
                    assert ult_av is not None
                    rust_sim.advance_clock(ult_av - now0)
                    if hasattr(rust_sim, "fire_due_aha_turns"):
                        rust_sim.fire_due_aha_turns()
                    rust_sim.replay_fire_due_ults(False)

        nxt = rust_sim.peek_next_actor()
        now_b = float(rust_sim.current_av)
        head_u = rust_sim.peek_replay_ult()
        if not (
            head_u is not None
            and abs(float(head_u[1]) - now_b) < 0.25
            and head_u[3] != "环境/插队"
            and nxt is not None
            and (
                nxt in enemy_names
                or nxt in countdown_names
                or (
                    nxt not in battle_event_names
                    and not nxt.startswith("BattleEvent_")
                    and str(head_u[3] or "") == nxt
                )
            )
        ):
            rust_sim.replay_fire_due_ults(False)

        if rust_sim.current_turn_entity() is None and float(rust_sim.peek_landing_av()) > av_budget + 1e-4:
            break

        actor_name = rust_sim.advance_to_next_turn()
        if actor_name is None:
            idle_steps += 1
            if idle_steps > 50:
                break
            continue
        idle_steps = 0

        head_u = rust_sim.peek_replay_ult()
        if (
            float(rust_sim.current_av) < 1e-4
            or (
                actor_name not in enemy_names
                and head_u is not None
                and head_u[3] == actor_name
            )
        ):
            rust_sim.replay_fire_due_ults(False)

        override: Optional[str] = None
        target_ids: Optional[List[str]] = None
        if actor_name not in enemy_names and actor_name not in countdown_names:
            dec = rust_sim.pop_replay_actor_decision(actor_name, False)
            if dec is not None:
                override, target_ids = dec
            elif (
                actor_name in player_actors
                and float(rust_sim.current_av) >= av_budget - 1e-4
                and int(rust_sim.replay_turns_matched()) >= len(turn_indices)
            ):
                break

        rust_sim.execute_current_turn(override, target_ids)
        if hasattr(rust_sim, "fire_due_aha_turns"):
            rust_sim.fire_due_aha_turns()
        rust_sim.replay_fire_due_ults(False)

    # Drain any remaining due ults at end of budget
    rust_sim.replay_drain_remaining_ults(av_budget)
    ults_matched = int(rust_sim.replay_ults_matched())
    turns_matched = int(rust_sim.replay_turns_matched())

    t_sim_end = time.perf_counter()

    # Compare GT non-DoT damage vs Rust non-DoT player-side damage
    gt_by_av: Dict[float, float] = {}
    gt_total = 0.0
    for t in golden.turns:
        if av_budget_override is not None and float(t.av) > av_budget + 1e-4:
            continue
        av_k = round(float(t.av), 2)
        for d in t.damages:
            if d.damage_type == "DoT":
                continue
            gt_by_av[av_k] = gt_by_av.get(av_k, 0.0) + float(d.damage)
            gt_total += float(d.damage)

    rs_by_av: Dict[float, float] = {}
    rs_total = 0.0
    all_rs_records = rust_sim.damage_log_records_full()
    for av, atk, tgt, ab, elem, stype, dmg, _tough, _crit, is_dot in all_rs_records:
        if av_budget_override is not None and float(av) > av_budget + 1e-4:
            continue
        if atk in enemy_names or atk in countdown_names or atk in battle_event_names or atk.startswith("BattleEvent_"):
            continue
        if is_dot or stype == "DoT":
            continue
        av_k = round(float(av), 2)
        rs_by_av[av_k] = rs_by_av.get(av_k, 0.0) + float(dmg)
        rs_total += float(dmg)

    tot_err = abs(rs_total - gt_total) / gt_total if gt_total > 0.0 else 0.0
    all_avs = sorted(set(gt_by_av.keys()) | set(rs_by_av.keys()))
    max_turn_err = 0.0
    diff_rows: List[Tuple[float, float, float, float]] = []
    for av_k in all_avs:
        gd = gt_by_av.get(av_k, 0.0)
        sd = rs_by_av.get(av_k, 0.0)
        err = (abs(sd - gd) / gd) if gd > 0.0 else (1.0 if sd > 0.0 else 0.0)
        max_turn_err = max(max_turn_err, err)
        if err > 1e-6 or verbose:
            diff_rows.append((av_k, gd, sd, err))

    unhandled_raw = (
        dict(rust_sim.unhandled_task_counts())
        if hasattr(rust_sim, "unhandled_task_counts")
        else {}
    )
    unhandled_tasks = sorted(
        ((k, int(v)) for k, v in unhandled_raw.items() if int(v) > 0),
        key=lambda kv: (-kv[1], kv[0]),
    )

    inspect_gt: List[Dict[str, Any]] = []
    inspect_rs: List[Dict[str, Any]] = []
    if inspect_av is not None:
        for t in golden.turns:
            if abs(float(t.av) - float(inspect_av)) > av_window:
                continue
            for d in t.damages:
                if d.damage_type == "DoT":
                    continue
                inspect_gt.append(
                    {
                        "av": float(t.av),
                        "actor": str(getattr(d, "attacker", "") or getattr(t, "actor", "")),
                        "target": str(getattr(d, "target", "") or ""),
                        "skill": str(getattr(d, "skill_name", "") or getattr(d, "damage_type", "")),
                        "damage": float(d.damage),
                        "is_crit": bool(getattr(d, "is_crit", False)),
                    }
                )
        if hasattr(rust_sim, "damage_diag_records"):
            for rec in rust_sim.damage_diag_records(float(inspect_av), float(av_window)):
                if (
                    rec.actor in enemy_names
                    or rec.actor in countdown_names
                    or rec.actor in battle_event_names
                    or rec.actor.startswith("BattleEvent_")
                ):
                    continue
                if rec.is_dot or rec.skill_type == "DoT":
                    continue
                inspect_rs.append(
                    {
                        "av": float(rec.av),
                        "actor": str(rec.actor),
                        "target": str(rec.target),
                        "ability": str(rec.ability),
                        "skill_type": str(rec.skill_type),
                        "base": float(rec.base),
                        "dmg_boost": float(rec.dmg_boost),
                        "def_mult": float(rec.def_mult),
                        "res_mult": float(rec.res_mult),
                        "vuln_mult": float(rec.vuln_mult),
                        "dmg_red": float(rec.dmg_red),
                        "broken": float(rec.broken),
                        "crit": float(rec.crit),
                        "is_crit": bool(rec.is_crit),
                        "final_dmg": float(rec.final_dmg),
                        "punchline_mult": float(rec.punchline_mult),
                        "elation_point_num": float(rec.elation_point_num),
                        "def_shred": float(rec.def_shred),
                        "eff_res": float(rec.eff_res),
                    }
                )

    res = {
        "log": log_filename,
        "stage_id": meta.stage_id,
        "gt_total": gt_total,
        "rs_total": rs_total,
        "tot_err": tot_err,
        "max_turn_err": max_turn_err,
        "turns_matched": turns_matched,
        "turns_total": turns_total,
        "ults_matched": ults_matched,
        "ults_total": ults_total,
        "av_budget": av_budget,
        "rs_final_av": float(rust_sim.current_av),
        "sim_ms": (t_sim_end - t_sim_start) * 1000.0,
        "total_s": time.perf_counter() - t0,
        "diff_rows": diff_rows,
        "unhandled_tasks": unhandled_tasks,
        "inspect_gt": inspect_gt,
        "inspect_rs": inspect_rs,
    }
    if verbose:
        res["rs_records"] = all_rs_records
    return res

def main() -> int:
    parser = argparse.ArgumentParser(description="Direct Rust-to-V2-log reconciliation runner")
    parser.add_argument("case", nargs="?", default=None, help="Log filename or substring (default: first golden case)")
    parser.add_argument("--all", action="store_true", help="Run all golden cases")
    parser.add_argument("-v", "--verbose", action="store_true", help="Print per-AV details")
    parser.add_argument("--av-budget", type=float, default=None, help="Truncate simulation & GT comparison at this AV")
    parser.add_argument("--av", type=float, default=None, help="Inspect per-hit multiplier breakdown & GT/RS ratio at this AV")
    parser.add_argument("--av-window", type=float, default=0.05, help="AV tolerance window for --av inspection (default: 0.05)")
    args = parser.parse_args()

    if args.all:
        targets = [c.log_file for c in GOLDEN_CASES]
    elif args.case:
        matched = [c.log_file for c in GOLDEN_CASES if args.case in c.log_file or args.case in c.key]
        targets = matched if matched else [args.case]
    else:
        targets = [GOLDEN_CASES[0].log_file]

    passed = 0
    total_unhandled_types: Dict[str, int] = {}
    for idx, fn in enumerate(targets, 1):
        short = fn.replace(".jsonl", "")
        try:
            r = reconcile_rust_case(
                fn,
                verbose=args.verbose,
                av_budget_override=args.av_budget,
                inspect_av=args.av,
                av_window=args.av_window,
            )
        except Exception as exc:
            print(f"[{idx:02d}/{len(targets):02d}] ERR  {short:<26} {type(exc).__name__}: {exc}")
            continue
        ok = r["tot_err"] < 1e-6 and r["max_turn_err"] < 1e-6
        if ok:
            passed += 1
        tag = "PASS" if ok else "DIFF"
        unhandled = r.get("unhandled_tasks") or []
        unhandled_total = sum(c for _, c in unhandled)
        for k, c in unhandled:
            total_unhandled_types[k] = total_unhandled_types.get(k, 0) + c
        print(
            f"[{idx:02d}/{len(targets):02d}] {tag:<4} {short:<26} "
            f"tot_err={r['tot_err']*100:.6f}% max_turn={r['max_turn_err']*100:.6f}% "
            f"turns={r['turns_matched']}/{r['turns_total']} ults={r['ults_matched']}/{r['ults_total']} "
            f"unhandled={len(unhandled)}({unhandled_total}) sim={r['sim_ms']:.1f}ms"
        )
        if unhandled and (not args.all or args.verbose):
            top_u = ", ".join(f"{k}:{c}" for k, c in unhandled[:12])
            extra = f" (+{len(unhandled) - 12} more)" if len(unhandled) > 12 else ""
            print(f"   [unhandled] {top_u}{extra}")
        if (not ok or args.verbose) and r["diff_rows"]:
            for av_k, gd, sd, err in r["diff_rows"][:15]:
                mark = "OK" if err <= 1e-6 else "!!"
                ratio_s = f" R={gd/sd:.6f}" if sd > 0.0 and gd > 0.0 and err > 1e-6 else ""
                print(f"   {mark} av={av_k:7.2f}  GT={gd:12.2f}  RS={sd:12.2f}  err={err*100:.6f}%{ratio_s}")
            if len(r["diff_rows"]) > 15:
                print(f"   ... ({len(r['diff_rows']) - 15} more rows)")
        if args.av is not None:
            gt_hits = r.get("inspect_gt") or []
            rs_hits = r.get("inspect_rs") or []
            gt_sum = sum(h["damage"] for h in gt_hits)
            rs_sum = sum(h["final_dmg"] for h in rs_hits)
            ratio = (gt_sum / rs_sum) if rs_sum > 0.0 else float("nan")
            print(
                f"   === AV {args.av:.2f} (+/-{args.av_window:.2f}) DIAG: "
                f"GT={gt_sum:.2f} ({len(gt_hits)} hits) vs RS={rs_sum:.2f} ({len(rs_hits)} hits)  R=GT/RS={ratio:.6f} ==="
            )
            for i, h in enumerate(gt_hits):
                print(
                    f"     GT[{i:02d}] av={h['av']:.2f} {h['actor']} -> {h['target']} "
                    f"[{h['skill']}] crit={int(h['is_crit'])} dmg={h['damage']:.2f}"
                )
            for i, h in enumerate(rs_hits):
                el_s = f" punch={h['punchline_mult']:.4f}(P={h['elation_point_num']:.0f})" if h["elation_point_num"] > 0 else ""
                print(
                    f"     RS[{i:02d}] av={h['av']:.2f} {h['actor']} -> {h['target']} "
                    f"[{h['ability']}/{h['skill_type']}] dmg={h['final_dmg']:.2f} | "
                    f"base={h['base']:.2f} boost={h['dmg_boost']:.4f} def={h['def_mult']:.4f}(shred={h['def_shred']:.3f}) "
                    f"res={h['res_mult']:.4f} vuln={h['vuln_mult']:.4f} red={h['dmg_red']:.4f} "
                    f"brk={h['broken']:.2f} crit={h['crit']:.4f}({int(h['is_crit'])}){el_s}"
                )

    print(f"\nSummary: {passed}/{len(targets)} <0.0001% Rust-direct V2 GT reconciliation")
    if total_unhandled_types:
        top_all = sorted(total_unhandled_types.items(), key=lambda kv: (-kv[1], kv[0]))
        print(f"Unhandled task types across run ({len(top_all)} distinct):")
        for k, c in top_all[:20]:
            print(f"   {c:6d}  {k}")
        if len(top_all) > 20:
            print(f"   ... ({len(top_all) - 20} more)")
    return 0 if passed == len(targets) else 1


if __name__ == "__main__":
    raise SystemExit(main())
