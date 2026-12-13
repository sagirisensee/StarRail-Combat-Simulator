# coding: utf-8
"""快速诊断工具：并排对照官方战斗日志 (GT) 与 ConfigAbility VM (SIM) 的逐回合差异与事件时间线。

用法示例:
  # 1) 汇总单场或多场日志的对账误差与首处分叉
  python scripts/diff_log_turn.py battle_logs/battle_20261122_232910.jsonl --extra-maze-buffs 3031359
  python scripts/diff_log_turn.py battle_logs/battle_20261122_233304.jsonl battle_logs/battle_20261122_233727.jsonl

  # 2) 按指定 AV 切片并打印 GT vs SIM 并排时间线（默认自动以 av + 0.5 早停以加速调试）
  python scripts/diff_log_turn.py battle_logs/battle_20261122_232910.jsonl --extra-maze-buffs 3031359 --av 47.87 --timeline
"""

from __future__ import annotations

import argparse
import json
import pathlib
import sys
from typing import Any, Dict, List, Mapping, Optional, Sequence, Tuple

ROOT = pathlib.Path(__file__).resolve().parent.parent
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from simulator.db.character_db import CharacterDB
from simulator.events import (
    ActionExecuteEvent,
    BattleEvent,
    DamageAppliedEvent,
    EnemyDefeatedEvent,
    HealAppliedEvent,
    TurnBeginEvent,
    WeaknessBreakEvent,
)
from simulator.vm.loader import GameDataLoader
from simulator.vm.reconcile.golden_cases import GOLDEN_CASES_BY_LOG
from simulator.vm.reconcile.metadata import extract_log_metadata
from simulator.vm.reconcile.models import DEFAULT_CHAR_DB_PATH, load_optional_char_db, LogMetadata, ReconcileReport
from simulator.vm.reconcile.runner import reconcile_log


def _parse_extra_buffs(raw: Optional[str]) -> Tuple[int, ...]:
    if not raw:
        return ()
    return tuple(int(x.strip()) for x in raw.split(",") if x.strip())


def _capture_init_snapshot(sim: Any) -> Dict[str, Any]:
    """捕获关卡初始化完成时（Pre-Tech 与 Post-Enter 收敛后）的阶段、Elation 与 __LEVEL__ 作用域状态。"""
    director = getattr(sim, "_stage_director", None)
    rt = getattr(sim, "vm_runtime", None)
    bs = getattr(director, "bootstrap_state", None) if director is not None else None
    level_dyn: Dict[str, Dict[int, float]] = {}
    if rt is not None:
        for (eid, ab), d in sorted(getattr(rt, "equip_dynamics", {}).items()):
            if eid == "__LEVEL__" and d:
                level_dyn[str(ab)] = dict(d)
    return {
        "phases": list(getattr(bs, "completed_phases", ()) or ()),
        "elation_mounted": bool(getattr(bs, "elation_mounted", False)),
        "elation_mount_phase": str(getattr(bs, "elation_mount_phase", "") or ""),
        "elation_trigger_reason": str(getattr(bs, "elation_trigger_reason", "") or ""),
        "active_wave0_ability": str(
            getattr(bs, "active_wave0_ability", None)
            or getattr(director, "_active_wave_ability", "")
            or ""
        ),
        "mounted_affixes": list(getattr(bs, "mounted_affix_abilities", ()) or ()),
        "mounted_be_abilities": list(getattr(bs, "mounted_battle_event_abilities", ()) or ()),
        "level_ability_dynamics": level_dyn,
        "enemy_dists": [
            f"{e.name}:spd={float(getattr(e, 'speed', 0.0) or 0.0):.2f},dist={float(getattr(e, 'distance_remaining', 0.0) or 0.0):.1f}"
            for e in getattr(sim, "entities", ())
            if getattr(e, "is_enemy", False) and not getattr(e, "is_countdown", False)
        ],
        "enemies": [
            e.name
            for e in getattr(sim, "entities", ())
            if getattr(e, "is_enemy", False) and not getattr(e, "is_countdown", False)
        ],
        "battle_events": [
            e.name
            for e in getattr(sim, "entities", ())
            if getattr(e, "is_battle_event", False)
        ],
        "ready_queue": list(getattr(sim, "_ready_queue", ()) or ()),
        "allies": [
            {
                "name": e.name,
                "is_memosprite": bool(getattr(e, "is_memosprite", False)),
                "hp": float(getattr(e, "current_hp", 0.0) or 0.0),
                "max_hp": (
                    float(sim.port.max_hp(e.name))
                    if hasattr(sim, "port")
                    else float(getattr(e, "max_hp", 0.0) or 0.0)
                ),
                "speed": float(getattr(e, "speed", 0.0) or 0.0),
                "dist": float(getattr(e, "distance_remaining", 0.0) or 0.0),
                "rem_av": float(getattr(e, "remaining_av", 0.0) or 0.0),
                "energy": float(getattr(e, "energy", 0.0) or 0.0),
                "max_energy": float(getattr(e, "max_energy", 0.0) or 0.0),
                "mods": (
                    [m.name for m in rt.modifier_engine.get_modifiers(e.name) if not m._destroyed]
                    if rt is not None
                    else []
                ),
            }
            for e in getattr(sim, "entities", ())
            if not getattr(e, "is_enemy", False) and not getattr(e, "is_countdown", False)
        ],
    }


def _print_init_diag(snap: Mapping[str, Any], *, verbose: bool = False) -> None:
    """打印开局阶段生命周期与 __LEVEL__ 隔离动态参数诊断。"""
    phases = snap.get("phases") or []
    el_mounted = bool(snap.get("elation_mounted", False))
    el_phase = snap.get("elation_mount_phase") or "-"
    el_reason = snap.get("elation_trigger_reason") or "-"
    w0_ab = snap.get("active_wave0_ability") or "-"
    enemies = snap.get("enemies") or []
    be_ents = snap.get("battle_events") or []
    print(
        f"  init: phases={len(phases)} elation={el_mounted}({el_phase}:{el_reason}) "
        f"w0_ab={w0_ab} w0_enemies={len(enemies)} be={be_ents}"
    )
    if verbose:
        print(f"    completed_phases={phases}")
        print(f"    mounted_affixes={snap.get('mounted_affixes') or []}")
        print(f"    mounted_be_abilities={snap.get('mounted_be_abilities') or []}")
        print(f"    w0_enemies={enemies}")
        print(f"    enemy_dists={snap.get('enemy_dists') or []}")
        print(f"    ready_queue={snap.get('ready_queue') or []}")
        for a in snap.get("allies") or ():
            sv_tag = "[SV] " if a.get("is_memosprite") else ""
            print(
                f"    ally {sv_tag}{a['name']}: hp={a['hp']:.1f}/{a['max_hp']:.1f} "
                f"spd={a['speed']:.2f} dist={a['dist']:.1f} rem_av={a['rem_av']:.2f} "
                f"ep={a['energy']:.1f}/{a['max_energy']:.1f} mods={a.get('mods') or []}"
            )
        lvl_dyn = snap.get("level_ability_dynamics") or {}
        if lvl_dyn:
            print("    __LEVEL__ ability_dynamics:")
            for ab_nm, d_map in sorted(lvl_dyn.items()):
                print(f"      {ab_nm}: {dict(sorted(d_map.items()))}")


