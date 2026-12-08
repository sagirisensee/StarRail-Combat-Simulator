# coding: utf-8
"""FastAPI 后端服务：V2 日志分析/对账、自由仿真、双模搜轴 SSE、手操步进与轴文件导出。"""
from __future__ import annotations

import asyncio
from dataclasses import asdict
from datetime import datetime
import json
import os
from pathlib import Path
import queue
import threading
from typing import Any, Dict, List, Mapping, Optional, Sequence, Tuple

from fastapi import FastAPI, HTTPException, Request
from fastapi.middleware.cors import CORSMiddleware
from fastapi.responses import JSONResponse, StreamingResponse
from fastapi.staticfiles import StaticFiles

from simulator.freerun.exporter import (
    build_export_payload_from_battle,
    export_timeline_csv,
    export_timeline_json,
    export_timeline_markdown,
)
from simulator.freerun.plan import MemberPlan, PlanController, RotationPlan, UltAnchor
from simulator.freerun.rng import CritMode
from simulator.freerun.roster import MemberSpec, V2LogRoster
from simulator.freerun.runner import (
    BattleResult,
    FreeRunConfig,
    parse_enemy_retarget_overrides,
    run_battle,
)
from simulator.freerun.scoring import (
    challenge_mode_label,
    resolve_scoring_mode,
    scoring_mode_label,
)
from simulator.freerun.search import RotationSearcher, SearchOutcome, compare_outcomes, diagnose_bottlenecks
from simulator.freerun.sensitivity import HitSensitivityReport, analyze_hit_sensitivity

from server.engine_cache import (
    build_roster_from_pre_battle,
    get_engine_assets,
    get_simulation_lock,
)
from server.llm_advisor import propose_plans_via_llm
from server.log_analyzer import (
    analyze_v2_log_text,
    list_sample_logs,
    reconcile_v2_log_text,
)
from server.manual_session import run_manual_until_pause
from server.textmap import get_textmap_dict

app = FastAPI(title="Astral Axis · 星穹排轴引擎", version="1.0.0")

app.add_middleware(
    CORSMiddleware,
    allow_origins=["*"],
    allow_credentials=False,
    allow_methods=["*"],
    allow_headers=["*"],
)

LAST_OPTIMIZED_AXIS_CACHE_PATH: Optional[Path] = None


def _save_last_optimized_axis(root_dir: Path, payload: Mapping[str, Any]) -> Optional[Path]:
    """将最近一次搜轴最终保留的轴原子覆写保存至 `.cache/last_optimized_axis.json`。"""
    target = LAST_OPTIMIZED_AXIS_CACHE_PATH or (root_dir / ".cache" / "last_optimized_axis.json")
    tmp_path = target.with_suffix(".json.tmp")
    try:
        target.parent.mkdir(parents=True, exist_ok=True)
        tmp_path.write_text(
            json.dumps(payload, ensure_ascii=False, indent=2),
            encoding="utf-8",
        )
        os.replace(tmp_path, target)
        return target
    except Exception:
        try:
            if tmp_path.exists():
                tmp_path.unlink()
        except Exception:
            pass
        return None


def _action_label(action_type: str) -> str:
    s = str(action_type or "").strip()
    low = s.lower()
    if "ultimate" in low or "终结技" in s:
        return "终结技"
    if "summonmonster" in low:
        return "波次补怪"
    if "endelationtime" in low:
        return "欢愉时刻结束"
    if "powerout" in low:
        return "机制结算"
    if "deathrattle" in low:
        return "亡语触发"
    if "enterbattle" in low:
        return "入场机制"
    if "fever" in low:
        return "Fever 触发"
    if "_turn" in low and "battleevent" in low:
        return "场地倒计时"
    if low == "enemyskill":
        return "敌方行动"
    if "bpskill" in low or low == "skill" or s in ("战技", "强化战技"):
        return s if s in ("战技", "强化战技") else "战技"
    if "normal" in low or "basic" in low or s in ("普攻", "强化普攻"):
        return s if s in ("普攻", "强化普攻") else "普攻"
    if "followup" in low or "insert" in low:
        return "追加触发"
    if "servant" in low or "忆灵" in s:
        return "忆灵技"
    if "aha" in low or "elation" in low:
        return "阿哈时刻"
    return s or "行动"


def _load_sample_text(sample_file: str) -> Tuple[str, str]:
    assets = get_engine_assets()
    safe_name = Path(str(sample_file or "")).name
    if not safe_name:
        raise HTTPException(status_code=400, detail="未提供有效的样本文件名。")
    target = assets.battle_logs_dir / safe_name
    if not target.is_file():
        raise HTTPException(status_code=404, detail=f"未找到样本日志: {safe_name}")
    return target.read_text(encoding="utf-8"), safe_name


def _build_freerun_inputs(body: Mapping[str, Any]) -> Tuple[FreeRunConfig, V2LogRoster, RotationPlan, List[str]]:
    if "stage_id" not in body:
        raise ValueError("缺少 stage_id 参数。")
    stage_id = int(body["stage_id"])
    pre_battle_team = body.get("pre_battle_team") or []
    roster = build_roster_from_pre_battle(pre_battle_team, source="web")
    member_names = [
        str(pb.get("name") or f"UID_{pb.get('uid')}")
        for pb in pre_battle_team
        if isinstance(pb, Mapping)
    ]
    if not member_names:
        raise ValueError("缺少有效的 pre_battle_team 战前面板数组。")

    tech_raw = body.get("technique_users")
    tech_set = {str(x) for x in tech_raw} if isinstance(tech_raw, list) else None
    member_specs = tuple(
        MemberSpec(
            member=name,
            use_technique=(name in tech_set) if tech_set is not None else True,
        )
        for name in member_names
    )

    extra_buffs = tuple(int(x) for x in (body.get("extra_maze_buff_ids") or ()))
    crit_raw = str(body.get("crit_mode") or "expected").lower()
    crit_mode = CritMode(crit_raw) if crit_raw in ("expected", "sample", "always", "never") else CritMode.EXPECTED
    seed = int(body.get("seed") or 42)
    av_budget = float(body.get("av_budget") or 450.0)
    max_cycles_raw = body.get("max_cycles")
    max_cycles = int(max_cycles_raw) if max_cycles_raw is not None and str(max_cycles_raw).strip() != "" else None
    max_steps = int(body.get("max_steps") or 220)
    entry_element = body.get("entry_element") or None
    entry_toughness = float(body["entry_toughness"]) if body.get("entry_toughness") is not None else 10.0
    team_leader = str(body.get("team_leader") or "").strip() or None
    enemy_retarget_overrides = parse_enemy_retarget_overrides(body.get("enemy_retarget_overrides"))

    raw_plan = body.get("plan")
    plan = (
        RotationPlan.from_dict(raw_plan)
        if isinstance(raw_plan, Mapping)
        else RotationPlan.default_for_members(member_names)
    )

    cfg = FreeRunConfig(
        stage_id=stage_id,
        members=member_specs,
        extra_maze_buff_ids=extra_buffs,
        crit_mode=crit_mode,
        seed=seed,
        av_budget=av_budget,
        max_steps=max_steps,
        max_cycles=max_cycles,
        use_v2_roster=False,
        entry_element=entry_element,
        entry_toughness=entry_toughness,
        team_leader=team_leader,
        enemy_retarget_overrides=enemy_retarget_overrides,
    )
    return cfg, roster, plan, member_names