def _print_summary(
    log_path: str,
    meta: LogMetadata,
    extra_buffs: Tuple[int, ...],
    r: ReconcileReport,
    *,
    threshold: float,
    show_dots: bool = False,
    show_actions: bool = False,
    init_snap: Optional[Mapping[str, Any]] = None,
    init_diag: bool = False,
) -> None:
    eff_buffs = tuple(dict.fromkeys((*(getattr(meta, "auto_extra_maze_buff_ids", ()) or ()), *(extra_buffs or ()))))
    v_tag = f" | schema=v{int(getattr(meta, 'schema_version', 2) or 2)}"
    print(
        f"=== {log_path} | stage={meta.stage_id} | team={meta.team_names} | "
        f"extra_buffs={eff_buffs} | entry={meta.entry_element}:{meta.entry_toughness} leader={meta.team_leader_name}{v_tag} ==="
    )
    print(
        f"  turn={r.turn_matched}/{r.turn_total}  ult={r.ult_matched}/{r.ult_total}  "
        f"sp={r.sp_granted}  ult_e={r.ult_energy_granted:.2f}  "
        f"mem={r.memoria_granted}  pres={r.presence_grants}  forced={r.forced_or_failed}  "
        f"nc={sorted(r.non_crits)}"
    )
    print(f"  total_err={r.total_err * 100:.6f}%  max_turn_err={r.max_turn_err * 100:.6f}%")
    dot_diffs = getattr(r, "dot_diffs", ()) or ()
    gt_dot_total = sum(dd.gt_total for dd in dot_diffs)
    sim_dot_total = sum(dd.sim_total for dd in dot_diffs)
    print(
        f"  gt_total={r.golden_total_damage:13.2f}  sim_total={r.sim_total_damage:13.2f}  "
        f"gt_dot_total={gt_dot_total:13.2f}  sim_dot_total={sim_dot_total:13.2f}  "
        f"dot_diff={sim_dot_total - gt_dot_total:+13.2f}"
    )
    if init_snap is not None:
        _print_init_diag(init_snap, verbose=init_diag)
    if r.enemy_hit_mismatches:
        print(f"  enemy_hit_mismatches ({len(r.enemy_hit_mismatches)}):")
        for m in r.enemy_hit_mismatches:
            print(f"    av={m.av:.2f} {m.enemy_name} log={m.log_hits} sim={m.sim_hits} skill={m.skill_key}")
    else:
        print("  enemy_hit_mismatches: []")
    if getattr(r, "forced_spirit_details", None):
        print(f"  forced_spirit_details ({len(r.forced_spirit_details)}):")
        for fdet in r.forced_spirit_details:
            print(f"    {fdet}")
    if getattr(r, "non_crit_details", None):
        print(f"  non_crit_details ({len(r.non_crit_details)}):")
        for det in r.non_crit_details:
            print(f"    {det}")
    for td in r.turn_diffs:
        mark = "OK " if td.err <= threshold else "ERR"
        print(f"  [{mark}] av={td.av:6.2f}  gt={td.gt_total:13.2f}  sim={td.sim_total:13.2f}  err={td.err * 100:9.6f}%  atk={td.attackers}")
        if td.err > threshold:
            for k, (gv, sv) in td.breakdown.items():
                ratio_s = f"{sv / gv:.6f}x" if gv > 0 else ("inf" if sv > 0 else "1.0x")
                print(f"        {k:<22s} gt={gv:13.2f}  sim={sv:13.2f}  sim/gt={ratio_s}")
            for k, (gv, sv) in (getattr(td, "ability_breakdown", None) or {}).items():
                ab_err = (abs(sv - gv) / gv) if gv > 0.0 else (1.0 if sv > 0.0 else 0.0)
                if ab_err > threshold:
                    ratio_s = f"{sv / gv:.6f}x" if gv > 0 else ("inf" if sv > 0 else "1.0x")
                    print(f"        [AB] {k:<38s} gt={gv:13.2f}  sim={sv:13.2f}  sim/gt={ratio_s}")
            for ad in (getattr(r, "action_diffs", None) or ()):
                if abs(ad.av - td.av) <= 1e-6:
                    a_mark = "OK " if ad.err <= threshold else "ERR"
                    print(
                        f"        [ACT:{a_mark}] gt_act={ad.gt_action_id} sim_act={ad.sim_action_id} "
                        f"hits={ad.gt_hits}/{ad.sim_hits} gt={ad.gt_total:13.2f} sim={ad.sim_total:13.2f} "
                        f"err={ad.err * 100:9.6f}% ab={ad.abilities}"
                    )
    if show_actions:
        print("  --- Action summary by (AV, action_id) ---")
        for ad in (getattr(r, "action_diffs", None) or ()):
            mark = "OK " if ad.err <= threshold else "ERR"
            print(
                f"  [{mark}] av={ad.av:6.2f}  gt_act={str(ad.gt_action_id):<4s}  sim_act={str(ad.sim_action_id):<4s}  "
                f"hits={ad.gt_hits:>2d}/{ad.sim_hits:<2d}  gt={ad.gt_total:13.2f}  sim={ad.sim_total:13.2f}  "
                f"err={ad.err * 100:9.6f}%  ab={ad.abilities}"
            )
    if show_dots:
        print("  --- DoT summary by AV ---")
        for dd in dot_diffs:
            mark = "OK " if dd.err <= threshold else "ERR"
            print(
                f"  [{mark}] av={dd.av:6.2f}  gt={dd.gt_total:13.2f}  sim={dd.sim_total:13.2f}  "
                f"err={dd.err * 100:9.6f}%  atk={dd.attackers}"
            )
            if dd.err > threshold:
                for k, (gv, sv) in dd.breakdown.items():
                    ratio_s = f"{sv / gv:.6f}x" if gv > 0 else ("inf" if sv > 0 else "1.0x")
                    print(
                        f"        {k:<22s} gt={gv:13.2f}  sim={sv:13.2f}  sim/gt={ratio_s}  diff={sv - gv:+13.2f}"
                    )