_SKILL_EFFECT_TO_SCOPE: Mapping[str, str] = {
    "AoEAttack": "all_enemies",
    "Blast": "blast",
    "SingleAttack": "single_enemy",
    "Bounce": "bounce",
}


def _map_visible_statuses(
    raw_mods: Any,
    status_dict: Mapping[str, Any],
) -> List[Dict[str, Any]]:
    if not isinstance(raw_mods, Sequence) or isinstance(raw_mods, (str, bytes)):
        return []
    dedup: Dict[str, Dict[str, Any]] = {}
    order: List[str] = []
    for m in raw_mods:
        if not isinstance(m, Mapping):
            continue
        mod_id = str(m.get("id") or m.get("name") or "").strip()
        if not mod_id:
            continue
        st = status_dict.get(mod_id)
        if not isinstance(st, Mapping):
            continue
        cname = str(st.get("name") or "").strip()
        if not cname:
            continue
        layer = int(m.get("layer") or 1)
        lt = m.get("life_time")
        lt_val = round(float(lt), 1) if lt is not None else None
        if cname in dedup:
            prev = dedup[cname]
            if layer > int(prev["layer"]):
                prev["layer"] = layer
            if lt_val is not None and (prev["life_time"] is None or lt_val > float(prev["life_time"])):
                prev["life_time"] = lt_val
            continue
        order.append(cname)
        dedup[cname] = {
            "id": mod_id,
            "name": cname,
            "type": str(st.get("type") or "Other"),
            "layer": layer,
            "life_time": lt_val,
            "caster": str(m.get("caster") or ""),
        }
    return [dedup[k] for k in order]


def _serialize_state_after(
    raw_state: Any,
    status_dict: Mapping[str, Any],
) -> Optional[Dict[str, Any]]:
    if not isinstance(raw_state, Mapping):
        return None
    allies_out: List[Dict[str, Any]] = []
    for a in raw_state.get("allies") or ():
        if not isinstance(a, Mapping):
            continue
        buffs = _map_visible_statuses(a.get("modifiers"), status_dict)
        allies_out.append(
            {
                "name": str(a.get("name") or ""),
                "avatar_id": int(a.get("avatar_id") or 0),
                "element": str(a.get("element") or "Physical"),
                "is_memosprite": bool(a.get("is_memosprite", False)),
                "master_name": a.get("master_name"),
                "alive": bool(a.get("alive", True)),
                "current_hp": round(float(a.get("current_hp") or 0.0), 1),
                "max_hp": round(float(a.get("max_hp") or 0.0), 1),
                "shield": round(float(a.get("shield") or 0.0), 1),
                "energy": round(float(a.get("energy") or 0.0), 1),
                "max_energy": round(float(a.get("max_energy") or 0.0), 1),
                "speed": round(float(a.get("speed") or 0.0), 2),
                "remaining_av": a.get("remaining_av"),
                "buff_count": len(buffs),
                "buffs": buffs,
            }
        )
    enemies_out: List[Dict[str, Any]] = []
    for e in raw_state.get("enemies") or ():
        if not isinstance(e, Mapping):
            continue
        buffs = _map_visible_statuses(e.get("modifiers"), status_dict)
        enemies_out.append(
            {
                "name": str(e.get("name") or ""),
                "is_boss": bool(e.get("is_boss", False)),
                "current_hp": round(float(e.get("current_hp") or 0.0), 1),
                "max_hp": round(float(e.get("max_hp") or 0.0), 1),
                "shield": round(float(e.get("shield") or 0.0), 1),
                "current_toughness": round(float(e.get("current_toughness") or 0.0), 1),
                "max_toughness": round(float(e.get("max_toughness") or 0.0), 1),
                "is_broken": bool(e.get("is_broken", False)),
                "buff_count": len(buffs),
                "buffs": buffs,
            }
        )
    return {
        "sp": raw_state.get("sp"),
        "max_sp": int(raw_state.get("max_sp") or 5),
        "allies": allies_out,
        "enemies": enemies_out,
    }