def _print_gt_timeline(
    log_path: str,
    target_av: float,
    window: float,
    *,
    show_energy: bool = False,
    emit: bool = True,
    gt_hits_out: Optional[List[Tuple[int, float, str, str, float, str]]] = None,
) -> None:
    if emit:
        print(f"\n--- GT TIMELINE ({log_path}, av={target_av:.2f} +- {window:.2f}) ---")
    uid_names: Dict[int, str] = {}
    battle_started = False
    cur_av = 0.0
    cur_skill = ""
    tot_dmg = 0.0
    lines = pathlib.Path(log_path).read_text(encoding="utf-8").splitlines()
    for idx, line in enumerate(lines, 1):
        rec = json.loads(line)
        ev = rec.get("event")
        d = rec.get("data", {})
        if ev == "OnSetBattleLineup":
            for av_info in d.get("avatars") or ():
                if isinstance(av_info, dict):
                    u = int(av_info.get("id", 0) or 0)
                    if u > 0:
                        uid_names[u] = str(av_info.get("name", f"UID_{u}"))
        elif ev == "OnInitializeEnemy":
            en = d.get("enemy", {})
            uid = int(en.get("uid", 0) or 0)
            uid_names[uid] = str(en.get("name", f"UID_{uid}"))
        elif ev == "OnBattleBegin":
            battle_started = True
            for av_info in d.get("avatars", []):
                uid_names[int(av_info.get("uid", 0) or 0)] = str(av_info.get("name", ""))
            for av_info in d.get("team") or ():
                if isinstance(av_info, dict):
                    u = int(av_info.get("uid", 0) or 0)
                    if u > 0:
                        uid_names[u] = str(av_info.get("name", f"UID_{u}"))
            for en_info in d.get("wave0_enemies") or ():
                if isinstance(en_info, dict):
                    u = int(en_info.get("uid", 0) or 0)
                    if u > 0:
                        uid_names[u] = str(en_info.get("name", f"UID_{u}"))
        if ev == "OnTurnBegin":
            battle_started = True
            cur_av = float(d.get("action_value", cur_av))
        if abs(cur_av - target_av) > window:
            continue
        if ev == "OnTurnBegin":
            owner = d.get("turn_owner") or {}
            uid = int(owner.get("uid", 0) or 0)
            if emit:
                print(f"  L{idx:4d} [TURN ] av={cur_av:6.2f} team={owner.get('team')} uid={uid} ({uid_names.get(uid, '')})")
        elif ev == "OnInitializeEnemy":
            en = d.get("enemy", {})
            uid = int(en.get("uid", 0) or 0)
            hp = ((en.get("base_stats") or {}).get("properties") or {}).get("MaxHP", 0.0)
            if emit:
                print(f"  L{idx:4d} [SPAWN] av={cur_av:6.2f} uid={uid} {en.get('name')} max_hp={hp:.2f}")
        elif ev == "OnCast":
            caster = d.get("caster", {})
            sk = d.get("skill", {})
            uid = int(caster.get("uid", 0) or 0)
            if emit:
                print(f"  L{idx:4d} [CAST ] av={cur_av:6.2f} uid={uid} ({uid_names.get(uid, '')}) skill={sk.get('name') or sk.get('id')}")
        elif ev == "OnUseSkill":
            avt = d.get("avatar", {})
            sk = d.get("skill", {})
            uid = int(avt.get("uid", 0) or 0)
            sname = sk.get("name") or sk.get("skill_config_id")
            sid = sk.get("skill_config_id", "")
            stype = sk.get("type", "")
            aid = d.get("action_id")
            cur_skill = f"{sname}({sid})"
            if emit:
                sel = d.get("selected_target")
                sel_suffix = ""
                if isinstance(sel, dict) and (sel.get("uid") or sel.get("name")):
                    s_uid = int(sel.get("uid", 0) or 0)
                    s_nm = str(sel.get("name") or uid_names.get(s_uid, s_uid))
                    sel_suffix = f" sel={s_nm}({s_uid})"
                act_s = f" act={aid}" if aid is not None else ""
                atk_nm = str(avt.get("name") or uid_names.get(uid, ""))
                print(f"  L{idx:4d} [SKILL] av={cur_av:6.2f} uid={uid} ({atk_nm}){act_s} skill={sname} ({sid}) [{stype}]{sel_suffix}")
        elif ev == "OnModifierResist":
            if emit:
                r_atk = d.get("attacker") or {}
                r_tgt = d.get("target") or {}
                atk_nm = str(r_atk.get("name") or uid_names.get(int(r_atk.get("uid", 0) or 0), ""))
                tgt_nm = str(r_tgt.get("name") or uid_names.get(int(r_tgt.get("uid", 0) or 0), ""))
                print(f"  L{idx:4d} [RESIS] av={cur_av:6.2f} {atk_nm} -> {tgt_nm}")
        elif ev in ("OnModifierAdd", "OnModifierStack"):
            if emit:
                m_cast = d.get("caster") or {}
                m_own = d.get("owner") or {}
                cast_nm = str(m_cast.get("name") or uid_names.get(int(m_cast.get("uid", 0) or 0), "-"))
                own_nm = str(m_own.get("name") or uid_names.get(int(m_own.get("uid", 0) or 0), "-"))
                m_name = str(d.get("modifier_name") or "")
                m_layer = int(d.get("layer", 0) or 0)
                m_life = int(d.get("life", 0) or 0)
                bflags = [str(f) for f in (d.get("behavior_flags") or ()) if f]
                flg_s = f" flags={','.join(bflags)}" if bflags else ""
                tag_s = "MOD+ " if ev == "OnModifierAdd" else "MOD* "
                print(f"  L{idx:4d} [{tag_s}] av={cur_av:6.2f} {cast_nm} -> {own_nm} {m_name} layer={m_layer} life={m_life}{flg_s}")
        elif ev == "OnDamage":
            att = d.get("attacker", {})
            uid = int(att.get("uid", 0) or 0)
            dmg = float(d.get("damage", 0.0) or 0.0)
            ov = float(d.get("overkill_damage", 0.0) or 0.0)
            tp = str(d.get("type", ""))
            atk_name = str(att.get("name") or uid_names.get(uid, uid))
            tgt = d.get("target") or {}
            tgt_uid = int(tgt.get("uid", 0) or 0) if isinstance(tgt, dict) else 0
            tgt_name = str(tgt.get("name") or uid_names.get(tgt_uid, str(tgt_uid))) if isinstance(tgt, dict) else ""
            aid = d.get("action_id")
            atk_id = d.get("attack_id")
            hit_id = d.get("hit_id")
            depth = d.get("hit_depth")
            parent_hit = d.get("parent_hit_id")
            ab_name = str(d.get("ability_name") or "")
            mod_name = str(d.get("modifier_name") or "")
            tel_s = ""
            if aid is not None:
                tel_s = f"act={aid}"
                if atk_id is not None:
                    tel_s += f"/{atk_id}"
                    if hit_id is not None:
                        tel_s += f"/{hit_id}"
                if depth or parent_hit:
                    tel_s += f"(d={depth}<-{parent_hit})"
            if (
                battle_started
                and att.get("team") == "Player"
                and att.get("entity_type") not in ("BattleEvent", "LevelEntity")
                and tp != "DoT"
            ):
                tot_dmg += dmg
                if gt_hits_out is not None:
                    lbl_parts = [p for p in (tel_s, cur_skill, f"ab={ab_name}" if ab_name else "", f"-> {tgt_name}" if tgt_name else "") if p]
                    gt_hits_out.append((idx, cur_av, atk_name, tp, dmg, " ".join(lbl_parts)))
            if emit:
                extra_parts: List[str] = []
                if tel_s:
                    extra_parts.append(tel_s)
                if isinstance(tgt, dict) and (tgt.get("uid") or tgt.get("name")):
                    extra_parts.append(f"-> {tgt_name}")
                if "is_crit" in d and d.get("is_crit") is not None:
                    extra_parts.append(f"crit={'Y' if d.get('is_crit') else 'N'}")
                if ab_name:
                    extra_parts.append(f"ab={ab_name}")
                if mod_name:
                    extra_parts.append(f"mod={mod_name}")
                f_type = d.get("formula_type")
                if f_type:
                    extra_parts.append(f"[{f_type}]")
                suffix = (" " + " ".join(extra_parts)) if extra_parts else ""
                print(f"  L{idx:4d} [DMG  ] av={cur_av:6.2f} {atk_name}:{tp:<10s} dmg={dmg:12.2f} overkill={ov:10.2f}{suffix}")
        elif ev == "OnStatChange":
            prop = d.get("property", {})
            ptype = prop.get("type")
            pval = float(prop.get("value", 0.0) or 0.0)
            ent = d.get("entity", {})
            uid = int(ent.get("uid", 0) or 0)
            if ent.get("team") == "Enemy" and ptype == "CurrentHP" and pval == 0.0:
                if emit:
                    print(f"  L{idx:4d} [DEAD ] av={cur_av:6.2f} uid={uid} ({uid_names.get(uid, '')})")
            elif ent.get("team") == "Enemy" and ptype == "ActionDelay" and abs(pval) < 1e-6:
                if emit:
                    print(f"  L{idx:4d} [AA=0 ] av={cur_av:6.2f} uid={uid} ({uid_names.get(uid, '')})")
            elif show_energy and ent.get("team") == "Player" and ptype == "CurrentSP":
                if emit:
                    print(f"  L{idx:4d} [EN   ] av={cur_av:6.2f} uid={uid} ({uid_names.get(uid, '')}) sp={pval:.4f}")
    if emit:
        print(f"  => GT window player non-DoT total = {tot_dmg:,.2f}")