def _serialize_battle_result(
    res: BattleResult,
    plan: RotationPlan,
    *,
    tmap: Optional[Mapping[str, Any]] = None,
    scoring_mode: Optional[str] = None,
) -> Dict[str, Any]:
    tdict = tmap if tmap is not None else get_textmap_dict()
    skills_dict = tdict.get("skills") or {}
    statuses_dict = tdict.get("statuses") or {}
    stages_dict = tdict.get("stages") or {}
    stage_name = str((stages_dict.get(str(res.stage_id)) or {}).get("name") or f"关卡 {res.stage_id}")
    ch_mode = str(getattr(res, "challenge_mode", "Other") or "Other")
    eff_scoring = resolve_scoring_mode(scoring_mode, ch_mode)

    turn_cnt: Dict[str, int] = {}
    ult_cnt: Dict[str, int] = {}
    team_names = {mp.member for mp in plan.members}
    timeline_out: List[Dict[str, Any]] = []

    for rec in res.timeline:
        atype = str(rec.action_type or "")
        low = atype.lower()
        sk_meta = skills_dict.get(str(rec.skill_config_id)) or {} if rec.skill_config_id else {}
        sk_dict_type = str(sk_meta.get("type") or "")

        is_ult = atype.startswith("Ultimate") or "终结技" in atype or sk_dict_type == "终结技"
        is_basic_or_skill = (
            atype in ("BasicAttack", "Skill", "Basic", "Normal", "BPSkill", "普攻", "战技", "强化普攻", "强化战技")
            or atype.startswith("BasicAttack")
            or sk_dict_type in ("普攻", "战技")
        )
        is_aha = (
            "elation" in low
            or "aha" in low
            or rec.skill_config_id in (7000101, 70001)
            or "阿哈" in rec.actor_name
            or sk_dict_type == "欢愉技"
        )
        is_be = (
            is_aha
            or "BattleEvent" in rec.actor_name
            or "__LEVEL__" in rec.actor_name
            or rec.actor_name.startswith("__")
        )
        side = "system" if is_be else ("enemy" if rec.is_enemy else "ally")
        is_servant_actor = side == "ally" and bool(team_names) and rec.actor_name not in team_names

        t_idx: Optional[int] = None
        u_idx: Optional[int] = None
        if side == "ally" and not is_servant_actor:
            if is_ult:
                u_idx = ult_cnt.get(rec.actor_name, 0) + 1
                ult_cnt[rec.actor_name] = u_idx
            elif is_basic_or_skill:
                t_idx = turn_cnt.get(rec.actor_name, 0) + 1
                turn_cnt[rec.actor_name] = t_idx

        operable = bool(side == "ally" and (t_idx is not None or u_idx is not None))
        is_followup = (not operable) and (
            is_servant_actor
            or "followup" in low
            or "insert" in low
            or "servant" in low
            or "counter" in low
            or "忆灵" in atype
            or "追击" in atype
            or "追加" in atype
            or "反击" in atype
            or sk_dict_type in ("忆灵技", "忆灵天赋", "天赋", "固有行迹")
            or side == "ally"
        )

        sk_name = str(sk_meta.get("name") or _action_label(atype))
        if is_aha:
            note = "阿哈时刻"
        elif is_servant_actor or "忆灵" in atype or sk_dict_type in ("忆灵技", "忆灵天赋"):
            note = "忆灵技"
        elif side == "system":
            note = "关卡机制"
        elif is_followup and side == "ally":
            note = "自动/追击"
        else:
            note = ""

        tgts = [str(t) for t in (getattr(rec, "targets", ()) or ()) if t]
        scope = str(getattr(rec, "target_scope", "") or "")
        if not scope:
            eff_key = str(sk_meta.get("effect") or "")
            scope = _SKILL_EFFECT_TO_SCOPE.get(eff_key, "")
            if not scope and is_aha:
                scope = "all_enemies"
            elif not scope and len(tgts) == 1 and tgts[0] in team_names:
                scope = "self" if tgts[0] == rec.actor_name else "single_ally"
            elif not scope and tgts and all(t in team_names for t in tgts):
                scope = "all_allies" if len(tgts) >= 2 else "single_ally"

        dbt = {str(k): round(float(v), 2) for k, v in (getattr(rec, "damage_by_type", ()) or ())}
        dbtgt = {str(k): round(float(v), 2) for k, v in (getattr(rec, "damage_by_target", ()) or ())}
        en_changes = [dict(x) for x in (getattr(rec, "energy_changes", ()) or ())]
        state_after = _serialize_state_after(getattr(rec, "state_after", None), statuses_dict)

        timeline_out.append(
            {
                "seq": int(rec.seq),
                "av": round(float(rec.av), 2),
                "cycle": int(rec.cycle),
                "wave": int(rec.wave),
                "side": side,
                "actor": str(rec.actor_name),
                "actor_uid": None,
                "is_enemy": bool(rec.is_enemy),
                "is_ult": is_ult,
                "is_aha": is_aha,
                "is_extra": False,
                "is_followup": is_followup,
                "operable": operable,
                "action_type": atype,
                "skill_id": int(rec.skill_config_id),
                "skill_name": sk_name,
                "targets": tgts,
                "target_scope": scope,
                "damage": round(float(rec.damage), 2),
                "damage_by_type": dbt,
                "damage_by_target": dbtgt,
                "turn_index_for_actor": t_idx,
                "ult_index_for_actor": u_idx,
                "sp_after": getattr(rec, "sp_after", None),
                "sp_delta": int(getattr(rec, "sp_delta", 0) or 0),
                "energy_changes": en_changes,
                "heal_total": round(float(getattr(rec, "heal_total", 0.0) or 0.0), 1),
                "shield_total": round(float(getattr(rec, "shield_total", 0.0) or 0.0), 1),
                "state_after": state_after,
                "note": note,
            }
        )

    return {
        "meta": {
            "stage_id": int(res.stage_id),
            "stage_name": stage_name,
            "challenge_mode": ch_mode,
            "challenge_mode_label": challenge_mode_label(ch_mode),
            "scoring_mode": eff_scoring,
            "scoring_mode_label": scoring_mode_label(eff_scoring),
            "cleared": bool(res.cleared),
            "team_wiped": bool(res.team_wiped),
            "final_av": round(float(res.final_av), 2),
            "final_cycle": int(res.final_cycle),
            "moc_cycles": int(getattr(res, "moc_cycles", res.final_cycle)),
            "global_cycle": int(getattr(res, "global_cycle", res.final_cycle)),
            "final_wave_av": round(float(getattr(res, "final_wave_av", res.final_av)), 2),
            "wave_avs": [round(float(w), 2) for w in (getattr(res, "wave_avs", ()) or ())],
            "final_wave": int(res.final_wave),
            "steps": int(res.steps),
            "total_damage": round(float(res.total_damage), 2),
            "dpav": round(float(res.dpav), 2),
            "downed_count": int(res.downed_count),
            "remaining_hp_share": round(float(res.remaining_hp_share), 4),
            "hits_taken": int(res.hits_taken),
            "support_skills": int(res.support_skills),
            "turn_count": sum(1 for r in timeline_out if r["turn_index_for_actor"] is not None),
            "ult_count": sum(1 for r in timeline_out if r["is_ult"]),
            "operable_count": sum(1 for r in timeline_out if r["operable"]),
        },
        "damage_by_owner": {k: round(float(v), 2) for k, v in res.damage_by_owner.items()},
        "damage_by_type": {k: round(float(v), 2) for k, v in res.damage_by_type.items()},
        "action_counts": dict(res.action_counts),
        "ult_counts": dict(res.ult_counts),
        "timeline": timeline_out,
        "plan": plan.to_canonical_dict(),
        "diagnostics": diagnose_bottlenecks(res, plan),
    }


def _serialize_sensitivity(rep: HitSensitivityReport) -> Dict[str, Any]:
    return {
        "stage_id": int(rep.stage_id),
        "seed": int(rep.seed),
        "total_enemy_hits": int(rep.total_enemy_hits),
        "analyzed_hits": int(rep.analyzed_hits),
        "high_risk_count": len(rep.high_risk_hits()),
        "mc_runs": int(rep.mc_runs),
        "mc_crit_mode": rep.mc_crit_mode,
        "mc_clear_rate": round(float(rep.mc_clear_rate), 4) if rep.mc_clear_rate is not None else None,
        "mc_zero_cycle_rate": round(float(rep.mc_zero_cycle_rate), 4) if rep.mc_zero_cycle_rate is not None else None,
        "items": [
            {
                "hit_index": int(item.hit_index),
                "av": round(float(item.av), 2),
                "cycle": int(item.cycle),
                "wave": int(item.wave),
                "attacker_name": str(item.attacker_name),
                "baseline_target": str(item.baseline_target),
                "baseline_probability": round(float(item.baseline_probability), 4),
                "candidates": list(item.candidates),
                "risk_level": str(item.risk_level),
                "max_av_delta": round(float(item.max_av_delta), 2),
                "min_av_delta": round(float(item.min_av_delta), 2),
                "max_damage_delta": round(float(item.max_damage_delta), 2),
                "clear_rate_at_hit": round(float(item.clear_rate_at_hit), 4),
                "alternatives": [
                    {
                        "target_name": str(a.target_name),
                        "probability": round(float(a.probability), 4),
                        "cleared": bool(a.cleared),
                        "team_wiped": bool(a.team_wiped),
                        "final_av": round(float(a.final_av), 2),
                        "final_cycle": int(a.final_cycle),
                        "total_damage": round(float(a.total_damage), 2),
                        "av_delta": round(float(a.av_delta), 2),
                        "damage_delta": round(float(a.damage_delta), 2),
                        "status_changed": bool(a.status_changed),
                        "timeline_diverged": bool(a.timeline_diverged),
                    }
                    for a in item.alternatives
                ],
            }
            for item in rep.items
        ],
    }


def _outcome_dict(out: SearchOutcome) -> Dict[str, Any]:
    return {
        "cleared": bool(out.cleared),
        "downed_count": int(out.downed_count),
        "final_av": round(float(out.final_av), 2),
        "final_cycle": int(out.final_cycle),
        "moc_cycles": int(out.effective_moc_cycles),
        "final_wave_av": round(float(out.effective_final_wave_av), 2),
        "wave_avs": [round(float(w), 2) for w in (out.wave_avs or ())],
        "scoring_mode": str(out.scoring_mode or "anomaly_av"),
        "remaining_hp_share": round(float(out.remaining_hp_share), 4),
        "total_damage": round(float(out.total_damage), 2),
        "hits_taken": int(out.hits_taken),
        "support_skills": int(out.support_skills),
        "override_count": int(out.override_count),
    }


def _format_ult_anchor(anchor: Optional[UltAnchor]) -> Optional[str]:
    if anchor is None:
        return None
    if anchor.hold_never:
        return "保留不开"
    win = str(anchor.window or "after_action")
    parts = [win]
    if anchor.actor is not None:
        parts.append(f"@ {anchor.actor}")
    if anchor.action is not None:
        unit = "大" if win == "after_ultimate" else "动"
        parts.append(f"第{int(anchor.action)}{unit}")
    if anchor.wave is not None:
        parts.append(f"Wave{int(anchor.wave)}")
    return " ".join(parts)


def _compute_plan_diffs(base_plan: RotationPlan, opt_plan: RotationPlan) -> List[Dict[str, Any]]:
    diffs: List[Dict[str, Any]] = []

    def _push(member: str, field: str, label: str, before: Optional[str], after: Optional[str]) -> None:
        if before == after:
            return
        kind = "added" if before is None else ("removed" if after is None else "changed")
        diffs.append(
            {
                "member": member,
                "field": field,
                "label": label,
                "before": before,
                "after": after,
                "kind": kind,
            }
        )

    _push("全局", "aim", "敌方集火目标", base_plan.aim, opt_plan.aim)
    base_uo = " → ".join(base_plan.ult_order) if base_plan.ult_order else None
    opt_uo = " → ".join(opt_plan.ult_order) if opt_plan.ult_order else None
    _push("全局", "ult_order", "终结技释放顺序", base_uo, opt_uo)

    b_map: Dict[str, MemberPlan] = {m.member: m for m in base_plan.members}
    o_map: Dict[str, MemberPlan] = {m.member: m for m in opt_plan.members}
    all_members = list(b_map.keys()) + [m for m in o_map.keys() if m not in b_map]

    for mname in all_members:
        bm = b_map.get(mname)
        om = o_map.get(mname)
        _push(mname, "rotation", "基础循环", bm.rotation if bm else None, om.rotation if om else None)
        _push(mname, "default_target", "默认友方目标", bm.default_target if bm else None, om.default_target if om else None)

        b_au = bm.auto_ult if bm is not None else True
        o_au = om.auto_ult if om is not None else True
        if b_au != o_au:
            _push(mname, "auto_ult", "自动施放终结技", "开启" if b_au else "关闭", "开启" if o_au else "关闭")

        b_act = bm.actions if bm else {}
        o_act = om.actions if om else {}
        for k in sorted(set(b_act.keys()) | set(o_act.keys())):
            _push(mname, f"actions.{k}", f"第 {k} 动操作", b_act.get(k), o_act.get(k))

        b_tgt = bm.targets if bm else {}
        o_tgt = om.targets if om else {}
        for k in sorted(set(b_tgt.keys()) | set(o_tgt.keys())):
            _push(mname, f"targets.{k}", f"第 {k} 动目标", b_tgt.get(k), o_tgt.get(k))

        b_ut = bm.ult_targets if bm else {}
        o_ut = om.ult_targets if om else {}
        for k in sorted(set(b_ut.keys()) | set(o_ut.keys())):
            _push(mname, f"ult_targets.{k}", f"第 {k} 大目标", b_ut.get(k), o_ut.get(k))

        b_ud = bm.ult_delays if bm else {}
        o_ud = om.ult_delays if om else {}
        for k in sorted(set(b_ud.keys()) | set(o_ud.keys())):
            _push(
                mname,
                f"ult_delays.{k}",
                f"第 {k} 大延大锚点",
                _format_ult_anchor(b_ud.get(k)),
                _format_ult_anchor(o_ud.get(k)),
            )

    return diffs


def _parse_original_outcome(
    raw: Optional[Mapping[str, Any]],
    *,
    override_count: int,
    scoring_mode: str,
) -> Optional[SearchOutcome]:
    """将前端传入的原日志战绩（`session.meta`）解析为与 `SearchOutcome` 同口径的对比基准。"""
    if not isinstance(raw, Mapping):
        return None
    if raw.get("final_av") is None and raw.get("total_damage") is None:
        return None
    try:
        final_av = float(raw.get("final_av") or 0.0)
        total_damage = max(0.0, float(raw.get("total_damage") or 0.0))
    except (TypeError, ValueError):
        return None
    cleared = bool(raw.get("cleared", True))
    downed_count = max(0, int(raw.get("downed_count") or 0))
    final_cycle = int(raw.get("final_cycle") or 0)
    moc_raw = raw.get("moc_cycles")
    moc_cycles = int(moc_raw) if moc_raw is not None else int(final_cycle)
    wave_avs_raw = raw.get("wave_avs")
    wave_avs = tuple(float(x) for x in wave_avs_raw) if isinstance(wave_avs_raw, (list, tuple)) else ()
    fw_raw = raw.get("final_wave_av")
    final_wave_av = (
        float(fw_raw)
        if fw_raw is not None
        else (float(wave_avs[-1]) if wave_avs else float(final_av))
    )
    rem_raw = raw.get("remaining_hp_share")
    remaining_hp_share = (
        max(0.0, float(rem_raw))
        if rem_raw is not None
        else (0.0 if cleared else 1.0)
    )
    hits_taken = max(0, int(raw.get("hits_taken") or 0))
    support_skills = max(0, int(raw.get("support_skills") or 0))
    return SearchOutcome(
        cleared=cleared,
        downed_count=downed_count,
        final_av=final_av,
        final_cycle=final_cycle,
        remaining_hp_share=remaining_hp_share,
        total_damage=total_damage,
        hits_taken=hits_taken,
        support_skills=support_skills,
        override_count=int(override_count),
        early_stopped=False,
        final_wave_av=final_wave_av,
        wave_avs=wave_avs,
        moc_cycles=moc_cycles,
        scoring_mode=scoring_mode,
    )