_DYN_LABELS: Dict[int, str] = {
    -73730091: "Skill11_Item_TotalCount",
    -941553793: "Skill11_Shoot_TotalCount",
    -81689998: "Skill11_Item_LeftCount",
    -177294026: "Skill11_Shoot_LeftCount",
    1309589169: "MDF_Item1ExtraDamage",
    615588639: "MDF_TempDamage",
    471034802: "Skill11P2",
    -1999440872: "Skill11P0",
    -1868838668: "Skill11P4",
    1324597429: "Skill03P4_mult",
    -775542811: "Skill03P2_shootPct",
    1681150302: "ShootHitSplit",
    350671164: "CurrentItem",
    -419053556: "Item1Chance",
    -419154903: "Item2Chance",
    -419121078: "Item3Chance",
    1414305234: "CurScore",
}


def _attach_sim_timeline_recorder(
    sim: Any,
    target_av: float,
    window: float,
    lines_out: List[str],
    tot_dmg_out: List[float],
    *,
    dump_mods: bool = False,
    dump_dynamics: bool = False,
    dump_dirty: bool = False,
    show_energy: bool = False,
    sim_hits_out: Optional[List[Tuple[int, float, str, str, float, str, str]]] = None,
) -> None:
    sim._timeline_diag_energy = bool(show_energy)
    seen_enemies = {e.name for e in sim.entities if getattr(e, "is_enemy", False)}
    dumped_mods = [False]
    dumped_dirty = [False]
    last_dyn: Dict[str, Dict[str, float]] = {}
    cur_subact = [""]

    def _dump_active_mods(av_val: float) -> None:
        if dumped_mods[0]:
            return
        dumped_mods[0] = True
        rt = getattr(sim, "vm_runtime", None)
        me = getattr(rt, "modifier_engine", None) if rt is not None else None
        if me is None:
            return
        for e in sim.entities:
            if getattr(e, "is_countdown", False):
                continue
            mods = me.get_modifiers(e.name)
            m_strs = []
            for m in mods:
                if m._destroyed:
                    continue
                props_s = ", ".join(f"{k}={v:.4g}" for k, v in sorted(m.properties.items()) if abs(float(v)) > 1e-9)
                m_strs.append(f"{m.name}(c={m.caster_id},L={m.layer},{props_s})")
            lines_out.append(f"  [MODS  ] av={av_val:6.2f} {e.name}: " + (" | ".join(m_strs) if m_strs else "(none)"))

    def _check_spawns(av_val: float) -> None:
        if abs(av_val - target_av) > window:
            seen_enemies.update(e.name for e in sim.entities if getattr(e, "is_enemy", False))
            return
        for e in sim.entities:
            if getattr(e, "is_enemy", False) and e.name not in seen_enemies:
                seen_enemies.add(e.name)
                lines_out.append(
                    f"  [SPAWN] av={av_val:6.2f} {e.name} hp={getattr(e, 'current_hp', 0.0):.2f} dist={getattr(e, 'distance_remaining', 0.0):.2f}"
                )

    def _on_ev(ev: BattleEvent) -> None:
        av_val = float(getattr(sim, "current_av", 0.0) or 0.0)
        _check_spawns(av_val)
        if abs(av_val - target_av) > window:
            return
        if dump_mods:
            _dump_active_mods(av_val)
        if dump_dirty and not dumped_dirty[0]:
            dumped_dirty[0] = True
            rt_dirty = getattr(sim, "vm_runtime", None)
            me_dirty = getattr(rt_dirty, "modifier_engine", None) if rt_dirty is not None else None
            if me_dirty is not None:
                names = [e.name for e in sim.entities if not getattr(e, "is_countdown", False)]
                lines_out.append(f"  [DIRTY ] av={av_val:6.2f} " + me_dirty.format_dirty_hp_diag(names))
            _divw = getattr(sim, "_vm_tpl_dyn_writes", None)
            if _divw:
                _items = [
                    f"{_DYN_LABELS.get(int(_h), str(_h))}x{_v[0]}@{_v[1]}"
                    for _h, _v in sorted(_divw.items(), key=lambda kv: -kv[1][0])[:12]
                ]
                lines_out.append(f"  [TPLDYN] av={av_val:6.2f} " + ", ".join(_items))
            runner_lock = None
            for _attr in ("_stage_runner", "_stage_director"):
                _cand = getattr(sim, _attr, None)
                if _cand is not None and hasattr(_cand, "get_enemy_state"):
                    runner_lock = _cand
                    break
            if runner_lock is not None:
                for _e in sim.entities:
                    if not getattr(_e, "is_enemy", False):
                        continue
                    try:
                        _mrs = runner_lock.get_enemy_state(_e.name)
                    except Exception:
                        continue
                    _lk = getattr(_mrs, "lock_hp_ratio", None)
                    if _lk is not None:
                        lines_out.append(
                            f"  [LOCKHP] av={av_val:6.2f} {_e.name} floor_ratio={float(_lk):.6f} "
                            f"hp={float(getattr(_e, 'current_hp', 0.0)):.1f} max={float(getattr(_e, 'max_hp', 0.0)):.1f} "
                            f"ent_lock={float(getattr(_e, 'hp_lock_ratio', 0.0) or 0.0):.6f}"
                        )
        if dump_dynamics:
            rt_dyn = getattr(sim, "vm_runtime", None)
            if rt_dyn is not None:
                for ent in sim.entities:
                    if getattr(ent, "is_countdown", False):
                        continue
                    dyn = getattr(rt_dyn, "entity_dynamics", {}).get(ent.name) or {}
                    labeled = {name: float(dyn[h]) for h, name in _DYN_LABELS.items() if h in dyn}
                    if labeled and labeled != last_dyn.get(ent.name):
                        last_dyn[ent.name] = dict(labeled)
                        lines_out.append(
                            f"  [DYN  ] av={av_val:6.2f} {ent.name}: "
                            + ", ".join(f"{k}={v:.4g}" for k, v in labeled.items())
                        )
        if isinstance(ev, TurnBeginEvent):
            _tb_ent = sim.get_entity(ev.actor_name)
            _tb_s = ""
            if _tb_ent is not None:
                _tb_s = (
                    f" spd={float(getattr(_tb_ent, 'speed', 0.0) or 0.0):.2f}"
                    f" dist={float(getattr(_tb_ent, 'distance_remaining', 0.0) or 0.0):.1f}"
                    f" cur_av={float(getattr(sim, 'current_av', 0.0) or 0.0):.4f}"
                )
            lines_out.append(f"  [TURN ] av={av_val:6.2f} actor={ev.actor_name}{_tb_s}")
        elif isinstance(ev, ActionExecuteEvent):
            kind = getattr(ev.action_kind, "name", str(ev.action_kind))
            ev_aid = int(getattr(ev, "action_id", 0) or 0)
            act_s = f" act={ev_aid}" if ev_aid > 0 else ""
            lines_out.append(f"  [ACT  ] av={av_val:6.2f} {ev.actor_name}{act_s} kind={kind} name={ev.action_type}")
        elif isinstance(ev, EnemyDefeatedEvent):
            lines_out.append(f"  [DEAD ] av={av_val:6.2f} {ev.target_name} (by {ev.attacker_name})")
        elif isinstance(ev, HealAppliedEvent):
            lines_out.append(f"  [HEAL ] av={av_val:6.2f} {ev.source_name} -> {ev.target_name} amt={ev.amount:.2f}")
        elif isinstance(ev, WeaknessBreakEvent):
            lines_out.append(
                f"  [BREAK] av={av_val:6.2f} {ev.breaker_name} -> {ev.target_name} elem={ev.element} dmg={ev.break_damage:.2f}"
            )
        elif isinstance(ev, DamageAppliedEvent):
            dtype = getattr(ev.damage_type, "value", str(ev.damage_type))
            atk_ent = sim.get_entity(ev.attacker_name)
            if atk_ent is not None and not getattr(atk_ent, "is_enemy", False) and dtype != "DoT":
                tot_dmg_out[0] += float(ev.damage)
            bd = getattr(ev, "breakdown", None)
            bd_str = ""
            if bd is not None:
                red = float(getattr(bd, "reduction_mult", 1.0) or 1.0)
                bar = float(getattr(bd, "barrier_mult", 1.0) or 1.0)
                fat = float(getattr(bd, "fatigue_mult", 1.0) or 1.0)
                bd_str = (
                    f" base={getattr(bd, 'base_dmg', 0.0):.1f}"
                    f" bs={getattr(bd, 'base_stat', 0.0):.6g}"
                    f" pct={getattr(bd, 'skill_multiplier', 0.0):.6g}"
                    f" flat={getattr(bd, 'flat_damage', 0.0):.6g}"
                    f" dmg%={getattr(bd, 'dmg_boost_mult', 1.0):.4f}"
                    f" def={getattr(bd, 'def_mult', 1.0):.4f}"
                    f" res={getattr(bd, 'res_mult', 1.0):.4f}"
                    f" vuln={getattr(bd, 'vuln_mult', 1.0):.4f}"
                    f" crit={getattr(bd, 'crit_mult', 1.0):.4f}"
                )
                if getattr(bd, "is_elation_dmg", False):
                    bd_str += (
                        f" el={getattr(bd, 'elation_val', 0.0):.4f}"
                        f" p={getattr(bd, 'elation_point_num', 0.0):.0f}(x{getattr(bd, 'punchline_mult', 1.0):.4f})"
                        f" ex={getattr(bd, 'elation_extra_val', 0.0):.4f}"
                    )
                if abs(red - 1.0) > 1e-6:
                    bd_str += f" red={red:.4f}"
                if abs(bar - 1.0) > 1e-6:
                    bd_str += f" bar={bar:.4f}"
                if abs(fat - 1.0) > 1e-6:
                    bd_str += f" fat={fat:.4f}"
            _sp = getattr(sim, "_diag_split_info", None)
            if _sp is not None and abs(float(ev.damage)) < 1e-9:
                bd_str += (
                    f" sp[n={_sp[0]} self={float(_sp[1]):.4g} prim={float(_sp[2]):.6g}"
                    f" tpct={float(_sp[3]):.6g} hs={float(_sp[4]):.6g} eff={float(_sp[5]):.6g}]"
                )
            tgt_ent = sim.get_entity(ev.target_name)
            st_str = ""
            if tgt_ent is not None and getattr(tgt_ent, "is_enemy", False):
                max_st = float(getattr(tgt_ent, "max_toughness", 0.0) or 0.0)
                if max_st > 0.0:
                    cur_st = float(getattr(tgt_ent, "current_toughness", 0.0) or 0.0)
                    brk_s = " BRK" if getattr(tgt_ent, "is_broken", False) else ""
                    st_str = f" st={cur_st:.2f}/{max_st:.0f}{brk_s}"
            tgt_diag_str = ""
            if tgt_ent is not None:
                lk = float(getattr(tgt_ent, "hp_lock_ratio", 0.0) or 0.0)
                dr = float(getattr(tgt_ent, "damage_reduction", 0.0) or 0.0)
                if abs(lk) > 1e-9:
                    tgt_diag_str += f" lk={lk:.4f}"
                if abs(dr) > 1e-9:
                    tgt_diag_str += f" dr={dr:.4f}"
            atk_diag_str = ""
            if atk_ent is not None and getattr(atk_ent, "is_enemy", False):
                eff_atk = float(getattr(atk_ent, "atk", 0.0) or 0.0)
                base_atk = float(getattr(atk_ent, "base_atk", 0.0) or 0.0)
                if base_atk > 0.0 and abs(eff_atk - base_atk) > 1e-3:
                    pct = (eff_atk / base_atk - 1.0) * 100.0
                    atk_diag_str = f" atk={eff_atk:.1f}(base={base_atk:.1f}, {pct:+.1f}%)"
                else:
                    atk_diag_str = f" atk={eff_atk:.1f}"
            ev_aid = int(getattr(ev, "action_id", 0) or 0)
            act_s = f" act={ev_aid}" if ev_aid > 0 else ""
            dmg_ab = str(getattr(sim, "_diag_last_dmg_ability", "") or "")
            dmg_mod = str(getattr(sim, "_diag_last_dmg_modifier", "") or "")
            ab_diag_str = ""
            if dmg_ab:
                ab_diag_str += f" ab={dmg_ab}"
            if dmg_mod and dmg_mod != dmg_ab:
                ab_diag_str += f" mod={dmg_mod}"
            line_txt = (
                f"  [DMG  ] av={av_val:6.2f} {ev.attacker_name} -> {ev.target_name} "
                f"{dtype:<10s}{act_s} dmg={ev.damage:12.2f} hp={float(getattr(ev, 'target_hp_left', 0.0)):.1f} crit={ev.is_crit}{bd_str}{st_str}{tgt_diag_str}{atk_diag_str}{ab_diag_str}"
            )
            lines_out.append(line_txt)
            if (
                sim_hits_out is not None
                and atk_ent is not None
                and not getattr(atk_ent, "is_enemy", False)
                and dtype != "DoT"
            ):
                lbl_parts = [
                    p
                    for p in (
                        f"act={ev_aid}" if ev_aid > 0 else "",
                        cur_subact[0],
                        f"ab={dmg_ab}" if dmg_ab else "",
                        f"-> {ev.target_name}",
                    )
                    if p
                ]
                sim_hits_out.append(
                    (len(sim_hits_out), av_val, ev.attacker_name, dtype, float(ev.damage), " ".join(lbl_parts), bd_str + st_str)
                )

    def _on_diag(tag: str, msg: str) -> None:
        av_val = float(getattr(sim, "current_av", 0.0) or 0.0)
        if abs(av_val - target_av) <= window:
            if tag == "SUBACT":
                cur_subact[0] = msg
            lines_out.append(f"  [{tag:<6s}] av={av_val:6.2f} {msg}")

    sim.timeline_diag_cb = _on_diag
    sim.event_bus.subscribe(BattleEvent, _on_ev)