def _build_optimize_summary(
    base_out: SearchOutcome,
    opt_out: SearchOutcome,
    plan_diffs: List[Dict[str, Any]],
    *,
    scoring_mode: Optional[str] = None,
    against_real_log: bool = False,
) -> Dict[str, Any]:
    eff_mode = scoring_mode or opt_out.scoring_mode or base_out.scoring_mode or "anomaly_av"
    av_delta = round(float(opt_out.final_av - base_out.final_av), 2)
    cycle_delta = int(opt_out.final_cycle - base_out.final_cycle)
    damage_delta = round(float(opt_out.total_damage - base_out.total_damage), 2)
    hits_delta = int(opt_out.hits_taken - base_out.hits_taken)
    sp_delta = int(opt_out.support_skills - base_out.support_skills)
    override_delta = int(opt_out.override_count - base_out.override_count)

    cmp = compare_outcomes(opt_out, base_out, av_epsilon=0.05, scoring_mode=eff_mode)
    ref_label = "原日志实录" if against_real_log else "原轴"

    if cmp > 0:
        losses: List[str] = []
        if base_out.cleared and not opt_out.cleared:
            losses.append("原日志已通关但新轴未通关")
        if opt_out.downed_count > base_out.downed_count:
            losses.append(f"减员多 +{opt_out.downed_count - base_out.downed_count} 人")
        if base_out.cleared and opt_out.cleared:
            if eff_mode == "moc_cycle":
                if opt_out.effective_moc_cycles > base_out.effective_moc_cycles:
                    losses.append(f"混沌轮次多 {base_out.effective_moc_cycles}T → {opt_out.effective_moc_cycles}T")
                elif opt_out.effective_final_wave_av - base_out.effective_final_wave_av > 0.05:
                    losses.append(f"末波慢 +{opt_out.effective_final_wave_av - base_out.effective_final_wave_av:.2f} AV")
                elif opt_out.final_av - base_out.final_av > 0.05:
                    losses.append(f"总耗慢 +{opt_out.final_av - base_out.final_av:.2f} AV")
            elif eff_mode in ("as_av", "pf_score"):
                if opt_out.final_av - base_out.final_av > 0.05:
                    losses.append(f"通关慢 +{opt_out.final_av - base_out.final_av:.2f} AV")
            else:
                if opt_out.final_cycle > base_out.final_cycle:
                    losses.append(f"轮次多 {base_out.final_cycle}T → {opt_out.final_cycle}T")
                elif opt_out.final_av - base_out.final_av > 0.05:
                    losses.append(f"通关慢 +{opt_out.final_av - base_out.final_av:.2f} AV")
        elif (not base_out.cleared) and (not opt_out.cleared) and (opt_out.remaining_hp_share - base_out.remaining_hp_share) > 1e-4:
            losses.append(f"敌方残血高 +{(opt_out.remaining_hp_share - base_out.remaining_hp_share) * 100:.2f}%")
        if not losses and (base_out.total_damage - opt_out.total_damage) > 1.0:
            losses.append(f"总伤害低 -{base_out.total_damage - opt_out.total_damage:,.0f}")
        if not losses:
            losses.append("综合评分未超越")

        status = "not_better"
        headline = f"新轴暂未超越{ref_label}（{scoring_mode_label(eff_mode)}）：{'，'.join(losses)}"
        detail = (
            f"直接对比{ref_label}（{base_out.final_cycle}T / {base_out.final_av:.2f} AV），"
            f"新轴为 {opt_out.final_cycle}T / {opt_out.final_av:.2f} AV（变更 {len(plan_diffs)} 项）。"
            "注：自由仿真使用期望暴击，部分样本可能与实机随机暴击存在差异，可增大「最大变异动次 / 探索路数」再试。"
        )
    elif cmp < 0:
        gains: List[str] = []
        if (not base_out.cleared) and opt_out.cleared:
            gains.append("由未通关转为成功通关")
        if opt_out.downed_count < base_out.downed_count:
            gains.append(f"减员 -{base_out.downed_count - opt_out.downed_count} 人")
        if base_out.cleared and opt_out.cleared:
            if eff_mode == "moc_cycle":
                if opt_out.effective_moc_cycles < base_out.effective_moc_cycles:
                    gains.append(f"混沌轮次缩短 {base_out.effective_moc_cycles}T → {opt_out.effective_moc_cycles}T")
                if (base_out.effective_final_wave_av - opt_out.effective_final_wave_av) > 0.05:
                    gains.append(f"末波提速 {base_out.effective_final_wave_av - opt_out.effective_final_wave_av:.2f} AV")
                elif (base_out.final_av - opt_out.final_av) > 0.05:
                    gains.append(f"通关提速 {base_out.final_av - opt_out.final_av:.2f} AV")
            elif eff_mode in ("as_av", "pf_score"):
                if opt_out.final_cycle < base_out.final_cycle:
                    gains.append(f"轮次缩短 {base_out.final_cycle}T → {opt_out.final_cycle}T")
                if (base_out.final_av - opt_out.final_av) > 0.05:
                    prefix_av = "末日通关提速" if eff_mode == "as_av" else "通关提速"
                    gains.append(f"{prefix_av} {base_out.final_av - opt_out.final_av:.2f} AV")
            else:
                if opt_out.final_cycle < base_out.final_cycle:
                    gains.append(f"轮次缩短 {base_out.final_cycle}T → {opt_out.final_cycle}T")
                if (base_out.final_av - opt_out.final_av) > 0.05:
                    gains.append(f"通关提速 {base_out.final_av - opt_out.final_av:.2f} AV")
        elif (not base_out.cleared) and (not opt_out.cleared) and (base_out.remaining_hp_share - opt_out.remaining_hp_share) > 1e-4:
            prefix = "清怪进度提升" if eff_mode == "pf_score" else "敌方残余血量"
            gains.append(f"{prefix} -{(base_out.remaining_hp_share - opt_out.remaining_hp_share) * 100:.2f}%")
        if (opt_out.total_damage - base_out.total_damage) > 1.0:
            gains.append(f"总伤害 +{opt_out.total_damage - base_out.total_damage:,.0f}")
        if not against_real_log:
            if opt_out.hits_taken < base_out.hits_taken:
                gains.append(f"受击 -{base_out.hits_taken - opt_out.hits_taken} 次")
            if opt_out.support_skills < base_out.support_skills:
                gains.append(f"战技消耗 -{base_out.support_skills - opt_out.support_skills} 次")
        if not gains:
            gains.append("综合表现优于基准")

        status = "improved"
        lead = f"对比{ref_label}已找到更优解" if against_real_log else "搜轴已找到更优解"
        headline = f"{lead}（{scoring_mode_label(eff_mode)}）：{'，'.join(gains)}"
        detail = (
            f"直接对比{ref_label}（{base_out.final_cycle}T / {base_out.final_av:.2f} AV），"
            f"排轴参数变更 {len(plan_diffs)} 项（覆写数 {base_out.override_count} → {opt_out.override_count}）。可点击上方「老轴 / 新轴」标签切换查看并采纳。"
        )
    elif opt_out.override_count < base_out.override_count or len(plan_diffs) > 0:
        status = "simplified"
        headline = f"与{ref_label}战果持平（{scoring_mode_label(eff_mode)}），已完成极简裁剪（覆写 {base_out.override_count} → {opt_out.override_count} 项）"
        detail = "在不影响通关评价与总伤害的前提下剥离了冗余覆写。如需挖掘更高上限，可增大「最大变异动次 / 最大终结技次」、增加探索路数或开启 LLM 混合顾问。"
    else:
        status = "unchanged"
        headline = f"在当前搜索预算内未找到优于{ref_label}的方案（{scoring_mode_label(eff_mode)}）"
        detail = "优化前后的方案配置与行动轴完全一致；建议提高探索路数、增大「最大变异动次 / 最大终结技次」或启用「本地 VM + LLM 混合优化」。"

    return {
        "status": status,
        "headline": headline,
        "detail": detail,
        "av_delta": av_delta,
        "cycle_delta": cycle_delta,
        "damage_delta": damage_delta,
        "hits_delta": hits_delta,
        "sp_delta": sp_delta,
        "override_delta": override_delta,
    }


@app.get("/api/health")
def api_health() -> Dict[str, Any]:
    assets = get_engine_assets()
    cpu_count = int(os.cpu_count() or 1)
    default_workers = max(1, min(8, cpu_count // 2))
    return {
        "status": "ok",
        "service": "astral-axis-vm",
        "abilities_indexed": len(getattr(assets.loader, "_ability_by_name", {}) or {}),
        "cpu_count": cpu_count,
        "default_workers": default_workers,
    }


@app.get("/api/samples")
def api_samples() -> Dict[str, Any]:
    return {"samples": list_sample_logs()}


@app.post("/api/logs/analyze")
async def api_logs_analyze(request: Request) -> Dict[str, Any]:
    try:
        body = await request.json()
    except Exception as exc:
        raise HTTPException(status_code=400, detail=f"请求体必须为合法 JSON: {exc}") from exc

    sample_file = body.get("sample_file")
    if sample_file:
        log_text, filename = _load_sample_text(str(sample_file))
    else:
        log_text = str(body.get("log_text") or "")
        filename = str(body.get("filename") or "uploaded.jsonl")

    char_db_override = body.get("char_db_json")
    if isinstance(char_db_override, str) and char_db_override.strip():
        try:
            char_db_override = json.loads(char_db_override)
        except Exception as exc:
            raise HTTPException(status_code=400, detail=f"角色库 JSON 格式无效: {exc}") from exc
    elif not isinstance(char_db_override, Mapping):
        char_db_override = None

    try:
        return analyze_v2_log_text(log_text, filename=filename, char_db_override=char_db_override)
    except ValueError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc


@app.post("/api/logs/reconcile")
async def api_logs_reconcile(request: Request) -> Dict[str, Any]:
    try:
        body = await request.json()
    except Exception as exc:
        raise HTTPException(status_code=400, detail=f"请求体必须为合法 JSON: {exc}") from exc

    sample_file = body.get("sample_file")
    if sample_file:
        log_text, filename = _load_sample_text(str(sample_file))
    else:
        log_text = str(body.get("log_text") or "")
        filename = str(body.get("filename") or "uploaded.jsonl")

    if not log_text.strip():
        raise HTTPException(status_code=400, detail="请先提供 V2 日志内容或样本文件名。")

    try:
        return reconcile_v2_log_text(log_text, filename=filename)
    except Exception as exc:
        raise HTTPException(status_code=400, detail=f"对账失败: {exc}") from exc


@app.post("/api/simulate")
async def api_simulate(request: Request) -> Dict[str, Any]:
    try:
        body = await request.json()
        cfg, roster, plan, _ = _build_freerun_inputs(body)
    except Exception as exc:
        raise HTTPException(status_code=400, detail=f"仿真参数无效: {exc}") from exc

    assets = get_engine_assets()
    tmap = get_textmap_dict()
    with get_simulation_lock():
        res = run_battle(
            cfg,
            roster=roster,
            db=assets.char_db,
            loader=assets.loader,
            stage_factory=assets.stage_factory,
            controller=PlanController(plan),
        )
    return _serialize_battle_result(res, plan, tmap=tmap)


@app.post("/api/sensitivity")
async def api_sensitivity(request: Request) -> Dict[str, Any]:
    try:
        body = await request.json()
        cfg, roster, plan, _ = _build_freerun_inputs(body)
    except Exception as exc:
        raise HTTPException(status_code=400, detail=f"敏感度分析参数无效: {exc}") from exc

    max_hits = int(body.get("max_hits") or 6)
    mc_runs = int(body.get("mc_runs") or 0)
    assets = get_engine_assets()
    with get_simulation_lock():
        rep = analyze_hit_sensitivity(
            cfg,
            max_hits=max_hits,
            mc_runs=mc_runs,
            controller_factory=lambda: PlanController(plan),
            roster=roster,
            db=assets.char_db,
            loader=assets.loader,
            stage_factory=assets.stage_factory,
        )
    return _serialize_sensitivity(rep)


@app.post("/api/optimize")
async def api_optimize(request: Request) -> StreamingResponse:
    try:
        body = await request.json()
        cfg, roster, base_plan, _ = _build_freerun_inputs(body)
    except Exception as exc:
        raise HTTPException(status_code=400, detail=f"搜轴参数无效: {exc}") from exc

    mode = str(body.get("mode") or "local").lower()
    sp_cfg = body.get("search_params") if isinstance(body.get("search_params"), Mapping) else {}
    requested_scoring_mode = str(body.get("scoring_mode") or sp_cfg.get("scoring_mode") or "auto")
    cpu_cnt = int(os.cpu_count() or 1)
    default_workers = max(1, min(8, cpu_cnt // 2))
    raw_workers = sp_cfg.get("workers")
    workers = max(1, min(max(1, min(16, cpu_cnt)), int(raw_workers) if raw_workers is not None else default_workers))
    lanes = max(1, min(16, int(sp_cfg.get("lanes") or 4)))
    explore_budget = max(1, min(32, int(sp_cfg.get("explore_budget_per_lane") or 8)))
    refine_budget = max(2, min(80, int(sp_cfg.get("refine_budget") or 28)))
    refine_top_k = max(1, min(6, int(sp_cfg.get("refine_top_k") or 2)))
    raw_pair = sp_cfg.get("pair_budget")
    pair_budget = max(0, min(120, int(raw_pair) if raw_pair is not None else 40))
    raw_pacing = sp_cfg.get("pacing_budget")
    pacing_budget = max(0, min(80, int(raw_pacing) if raw_pacing is not None else 20))
    max_action_idx = max(2, min(24, int(sp_cfg.get("max_action_idx") or 14)))
    max_ult_idx = max(1, min(14, int(sp_cfg.get("max_ult_idx") or 8)))
    run_sensitivity_flag = bool(body.get("run_sensitivity", True))
    llm_cfg = body.get("llm_config") if isinstance(body.get("llm_config"), Mapping) else {}
    team_summary = body.get("team_summary") if isinstance(body.get("team_summary"), list) else []

    msg_queue: "queue.Queue[Optional[Tuple[str, Dict[str, Any]]]]" = queue.Queue()
    cancel_event = threading.Event()

    def _worker() -> None:
        assets = get_engine_assets()
        tmap = get_textmap_dict()
        llm_notes: List[str] = []
        llm_error: Optional[str] = None
        extra_seeds: List[RotationPlan] = []

        try:
            with get_simulation_lock():
                stage_loader = getattr(assets.stage_factory, "stage_loader", None)
                eff_challenge_mode = (
                    stage_loader.detect_challenge_mode(cfg.stage_id)
                    if stage_loader is not None
                    else "Other"
                )
                eff_scoring_mode = resolve_scoring_mode(requested_scoring_mode, eff_challenge_mode)

                baseline_res = run_battle(
                    cfg,
                    roster=roster,
                    db=assets.char_db,
                    loader=assets.loader,
                    stage_factory=assets.stage_factory,
                    controller=PlanController(base_plan),
                )
                baseline_serialized = _serialize_battle_result(
                    baseline_res,
                    base_plan,
                    tmap=tmap,
                    scoring_mode=eff_scoring_mode,
                )

                if mode == "hybrid_llm" and not cancel_event.is_set():
                    msg_queue.put(
                        (
                            "progress",
                            {
                                "phase": "llm",
                                "progress": 0.04,
                                "message": f"正在请求 LLM 顾问 ({llm_cfg.get('model') or 'default'}) 生成候选排轴假设...",
                            },
                        )
                    )
                    try:
                        extra_seeds, llm_notes = propose_plans_via_llm(
                            base_url=str(llm_cfg.get("base_url") or "http://127.0.0.1:11434/v1"),
                            api_key=str(llm_cfg.get("api_key") or ""),
                            model=str(llm_cfg.get("model") or "qwen2.5:14b"),
                            stage_summary=baseline_serialized["meta"],
                            team_summary=team_summary,
                            timeline_excerpt=baseline_serialized["timeline"],
                            diagnostics=baseline_serialized["diagnostics"],
                            current_plan=base_plan,
                            n_proposals=int(llm_cfg.get("n_proposals") or 3),
                        )
                        msg_queue.put(
                            (
                                "progress",
                                {
                                    "phase": "llm",
                                    "progress": 0.07,
                                    "message": f"LLM 已生成 {len(extra_seeds)} 套候选方案，即将由官方 VM 严格验算...",
                                    "llm_notes": llm_notes,
                                },
                            )
                        )
                    except Exception as exc:
                        llm_error = str(exc)
                        msg_queue.put(
                            (
                                "progress",
                                {
                                    "phase": "llm_fallback",
                                    "progress": 0.07,
                                    "message": f"LLM 接口暂不可用（{llm_error}），自动切换纯本地 VM 搜轴...",
                                },
                            )
                        )

                searcher = RotationSearcher(
                    cfg,
                    base_plan=base_plan,
                    roster=roster,
                    db=assets.char_db,
                    loader=assets.loader,
                    stage_factory=assets.stage_factory,
                    scoring_mode=requested_scoring_mode,
                )
                eff_scoring_mode = searcher.scoring_mode
                eff_challenge_mode = searcher.challenge_mode
                search_res = searcher.search(
                    lanes=lanes,
                    explore_budget_per_lane=explore_budget,
                    refine_budget=refine_budget,
                    refine_top_k=refine_top_k,
                    max_action_idx=max_action_idx,
                    max_ult_idx=max_ult_idx,
                    simplify=True,
                    extra_seed_plans=extra_seeds,
                    progress_callback=lambda ev: msg_queue.put(("progress", ev)),
                    cancel_check=cancel_event.is_set,
                    workers=workers,
                    pair_budget=pair_budget,
                    pacing_budget=pacing_budget,
                    initial_replay=baseline_res,
                )

                opt_res = run_battle(
                    cfg,
                    roster=roster,
                    db=assets.char_db,
                    loader=assets.loader,
                    stage_factory=assets.stage_factory,
                    controller=PlanController(search_res.simplified_plan),
                )
                opt_serialized = _serialize_battle_result(
                    opt_res,
                    search_res.simplified_plan,
                    tmap=tmap,
                    scoring_mode=eff_scoring_mode,
                )

                sens_serialized = None
                if run_sensitivity_flag and not cancel_event.is_set():
                    msg_queue.put(
                        (
                            "progress",
                            {
                                "phase": "sensitivity",
                                "progress": 0.97,
                                "message": "正在评估关键受击目标波动风险...",
                            },
                        )
                    )
                    rep = analyze_hit_sensitivity(
                        cfg,
                        max_hits=5,
                        mc_runs=0,
                        controller_factory=lambda: PlanController(search_res.simplified_plan),
                        roster=roster,
                        db=assets.char_db,
                        loader=assets.loader,
                        stage_factory=assets.stage_factory,
                    )
                    sens_serialized = _serialize_sensitivity(rep)

                original_outcome = _parse_original_outcome(
                    body.get("original_outcome"),
                    override_count=base_plan.override_count(),
                    scoring_mode=eff_scoring_mode,
                )
                compare_base_out = original_outcome if original_outcome is not None else search_res.baseline_outcome
                against_real_log = original_outcome is not None
                compare_source = "real_log" if against_real_log else "vm_baseline"

                plan_diffs = _compute_plan_diffs(base_plan, search_res.simplified_plan)
                summary = _build_optimize_summary(
                    compare_base_out,
                    search_res.simplified_outcome,
                    plan_diffs,
                    scoring_mode=eff_scoring_mode,
                    against_real_log=against_real_log,
                )
                top_candidates = [
                    {
                        "phase": str(cand.phase),
                        "lane": int(cand.lane),
                        "outcome": _outcome_dict(cand.outcome),
                        "override_count": int(cand.plan.override_count()),
                        "diff_count": len(_compute_plan_diffs(base_plan, cand.plan)),
                    }
                    for cand in list(search_res.top_candidates)[:5]
                ]

                ch_label = challenge_mode_label(eff_challenge_mode)
                sc_label = scoring_mode_label(eff_scoring_mode)
                baseline_outcome_payload = _outcome_dict(compare_base_out)
                vm_baseline_outcome_payload = (
                    _outcome_dict(search_res.baseline_outcome) if against_real_log else None
                )
                optimized_outcome_payload = _outcome_dict(search_res.simplified_outcome)
                baseline_plan_payload = base_plan.to_canonical_dict()
                simplified_plan_payload = search_res.simplified_plan.to_canonical_dict()
                reasons_payload = [asdict(r) for r in search_res.reasons]
                stats_payload = {
                    "evaluations": int(search_res.evaluations),
                    "cache_hits": int(search_res.cache_hits),
                    "early_stops": int(search_res.early_stops),
                    "lanes_completed": int(search_res.lanes_completed),
                    "cancelled": bool(cancel_event.is_set()),
                    "workers_used": int(search_res.workers_used),
                    "elapsed_s": round(float(search_res.elapsed_s), 2),
                }

                _save_last_optimized_axis(
                    assets.root_dir,
                    {
                        "saved_at": datetime.now().isoformat(timespec="seconds"),
                        "stage_id": int(cfg.stage_id),
                        "stage_name": opt_serialized["meta"].get("stage_name"),
                        "mode": mode,
                        "compare_source": compare_source,
                        "challenge_mode": eff_challenge_mode,
                        "challenge_mode_label": ch_label,
                        "scoring_mode": eff_scoring_mode,
                        "scoring_mode_label": sc_label,
                        "summary": summary,
                        "baseline_outcome": baseline_outcome_payload,
                        "vm_baseline_outcome": vm_baseline_outcome_payload,
                        "optimized_outcome": optimized_outcome_payload,
                        "baseline_plan": baseline_plan_payload,
                        "plan": simplified_plan_payload,
                        "plan_diffs": plan_diffs,
                        "reasons": reasons_payload,
                        "stats": stats_payload,
                        "meta": opt_serialized["meta"],
                        "damage_by_owner": opt_serialized["damage_by_owner"],
                        "damage_by_type": opt_serialized["damage_by_type"],
                        "action_counts": opt_serialized["action_counts"],
                        "ult_counts": opt_serialized["ult_counts"],
                        "diagnostics": opt_serialized["diagnostics"],
                        "timeline": opt_serialized["timeline"],
                    },
                )

                msg_queue.put(
                    (
                        "result",
                        {
                            "mode": mode,
                            "compare_source": compare_source,
                            "challenge_mode": eff_challenge_mode,
                            "challenge_mode_label": ch_label,
                            "scoring_mode": eff_scoring_mode,
                            "scoring_mode_label": sc_label,
                            "baseline": baseline_serialized,
                            "optimized": opt_serialized,
                            "baseline_outcome": baseline_outcome_payload,
                            "vm_baseline_outcome": vm_baseline_outcome_payload,
                            "optimized_outcome": optimized_outcome_payload,
                            "baseline_plan": baseline_plan_payload,
                            "simplified_plan": simplified_plan_payload,
                            "best_plan": search_res.best_plan.to_canonical_dict(),
                            "plan_diffs": plan_diffs,
                            "summary": summary,
                            "top_candidates": top_candidates,
                            "reasons": reasons_payload,
                            "stats": stats_payload,
                            "llm_notes": llm_notes,
                            "llm_error": llm_error,
                            "sensitivity": sens_serialized,
                        },
                    )
                )
        except Exception as exc:
            msg_queue.put(("error", {"detail": str(exc)}))
        finally:
            msg_queue.put(None)

    threading.Thread(target=_worker, daemon=True).start()

    async def _stream():
        while True:
            if await request.is_disconnected():
                cancel_event.set()
                break
            try:
                item = msg_queue.get_nowait()
            except queue.Empty:
                await asyncio.sleep(0.05)
                continue
            if item is None:
                break
            ev_name, payload = item
            yield f"event: {ev_name}\ndata: {json.dumps(payload, ensure_ascii=False)}\n\n"

    return StreamingResponse(
        _stream(),
        media_type="text/event-stream",
        headers={
            "Cache-Control": "no-cache",
            "Connection": "keep-alive",
            "X-Accel-Buffering": "no",
        },
    )


@app.post("/api/manual/step")
async def api_manual_step(request: Request) -> Dict[str, Any]:
    try:
        body = await request.json()
        return run_manual_until_pause(body)
    except Exception as exc:
        raise HTTPException(status_code=400, detail=f"手动排轴步进失败: {exc}") from exc


@app.post("/api/export")
async def api_export(request: Request) -> Dict[str, Any]:
    try:
        body = await request.json()
    except Exception as exc:
        raise HTTPException(status_code=400, detail=f"导出请求格式无效: {exc}") from exc

    fmt = str(body.get("format") or "json").lower()
    payload = body.get("payload")
    if not isinstance(payload, Mapping):
        raise HTTPException(status_code=400, detail="缺少 payload 字段。")

    meta = payload.get("meta") if isinstance(payload.get("meta"), Mapping) else {}
    stage_id = meta.get("stage_id") or "stage"
    if fmt == "json":
        text = export_timeline_json(payload)
        ext = "json"
        mime = "application/json"
    elif fmt in ("md", "markdown"):
        text = export_timeline_markdown(payload)
        ext = "md"
        mime = "text/markdown"
    elif fmt == "csv":
        text = export_timeline_csv(payload)
        ext = "csv"
        mime = "text/csv"
    else:
        raise HTTPException(status_code=400, detail=f"不支持的导出格式: {fmt}")

    return {
        "format": fmt,
        "filename": f"astral_axis_{stage_id}.{ext}",
        "mime": mime,
        "content": text,
    }


_WEB_DIST_DIR = Path(__file__).resolve().parent.parent / "web" / "dist"
if _WEB_DIST_DIR.is_dir():
    app.mount("/", StaticFiles(directory=str(_WEB_DIST_DIR), html=True), name="web")