def _print_hit_diff(
    target_av: float,
    window: float,
    gt_hits: Sequence[Tuple[int, float, str, str, float, str]],
    sim_hits: Sequence[Tuple[int, float, str, str, float, str, str]],
    *,
    limit: int = 80,
) -> None:
    import difflib
    from collections import Counter

    print(f"\n--- HIT DIFF (av={target_av:.2f} +- {window:.2f}: GT hits={len(gt_hits)}, SIM hits={len(sim_hits)}) ---")
    gt_bag = Counter((tp, round(dmg, 1)) for _, _, _, tp, dmg, _ in gt_hits)
    sim_bag = Counter((tp, round(dmg, 1)) for _, _, _, tp, dmg, _, _ in sim_hits)
    for k in sorted(set(gt_bag) | set(sim_bag)):
        if gt_bag[k] != sim_bag[k]:
            print(f"  [BAG] {k[0]:<8s} dmg~{k[1]:12.1f} : GT={gt_bag[k]:3d} SIM={sim_bag[k]:3d} delta={sim_bag[k]-gt_bag[k]:+d}")

    gt_keys = [(tp, int(round(dmg * 10))) for _, _, _, tp, dmg, _ in gt_hits]
    sim_keys = [(tp, int(round(dmg * 10))) for _, _, _, tp, dmg, _, _ in sim_hits]
    sm = difflib.SequenceMatcher(None, gt_keys, sim_keys, autojunk=False)
    shown = 0
    mismatched_ops = 0
    for tag, i1, i2, j1, j2 in sm.get_opcodes():
        if tag == "equal":
            continue
        mismatched_ops += 1
        if shown >= limit:
            continue
        gt_sum = sum(gt_hits[i][4] for i in range(i1, i2))
        sim_sum = sum(sim_hits[j][4] for j in range(j1, j2))
        print(f"  @@ {tag.upper()} GT[{i1}:{i2}](sum={gt_sum:.2f}) vs SIM[{j1}:{j2}](sum={sim_sum:.2f}, diff={sim_sum-gt_sum:+.2f}) @@")
        for i in range(i1, i2):
            if shown >= limit:
                break
            gl, _, _, gtp, gdmg, glbl = gt_hits[i]
            print(f"    - GT[{i:3d}] (L{gl}) {gtp:<8s} {gdmg:12.2f} [{glbl}]")
            shown += 1
        for j in range(j1, j2):
            if shown >= limit:
                break
            _, _, satk, stp, sdmg, slbl, sdet = sim_hits[j]
            print(f"    + SIM[{j:3d}]         {stp:<8s} {sdmg:12.2f} [{slbl}]{sdet}")
            shown += 1
    print(f"  => Diff blocks = {mismatched_ops} (delta count SIM-GT = {len(sim_hits) - len(gt_hits):+d})")


def _print_sim_timeline_block(log_path: str, target_av: float, window: float, lines: Sequence[str], tot_dmg: float) -> None:
    print(f"\n--- SIM TIMELINE ({log_path}, av={target_av:.2f} +- {window:.2f}) ---")
    for line in lines:
        print(line)
    print(f"  => SIM window player non-DoT total = {tot_dmg:,.2f}")


def _parse_init_ep(raw: Optional[str]) -> Optional[Dict[str, float]]:
    if not raw:
        return None
    out: Dict[str, float] = {}
    for item in raw.split(","):
        item = item.strip()
        if not item or ":" not in item:
            continue
        k, v = item.split(":", 1)
        out[k.strip()] = float(v.strip())
    return out or None


def _parse_tech_users(raw: Optional[str], meta: LogMetadata) -> Optional[Tuple[str, ...]]:
    if raw is None:
        return None
    uid_to_name = dict(zip(meta.team_uids, meta.team_names))
    out: List[str] = []
    for item in raw.split(","):
        item = item.strip()
        if not item:
            continue
        if item.isdigit() and int(item) in uid_to_name:
            out.append(uid_to_name[int(item)])
        else:
            out.append(item)
    return tuple(out)


def _parse_loadouts(raw: Optional[str]) -> Optional[Dict[int, Tuple[Any, ...]]]:
    if not raw:
        return None
    out: Dict[int, Tuple[Any, ...]] = {}
    for item in raw.split(";"):
        item = item.strip()
        if not item:
            continue
        parts = item.split(":")
        uid = int(parts[0])
        eid = int(parts[1])
        lc_id = int(parts[2])
        lc_s = int(parts[3])
        relics = []
        if len(parts) > 4 and parts[4]:
            for rp in parts[4].split("+"):
                rid, cnt = rp.split("x")
                relics.append((int(rid), int(cnt)))
        out[uid] = (uid, eid, lc_id, lc_s, relics)
    return out or None


def _parse_skill_levels(raw: Optional[str]) -> Optional[Dict[int, Dict[str, int]]]:
    if not raw:
        return None
    out: Dict[int, Dict[str, int]] = {}
    for item in raw.split(";"):
        item = item.strip()
        if not item or ":" not in item:
            continue
        uid_s, kv_raw = item.split(":", 1)
        uid = int(uid_s.strip())
        kv_map: Dict[str, int] = out.setdefault(uid, {})
        for pair in kv_raw.split(","):
            pair = pair.strip()
            if not pair or "=" not in pair:
                continue
            sk_k, lv_s = pair.split("=", 1)
            kv_map[sk_k.strip()] = int(lv_s.strip())
    return out or None


def _parse_disabled_traces(raw: Optional[str]) -> Optional[Dict[int, Tuple[str, ...]]]:
    if not raw:
        return None
    out: Dict[int, Tuple[str, ...]] = {}
    for item in raw.split(";"):
        item = item.strip()
        if not item or ":" not in item:
            continue
        uid_s, keys_raw = item.split(":", 1)
        uid = int(uid_s.strip())
        keys = tuple(x.strip() for x in keys_raw.split(",") if x.strip())
        if keys:
            out[uid] = keys
    return out or None


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = argparse.ArgumentParser(description="GT vs SIM 快速诊断工具")
    parser.add_argument("logs", nargs="+", help="一个或多个 battle_logs/*.jsonl")
    parser.add_argument("--extra-maze-buffs", default="", help="逗号分隔的额外 MazeBuff ID（如 3031359）")
    parser.add_argument("--team", default="", help="逗号分隔的队伍档案名覆盖（按 1..4 号位）")
    parser.add_argument(
        "--loadouts",
        default="",
        help="覆盖配装（格式 uid:eid:lc_id:lc_s:set1xN1+set2xN2，多角色分号分隔）",
    )
    parser.add_argument(
        "--skill-levels",
        default="",
        help="覆盖角色技能等级（格式 uid:Skill01=2,Skill02=3，多角色分号分隔）",
    )
    parser.add_argument(
        "--disabled-traces",
        default="",
        help="禁用角色未解锁行迹（格式 uid:PointB3,PointB2，多角色分号分隔）",
    )
    parser.add_argument(
        "--init-ep",
        default="",
        help="覆盖进场初始能量（格式 uid_or_name:ep，逗号分隔，如 1217:108.69,1410:0）",
    )
    parser.add_argument(
        "--tech-users",
        default=None,
        help="逗号分隔的开局施放秘技角色（如 1217,1307 或 藿藿,黑天鹅）；不传默认全队",
    )
    parser.add_argument("--av", type=float, default=None, help="聚焦检查指定 AV 窗口")
    parser.add_argument("--av-window", type=float, default=0.20, help="AV 窗口半径（默认 0.20）")
    parser.add_argument("--av-budget", type=float, default=None, help="截断模拟最大 AV")
    parser.add_argument("--full", action="store_true", help="即使传了 --av 也跑完整场而不早停")
    parser.add_argument("--timeline", action="store_true", help="输出 GT 与 SIM 并排事件时间线（需配合 --av）")
    parser.add_argument("--diff-hits", action="store_true", help="逐 Hit 比对 GT 与 SIM 的玩家非 DoT 伤害（需配合 --av）")
    parser.add_argument("--energy", action="store_true", help="在 --timeline 中输出我方能量变动 [EN   ]")
    parser.add_argument("--dump-mods", action="store_true", help="在 --av 窗口首次动作时输出所有实体的激活 Modifier 与属性增量")
    parser.add_argument("--dump-dynamics", action="store_true", help="在 --av 窗口内按变化输出 Skill11/MDF 等关键动态量")
    parser.add_argument("--dump-dirty", action="store_true", help="在 --av 窗口首次动作时输出各实体 DirtyHPRatio/噬命锁定运行时状态")
    parser.add_argument("--init-diag", action="store_true", help="打印关卡开场初始化阶段、Elation 挂载原因与 __LEVEL__ 能力参数表")
    parser.add_argument("--summary", action="store_true", help="同时打印 reconcile_log 摘要")
    parser.add_argument("--dot-summary", action="store_true", help="按 AV 打印 DoT 分项对比摘要")
    parser.add_argument("--action-summary", action="store_true", help="按 (AV, action_id) 打印逐动作与 Ability 分项对比摘要")
    parser.add_argument("--threshold", type=float, default=1e-6, help="判定误差阈值（默认 1e-6 = 0.0001%%）")
    args = parser.parse_args(argv)

    extra_buffs = _parse_extra_buffs(args.extra_maze_buffs)
    team_override = [x.strip() for x in args.team.split(",") if x.strip()] or None
    loadouts_override = _parse_loadouts(args.loadouts)
    skill_levels_override = _parse_skill_levels(args.skill_levels)
    disabled_traces_override = _parse_disabled_traces(args.disabled_traces)
    init_ep_override = _parse_init_ep(args.init_ep)
    eff_budget = args.av_budget
    if eff_budget is None and args.av is not None and not args.full:
        eff_budget = args.av + max(args.av_window, 0.2) + 0.3

    char_db = load_optional_char_db(DEFAULT_CHAR_DB_PATH) if team_override else CharacterDB()
    vm_loader = GameDataLoader()

    for lp in args.logs:
        meta = extract_log_metadata(lp, db=char_db, team_override=team_override)
        show_timeline = bool(args.timeline and args.av is not None)
        show_hit_diff = bool(args.diff_hits and args.av is not None)
        sim_lines: List[str] = []
        tot_dmg = [0.0]
        gt_hits: List[Tuple[int, float, str, str, float, str]] = []
        sim_hits: List[Tuple[int, float, str, str, float, str, str]] = []
        init_snap: List[Optional[Dict[str, Any]]] = [None]
        sim_ref: List[Optional[Any]] = [None]
        if show_timeline or show_hit_diff:
            _print_gt_timeline(
                lp,
                args.av,
                args.av_window,
                show_energy=bool(args.energy),
                emit=show_timeline,
                gt_hits_out=gt_hits if show_hit_diff else None,
            )
            if show_timeline:
                for rec in meta.enemy_hits:
                    if abs(rec.av - args.av) <= args.av_window:
                        subs = (
                            f" subs={[list(sr.hit_allies) for sr in rec.sub_records]}"
                            if rec.sub_records
                            else ""
                        )
                        v2_diag = ""
                        if getattr(rec, "v2_action_id", None) is not None or rec.v2_selected_target:
                            v2_diag = f" act={rec.v2_action_id} sel={rec.v2_selected_target}"
                        print(
                            f"  [EHIT ] av={rec.av:6.2f} euid={rec.enemy_uid}({meta.enemy_uid_map.get(rec.enemy_uid, '?')}) "
                            f"hits={list(rec.hit_allies)}{v2_diag} memo={rec.first_memo_owner}{subs}"
                        )
                rt_groups: Dict[Tuple[float, int], List[int]] = {}
                for p_av, c_uid, v_uid in meta.enemy_retarget_picks:
                    if abs(p_av - args.av) <= args.av_window:
                        rt_groups.setdefault((p_av, c_uid), []).append(v_uid)
                for (p_av, c_uid), vuids in rt_groups.items():
                    vnames = [meta.enemy_uid_map.get(v, str(v)) for v in vuids]
                    print(f"  [META_RT] av={p_av:6.2f} uid={c_uid} count={len(vuids)} picks={vnames}")
                for (p_av, p_nm), enames in meta.player_enemy_targets.items():
                    if abs(p_av - args.av) <= args.av_window:
                        print(f"  [META_TGT] av={p_av:6.2f} actor={p_nm} targets={enames}")
                for d_av, d_sid, d_stype, d_msg in meta.elation_rt_diags:
                    if abs(d_av - args.av) <= args.av_window:
                        print(f"  [META_ATK_RT] av={d_av:6.2f} sid={d_sid} ({d_stype}) {d_msg}")

        def _on_sim_ready(sim: Any) -> None:
            init_snap[0] = _capture_init_snapshot(sim)
            sim_ref[0] = sim
            if args.av is not None and (show_timeline or show_hit_diff or args.dump_mods or args.dump_dynamics or args.dump_dirty):
                sim_lines.clear()
                sim_hits.clear()
                tot_dmg[0] = 0.0
                _attach_sim_timeline_recorder(
                    sim,
                    args.av,
                    args.av_window,
                    sim_lines,
                    tot_dmg,
                    dump_mods=bool(args.dump_mods),
                    dump_dynamics=bool(args.dump_dynamics),
                    dump_dirty=bool(args.dump_dirty),
                    show_energy=bool(args.energy),
                    sim_hits_out=sim_hits if show_hit_diff else None,
                )

        # 统一经 reconcile_log 运行，确保自动推断 non_crits 与 RNG overrides 始终生效
        tech_users_override = _parse_tech_users(args.tech_users, meta)
        r = reconcile_log(
            lp,
            db=char_db,
            loader=vm_loader,
            meta=meta,
            team_override=team_override,
            loadouts=loadouts_override,
            extra_maze_buff_ids=extra_buffs,
            av_budget=eff_budget,
            threshold=args.threshold,
            on_sim_ready=_on_sim_ready,
            initial_energies=init_ep_override,
            technique_users=tech_users_override,
            skill_levels_by_uid=skill_levels_override,
            disabled_traces_by_uid=disabled_traces_override,
        )
        if sim_ref[0] is not None:
            _s = sim_ref[0]
            _alive = [
                e.name
                for e in getattr(_s, "entities", ())
                if getattr(e, "is_enemy", False)
                and float(getattr(e, "current_hp", 0.0) or 0.0) > 0.0
            ]
            _wave = getattr(_s, "current_wave", None)
            if _wave is None:
                for attr in ("_stage_runner", "_stage_director"):
                    _o = getattr(_s, attr, None)
                    _wave = getattr(_o, "current_wave", None) if _o is not None else None
                    if _wave is not None:
                        break
            print(
                f"  [FINAL] sim av={float(getattr(_s, 'current_av', 0.0) or 0.0):.2f} "
                f"wave={_wave} alive_enemies={len(_alive)} {sorted(_alive)}"
            )
        if show_timeline and not args.summary and not args.dot_summary and not args.action_summary and args.init_diag and init_snap[0] is not None:
            _print_init_diag(init_snap[0], verbose=True)
        if show_timeline:
            _print_sim_timeline_block(lp, args.av, args.av_window, sim_lines, tot_dmg[0])
        elif args.av is not None and (args.dump_mods or args.dump_dynamics or args.dump_dirty):
            print(f"\n--- SIM DUMP ({lp}, av={args.av:.2f} +- {args.av_window:.2f}) ---")
            for _line in sim_lines:
                print(_line)
        if show_hit_diff:
            _print_hit_diff(args.av, args.av_window, gt_hits, sim_hits)
        if (not show_timeline and not show_hit_diff) or args.summary or args.dot_summary or args.action_summary:
            _print_summary(
                lp,
                meta,
                extra_buffs,
                r,
                threshold=args.threshold,
                show_dots=bool(args.dot_summary),
                show_actions=bool(args.action_summary),
                init_snap=init_snap[0],
                init_diag=bool(args.init_diag or args.dump_mods),
            )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
