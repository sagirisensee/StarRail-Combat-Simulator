# coding: utf-8
"""VM 端到端对账执行器（单轮回放、自动未暴击检测、多忆灵二次确认收敛）。"""

from __future__ import annotations

import importlib
import multiprocessing
import os
import re
import threading
from typing import Any, Callable, Dict, List, Mapping, Optional, Sequence, Set, Tuple, Union

from simulator.db.character_db import CharacterDB
from simulator.golden import (
    attach_exact_crit_oracle,
    diff_sequences,
    extract_timeline,
    parse_golden_jsonl,
    run_trajectory_replay,
)
from simulator.vm.factory import build_vm_team
from simulator.vm.loader import GameDataLoader
from simulator.vm.reconcile.auto_rng import attach_auto_rng_plugin, attach_retarget_shuffle_provider
from simulator.vm.reconcile.dot_rng import (
    RngSlotKey,
    RngTraceEntry,
    SimDotHit,
    attach_dot_rng_hooks,
    extract_gt_dot_hits,
    resolve_dot_rng,
)
from simulator.vm.reconcile.metadata import extract_log_metadata
from simulator.vm.reconcile.models import (
    DEFAULT_CHAR_DB_PATH,
    AmbiguousMemospriteSlot,
    EnemyHitMismatch,
    InferredMemospriteHit,
    LogMetadata,
    ReconcileReport,
    TurnDiffEntry,
)
from simulator.vm.stage_factory import StageFactory
from simulator.vm.stage_sim_adapter import build_data_driven_stage


def _try_load_existing_plugin(tag: str) -> Tuple[Optional[Callable[[Any], None]], Set[Any]]:
    """尝试加载已存在的 simulator/plugins/log_<tag>.py 及对应非暴击账本。"""
    plugin_fn: Optional[Callable[[Any], None]] = None
    non_crits: Set[Any] = set()
    mod_name = f"simulator.plugins.log_{tag}"
    fn_name = f"attach_log_{tag}_plugin"
    try:
        mod = importlib.import_module(mod_name)
        plugin_fn = getattr(mod, fn_name, None)
        if hasattr(mod, "NON_CRITS"):
            non_crits = set(getattr(mod, "NON_CRITS"))
    except ModuleNotFoundError:
        plugin_fn = None
    return plugin_fn, non_crits


def build_stage_for_id(
    stage_id: int,
    team: List[Any],
    *,
    technique_users: Sequence[str],
    force_data_driven: bool = True,
    extra_maze_buff_ids: Sequence[int] = (),
    entry_element: Optional[str] = None,
    entry_toughness: float = 10.0,
    team_leader: Optional[str] = None,
    initial_energies: Optional[Mapping[Union[int, str], float]] = None,
    stage_factory: Optional[StageFactory] = None,
    pre_battle_hook: Optional[Callable[[Any], None]] = None,
) -> Tuple[Any, Any, str]:
    """统一走纯数据驱动 DataDrivenStageDirector 底座（零手写关卡硬编码）。"""
    sim, director = build_data_driven_stage(
        stage_id,
        team,
        technique_users=list(technique_users),
        extra_maze_buff_ids=extra_maze_buff_ids,
        entry_element=entry_element,
        entry_toughness=entry_toughness,
        team_leader=team_leader,
        defer_opening_drain=True,
        initial_energies=initial_energies,
        stage_factory=stage_factory,
        pre_battle_hook=pre_battle_hook,
    )
    return sim, director, f"data_driven({stage_id})"


def _attach_crit_hit_recorder(sim: Any) -> List[Tuple[float, int, int, str, float, float, float]]:
    """包装 sim.crit_oracle 并订阅 DamageAppliedEvent，记录每次玩家暴击的 (av, act_idx, hit_idx, dtype, eff_cr, crit_mult, dmg)。"""
    from simulator.actions import ActionKind
    from simulator.events import ActionExecuteEvent, BattleEvent, DamageAppliedEvent
    from simulator.status import StatType

    records: List[Tuple[float, int, int, str, float, float, float]] = []
    state = {"act_idx": -1, "hit_idx": 0}
    pending: List[Tuple[int, int, float, float]] = []

    def _on_ev(e: BattleEvent) -> None:
        if isinstance(e, ActionExecuteEvent):
            ent = sim.get_entity(e.actor_name)
            if ent is not None and (getattr(ent, "is_countdown", False) or getattr(ent, "is_enemy", False)):
                return
            kind = getattr(e, "action_kind", None)
            if kind not in (ActionKind.BASIC, ActionKind.SKILL, ActionKind.ULTIMATE, ActionKind.MEMOSPRITE_SKILL):
                return
            raw_name = e.action_type or ""
            if raw_name == "FollowUpAttack" or not raw_name:
                return
            state["act_idx"] += 1
            state["hit_idx"] = 0
        elif isinstance(e, DamageAppliedEvent):
            if not pending:
                return
            act_i, hit_i, eff_cr, eff_cm = pending.pop(0)
            bd = getattr(e, "breakdown", None)
            if bd is not None:
                dtype = getattr(e.damage_type, "value", str(e.damage_type)) if e.damage_type is not None else ""
                atk_name = getattr(e, "attacker_name", "") or ""
                atk_ent = sim.get_entity(atk_name) if atk_name else None
                if atk_ent is not None and getattr(atk_ent, "is_memosprite", False) and getattr(atk_ent, "master_name", None):
                    atk_name = str(atk_ent.master_name)
                cm = float(getattr(bd, "crit_mult", 1.0)) if e.is_crit else eff_cm
                records.append(
                    (
                        round(float(getattr(sim, "current_av", 0.0)), 2),
                        act_i,
                        hit_i,
                        atk_name,
                        dtype,
                        bool(e.is_crit),
                        eff_cr,
                        cm,
                        float(e.damage),
                    )
                )

    sim.event_bus.subscribe(BattleEvent, _on_ev)

    orig_oracle = sim.crit_oracle

    def _wrapped_oracle(req: Any) -> bool:
        res = orig_oracle(req)
        if not (getattr(req.attacker, "is_enemy", False) or getattr(req.attacker, "is_countdown", False)):
            h_i = state["hit_idx"]
            state["hit_idx"] += 1
            stat_src = getattr(req, "property_source", None) or req.attacker
            src_name = getattr(stat_src, "name", "") or req.attacker.name
            try:
                eff_cr = float(sim.port.stat(src_name, StatType.CRIT_RATE)) + float(
                    getattr(req, "extra_crit_rate", 0.0) or 0.0
                )
            except Exception:
                eff_cr = 0.5
            try:
                fixed_cd = getattr(req, "fixed_crit_dmg", None)
                base_cd = (
                    float(fixed_cd)
                    if fixed_cd is not None
                    else float(sim.port.stat(src_name, StatType.CRIT_DMG))
                )
                eff_cm = 1.0 + base_cd + float(getattr(req, "extra_crit_dmg", 0.0) or 0.0)
            except Exception:
                eff_cm = 1.0
            pending.append((state["act_idx"], h_i, eff_cr, eff_cm))
        return res

    sim.crit_oracle = _wrapped_oracle
    return records


def _group_gt_and_sim_hits(
    g: Any,
    crit_records: Sequence[Tuple[float, int, int, str, str, bool, float, float, float]],
) -> List[Tuple[Tuple[float, str, str], List[Tuple[int, int, bool, float, float, float]], List[float], bool]]:
    gt_hits: Dict[Tuple[float, str, str], List[float]] = {}
    for t in g.turns:
        av = round(t.av, 2)
        for d in t.damages:
            if d.damage_type == "DoT":
                continue
            atk_base = str(d.attacker).replace(" (忆灵)", "")
            gt_hits.setdefault((av, atk_base, d.damage_type), []).append(float(d.damage))

    sim_grouped: Dict[Tuple[float, str, str], List[Tuple[int, int, bool, float, float, float]]] = {}
    for av, act_i, hit_i, atk_name, dtype, is_crit, eff_cr, crit_mult, dmg in crit_records:
        sim_grouped.setdefault((av, atk_name, dtype), []).append((act_i, hit_i, is_crit, eff_cr, crit_mult, dmg))

    groups = []
    for key, s_list in sim_grouped.items():
        g_list = gt_hits.get(key)
        if g_list:
            groups.append((key, s_list, g_list, len(g_list) == len(s_list)))
    return groups


def _detect_non_crits_from_trace(
    g: Any,
    crit_records: Sequence[Tuple[float, int, int, str, str, bool, float, float, float]],
    *,
    details_out: Optional[List[str]] = None,
    round_idx: int = 0,
) -> Set[Tuple[int, int]]:
    """将 SIM 暴击命中与 GT 同 AV 同攻击者同类型伤害逐段比对，精确识别实机未暴击的 (act_idx, hit_idx)。

    严格防呆：
    - 仅检查有效暴击率 < 99.9% 的角色命中；
    - 仅当 sim_dmg / gt_dmg 与该次命中的 1 + CritDMG (crit_mult) 偏差 < 6% 时才判定为未暴击。
    """
    detected: Set[Tuple[int, int]] = set()
    for key, s_list, g_list, same_len in _group_gt_and_sim_hits(g, crit_records):
        for (act_i, hit_i, is_crit, eff_cr, crit_mult, s_dmg), g_dmg in zip(s_list, g_list):
            if g_dmg <= 0.0:
                if not same_len:
                    break
                continue
            if abs(s_dmg - g_dmg) / g_dmg < 1e-4:
                continue
            if is_crit and crit_mult > 1.05 and eff_cr < 0.999:
                ratio = s_dmg / g_dmg
                if abs(ratio - crit_mult) / crit_mult < 0.06:
                    detected.add((act_i, hit_i))
                    if details_out is not None:
                        details_out.append(
                            f"r{round_idx} av={key[0]:.2f} ({act_i},{hit_i}) {key[1]}:{key[2]} "
                            f"sim={s_dmg:.2f} gt={g_dmg:.2f} ratio={ratio:.4f} crit={crit_mult:.4f} eff_cr={eff_cr:.4f}"
                        )
                    if not same_len:
                        break
                    continue
            if not same_len:
                break
    return detected


def _prune_stale_non_crits(
    g: Any,
    crit_records: Sequence[Tuple[float, int, int, str, str, bool, float, float, float]],
    non_crits: Set[Tuple[int, int]],
    *,
    details_out: Optional[List[str]] = None,
    round_idx: int = 0,
) -> Set[Tuple[int, int]]:
    """剔除前期击杀/数量漂移导致的过期误判 (act_idx, hit_idx)。"""
    stale: Set[Tuple[int, int]] = set()
    for key, s_list, g_list, same_len in _group_gt_and_sim_hits(g, crit_records):
        for (act_i, hit_i, is_crit, eff_cr, crit_mult, s_dmg), g_dmg in zip(s_list, g_list):
            if g_dmg <= 0.0:
                if not same_len:
                    break
                continue
            if (act_i, hit_i) in non_crits and not is_crit:
                if abs(s_dmg - g_dmg) / g_dmg >= 1e-4:
                    inv_ratio = (g_dmg / s_dmg) if s_dmg > 0.0 else 0.0
                    if eff_cr >= 0.999 or (crit_mult > 1.05 and abs(inv_ratio - crit_mult) / crit_mult < 0.06):
                        stale.add((act_i, hit_i))
                        if details_out is not None:
                            details_out.append(
                                f"r{round_idx} PRUNE av={key[0]:.2f} ({act_i},{hit_i}) {key[1]}:{key[2]} "
                                f"sim={s_dmg:.2f} gt={g_dmg:.2f} gt/sim={inv_ratio:.4f} crit={crit_mult:.4f} eff_cr={eff_cr:.4f}"
                            )
            if not same_len and abs(s_dmg - g_dmg) / g_dmg >= 1e-4:
                break
    return stale


def _calc_crit_adjusted_focus_err(
    g: Any,
    t_td_cand: Optional[TurnDiffEntry],
    t_crits: Sequence[Tuple[float, int, int, str, str, bool, float, float, float]],
    non_crits: Set[Any],
    threshold: float,
) -> float:
    """用单轮探针内的暴击/非暴击与 GT 单段比值提前修正焦点回合逐分类 L1 误差，防止跨分类正负抵消误选局部最优。"""
    if t_td_cand is None:
        return 1.0
    if t_td_cand.gt_total <= 0.0:
        return t_td_cand.err
    breakdown = getattr(t_td_cand, "breakdown", None) or {}

    def _asym_cat_loss(cat_deltas: Mapping[str, float]) -> float:
        loss = 0.0
        overshoot_pen = 0.0
        for cat, (gv, sv) in breakdown.items():
            diff = (sv + cat_deltas.get(cat, 0.0)) - gv
            if diff < -max(0.5, gv * 5e-4):
                loss += abs(diff) * 4.0
                overshoot_pen = 0.5
            else:
                loss += abs(diff)
        return (loss / t_td_cand.gt_total) + overshoot_pen

    base_l1 = _asym_cat_loss({}) if breakdown else t_td_cand.err
    raw_err = max(t_td_cand.err, base_l1)
    if raw_err < threshold or not t_crits:
        return raw_err
    focus_av_k = round(t_td_cand.av, 2)
    delta_total = 0.0
    delta_by_cat: Dict[str, float] = {}
    for key, s_list, g_list, same_len in _group_gt_and_sim_hits(g, t_crits):
        if abs(key[0] - focus_av_k) >= 0.05:
            continue
        cat_key = f"{key[1]}:{key[2]}"
        for (act_i, hit_i, is_crit, eff_cr, crit_mult, s_dmg), g_dmg in zip(s_list, g_list):
            if g_dmg <= 0.0:
                if not same_len:
                    break
                continue
            if abs(s_dmg - g_dmg) / g_dmg < 1e-4:
                continue
            if is_crit and crit_mult > 1.05 and eff_cr < 0.999:
                ratio = s_dmg / g_dmg
                if abs(ratio - crit_mult) / crit_mult < 0.06:
                    d = -(s_dmg - (s_dmg / crit_mult))
                    delta_total += d
                    delta_by_cat[cat_key] = delta_by_cat.get(cat_key, 0.0) + d
                    if not same_len:
                        break
                    continue
            elif (act_i, hit_i) in non_crits and not is_crit and s_dmg > 0.0:
                inv_ratio = g_dmg / s_dmg
                if eff_cr >= 0.999 or (crit_mult > 1.05 and abs(inv_ratio - crit_mult) / crit_mult < 0.06):
                    d = (s_dmg * crit_mult) - s_dmg
                    delta_total += d
                    delta_by_cat[cat_key] = delta_by_cat.get(cat_key, 0.0) + d
            if not same_len:
                break
    if not delta_by_cat:
        return raw_err
    if breakdown:
        adj_l1 = _asym_cat_loss(delta_by_cat)
        adj_tot = abs((t_td_cand.sim_total + delta_total) - t_td_cand.gt_total) / t_td_cand.gt_total
        return min(raw_err, max(adj_tot, adj_l1))
    adj_err = abs((t_td_cand.sim_total + delta_total) - t_td_cand.gt_total) / t_td_cand.gt_total
    return min(raw_err, adj_err)


_FORK_PROBE_CTX: Optional[Dict[str, Any]] = None


def _chance_probe_worker(
    args: Tuple[
        Dict[RngSlotKey, bool],
        Set[Any],
        float,
        float,
        Dict[float, float],
    ],
) -> Tuple[bool, float]:
    """在 POSIX fork 子进程中执行单个 CHANCE 试探（零序列化共享只读 GameData/日志）。"""
    ctx = _FORK_PROBE_CTX
    assert ctx is not None
    trial_ch, nc_set, probe_b, focus_av, orig_earlier_errs = args
    threshold = float(ctx["threshold"])
    g = ctx["g"]
    t_rep, _, t_crits = _run_single_pass(
        ctx["log_path"],
        ctx["meta"],
        g,
        ctx["tl"],
        char_db=ctx["char_db"],
        vm_loader=ctx["vm_loader"],
        force_data_driven=ctx["force_data_driven"],
        plugin_fn=None,
        non_crits=nc_set,
        av_budget=probe_b,
        loadouts=ctx["loadouts"],
        memosprite_overrides=ctx["overrides"],
        aha_dmg_overrides=ctx["aha_dmg_overrides"],
        sim_enemy_hp_out=None,
        record_crits=True,
        extra_maze_buff_ids=ctx["extra_maze_buff_ids"],
        on_sim_ready=None,
        initial_energies=ctx["initial_energies"],
        technique_users=ctx["technique_users"],
        randcfg_overrides=ctx["randcfg_overrides"],
        chance_overrides=trial_ch,
        rng_trace_out=None,
        sim_dot_hits_out=None,
        hit_targets_out=None,
        stage_factory=ctx["stage_factory"],
    )
    if any(
        td.av < focus_av - 0.05
        and td.err >= max(threshold, orig_earlier_errs.get(round(td.av, 2), 0.0) + 1e-6)
        for td in t_rep.turn_diffs
    ):
        return True, 1.0
    t_td = next((td for td in t_rep.turn_diffs if abs(td.av - focus_av) < 0.05), None)
    return False, _calc_crit_adjusted_focus_err(g, t_td, t_crits, nc_set, threshold)


def _run_single_pass(
    log_path: str,
    meta: LogMetadata,
    g: Any,
    tl: List[Any],
    *,
    char_db: CharacterDB,
    vm_loader: GameDataLoader,
    force_data_driven: bool,
    plugin_fn: Optional[Callable[[Any], None]],
    non_crits: Set[Any],
    av_budget: Optional[float],
    loadouts: Optional[Dict[int, Any]] = None,
    memosprite_overrides: Optional[Dict[Tuple[float, int, str], Tuple[str, ...]]] = None,
    aha_dmg_overrides: Optional[Dict[Tuple[int, str], float]] = None,
    sim_enemy_hp_out: Optional[Dict[Tuple[float, str], float]] = None,
    record_crits: bool = False,
    extra_maze_buff_ids: Sequence[int] = (),
    on_sim_ready: Optional[Callable[[Any], None]] = None,
    initial_energies: Optional[Mapping[Union[int, str], float]] = None,
    technique_users: Optional[Sequence[str]] = None,
    randcfg_overrides: Optional[Mapping[RngSlotKey, int]] = None,
    chance_overrides: Optional[Mapping[RngSlotKey, bool]] = None,
    rng_trace_out: Optional[List[RngTraceEntry]] = None,
    sim_dot_hits_out: Optional[List[SimDotHit]] = None,
    hit_targets_out: Optional[Dict[float, Set[str]]] = None,
    stage_factory: Optional[StageFactory] = None,
) -> Tuple[ReconcileReport, List[AmbiguousMemospriteSlot], List[Tuple[float, int, int, str, float, float, float]]]:
    team = build_vm_team(
        meta.team_names,
        db=char_db,
        loader=vm_loader,
        loadouts=loadouts,
        enhanced_avatars=meta.enhanced_avatars,
    )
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
    need_dot_rng_hooks = bool(
        plugin_fn is None
        and (
            randcfg_overrides is not None
            or chance_overrides is not None
            or rng_trace_out is not None
            or sim_dot_hits_out is not None
        )
    )

    ambiguous_slots: List[AmbiguousMemospriteSlot] = []
    inferred_hits: List[InferredMemospriteHit] = []

    def _pre_battle_rng_hook(sim_inst: Any) -> None:
        if plugin_fn is None:
            attach_retarget_shuffle_provider(
                sim_inst,
                meta,
                memosprite_overrides=memosprite_overrides,
                ambiguous_out=ambiguous_slots,
            )
        if need_dot_rng_hooks:
            attach_dot_rng_hooks(
                sim_inst,
                randcfg_overrides=randcfg_overrides,
                chance_overrides=chance_overrides,
                rng_trace_out=rng_trace_out,
                sim_dot_hits_out=sim_dot_hits_out,
            )

    sim, director, stage_mode = build_stage_for_id(
        meta.stage_id,
        team,
        technique_users=list(technique_users) if technique_users is not None else [e.name for e in team],
        force_data_driven=force_data_driven,
        extra_maze_buff_ids=extra_maze_buff_ids,
        entry_element=meta.entry_element,
        entry_toughness=meta.entry_toughness,
        team_leader=meta.team_leader_name,
        initial_energies=initial_energies,
        stage_factory=stage_factory,
        pre_battle_hook=_pre_battle_rng_hook if (plugin_fn is None or need_dot_rng_hooks) else None,
    )

    attach_exact_crit_oracle(sim, log_path=log_path, non_crits=non_crits)
    crit_records = _attach_crit_hit_recorder(sim) if record_crits else []

    # 现场逐动三方（官方 TargetInfo 期望 / 日志实录 / 模拟实际）敌方受击一致性检测
    enemy_hit_mismatches: List[EnemyHitMismatch] = []
    # 按 TurnBeginEvent 序号切分敌方回合: (turn_seq, av, enemy_name, sim_hits_set, sim_sp_owners_set, last_skill_meta)
    sim_enemy_turn_records: List[Tuple[int, float, str, Set[str], Set[str], Tuple[int, str, str, Tuple[str, ...]]]] = []
    _audit_turn_seq = [0]
    from simulator.events import BattleEvent as _BE, TurnBeginEvent as _TBE

    def _on_audit_turn_begin(ev: _BE) -> None:
        if isinstance(ev, _TBE):
            _audit_turn_seq[0] += 1

    sim.event_bus.subscribe(_BE, _on_audit_turn_begin)

    def _on_enemy_skill_resolved(
        *,
        av: float,
        enemy_name: str,
        skill_id: int,
        skill_key: str,
        expected_scope: str,
        expected_hits: Tuple[str, ...],
        sim_hits: Tuple[str, ...],
        sim_sp_owners: Tuple[str, ...] = (),
    ) -> None:
        tseq = _audit_turn_seq[0]
        # 1. 现场结构断言：官方 TargetInfo + 当前站位推导的期望命中集合 vs 模拟实际命中集合
        if expected_hits and set(expected_hits) != set(sim_hits):
            enemy_hit_mismatches.append(
                EnemyHitMismatch(
                    av=av,
                    enemy_name=enemy_name,
                    log_hits=(),
                    sim_hits=sim_hits,
                    skill_id=skill_id,
                    skill_key=skill_key,
                    expected_scope=expected_scope,
                    expected_hits=expected_hits,
                )
            )
        # 2. 按敌方回合（TurnBeginEvent）聚合，供与日志 EnemyHitRecord 1 对 1 对撞
        if (
            sim_enemy_turn_records
            and sim_enemy_turn_records[-1][0] == tseq
            and sim_enemy_turn_records[-1][2] == enemy_name
        ):
            sim_enemy_turn_records[-1][3].update(sim_hits)
            sim_enemy_turn_records[-1][4].update(sim_sp_owners)
            sim_enemy_turn_records[-1] = (
                tseq,
                sim_enemy_turn_records[-1][1],
                enemy_name,
                sim_enemy_turn_records[-1][3],
                sim_enemy_turn_records[-1][4],
                (skill_id, skill_key, expected_scope, expected_hits),
            )
        else:
            sim_enemy_turn_records.append(
                (tseq, av, enemy_name, set(sim_hits), set(sim_sp_owners), (skill_id, skill_key, expected_scope, expected_hits))
            )

    sim.on_enemy_skill_resolved = _on_enemy_skill_resolved
    if hit_targets_out is not None:
        from simulator.events import DamageAppliedEvent as _HitDAE

        def _on_hit_tgt(ev: _HitDAE) -> None:
            tname = getattr(ev, "target_name", "") or ""
            if not tname or getattr(ev, "damage", 0.0) <= 0.0:
                return
            tent = sim.get_entity(tname)
            if tent is not None and getattr(tent, "is_enemy", False):
                av_k = round(float(getattr(sim, "current_av", 0.0)), 2)
                hit_targets_out.setdefault(av_k, set()).add(tname)

        sim.event_bus.subscribe(_HitDAE, _on_hit_tgt)
    if sim_enemy_hp_out is not None:
        from simulator.events import BattleEvent, DamageAppliedEvent, TurnEndEvent

        def _on_hp_snap(ev: BattleEvent) -> None:
            if isinstance(ev, (DamageAppliedEvent, TurnEndEvent)):
                av_k = round(float(getattr(sim, "current_av", 0.0)), 2)
                for e in getattr(sim, "entities", ()):
                    if getattr(e, "is_enemy", False) and getattr(e, "current_hp", 0.0) > 0.0:
                        sim_enemy_hp_out[(av_k, e.name)] = float(e.current_hp)

        sim.event_bus.subscribe(BattleEvent, _on_hp_snap)
    if not getattr(sim, "enemy_uid_map", None) and meta.enemy_uid_map:
        sim.enemy_uid_map = dict(meta.enemy_uid_map)
    if plugin_fn is not None:
        plugin_fn(sim)
        plugin_mode = f"plugin:log_{meta.tag}"
    else:
        attach_auto_rng_plugin(
            sim,
            meta,
            memosprite_overrides=memosprite_overrides,
            aha_dmg_overrides=aha_dmg_overrides,
            ambiguous_out=ambiguous_slots,
            inferred_out=inferred_hits,
        )
        plugin_mode = ""

    # dot_rng_hooks 已在 pre_battle_hook 中于 OnEnterBattle / 秘技执行前挂载

    if on_sim_ready is not None:
        on_sim_ready(sim)

    traj = run_trajectory_replay(
        sim,
        director,
        tl,
        av_budget=av_budget if av_budget is not None else g.final_av,
        log_path=log_path,
    )
    rep = diff_sequences(g, traj.replay.sequence)

    if plugin_fn is None:
        plugin_mode = (
            f"auto_rng({len([h for h in meta.enemy_hits if h.hit_allies])} avatar hits, "
            f"{len(inferred_hits)} memo/skip inferred, {len(meta.aha_turns)} aha, {len(non_crits)} non_crits)"
        )

    gt_by_av: Dict[float, float] = {}
    gt_atks: Dict[float, Set[str]] = {}
    gt_cat: Dict[float, Dict[str, float]] = {}
    gt_dot_by_av: Dict[float, float] = {}
    gt_dot_atks: Dict[float, Set[str]] = {}
    gt_dot_cat: Dict[float, Dict[str, float]] = {}
    for t in g.turns:
        av = round(t.av, 2)
        for d in t.damages:
            cat = f"{d.attacker}:{d.damage_type}"
            if d.damage_type == "DoT":
                gt_dot_by_av[av] = gt_dot_by_av.get(av, 0.0) + d.damage
                gt_dot_atks.setdefault(av, set()).add(d.attacker)
                gt_dot_cat.setdefault(av, {})[cat] = gt_dot_cat.setdefault(av, {}).get(cat, 0.0) + d.damage
                continue
            gt_by_av[av] = gt_by_av.get(av, 0.0) + d.damage
            gt_atks.setdefault(av, set()).add(d.attacker)
            gt_cat.setdefault(av, {})[cat] = gt_cat.setdefault(av, {}).get(cat, 0.0) + d.damage

    sim_by_av: Dict[float, float] = {}
    sim_cat: Dict[float, Dict[str, float]] = {}
    sim_dot_by_av: Dict[float, float] = {}
    sim_dot_cat: Dict[float, Dict[str, float]] = {}
    for t in traj.replay.sequence.turns:
        av = round(t.av, 2)
        for d in t.damages:
            cat = f"{d.attacker}:{d.damage_type}"
            if d.damage_type == "DoT":
                sim_dot_by_av[av] = sim_dot_by_av.get(av, 0.0) + d.damage
                sim_dot_cat.setdefault(av, {})[cat] = sim_dot_cat.setdefault(av, {}).get(cat, 0.0) + d.damage
                continue
            sim_by_av[av] = sim_by_av.get(av, 0.0) + d.damage
            sim_cat.setdefault(av, {})[cat] = sim_cat.setdefault(av, {}).get(cat, 0.0) + d.damage

    def _build_diff_entries(
        g_tot_map: Dict[float, float],
        g_atk_map: Dict[float, Set[str]],
        g_cat_map: Dict[float, Dict[str, float]],
        s_tot_map: Dict[float, float],
        s_cat_map: Dict[float, Dict[str, float]],
    ) -> Tuple[List[TurnDiffEntry], float]:
        avs = sorted(set(g_tot_map.keys()) | set(s_tot_map.keys()))
        entries: List[TurnDiffEntry] = []
        max_e = 0.0
        for av_k in avs:
            gd = g_tot_map.get(av_k, 0.0)
            sd = s_tot_map.get(av_k, 0.0)
            if gd > 0.0:
                err = abs(sd - gd) / gd
            else:
                err = 1.0 if sd > 0.0 else 0.0
            max_e = max(max_e, err)
            cats = sorted(set(g_cat_map.get(av_k, {}).keys()) | set(s_cat_map.get(av_k, {}).keys()))
            breakdown = {c: (g_cat_map.get(av_k, {}).get(c, 0.0), s_cat_map.get(av_k, {}).get(c, 0.0)) for c in cats}
            entries.append(
                TurnDiffEntry(
                    av=av_k,
                    gt_total=gd,
                    sim_total=sd,
                    err=err,
                    attackers=sorted(g_atk_map.get(av_k, set())),
                    breakdown=breakdown,
                )
            )
        return entries, max_e

    turn_diffs, max_turn_err = _build_diff_entries(gt_by_av, gt_atks, gt_cat, sim_by_av, sim_cat)
    dot_diffs, _ = _build_diff_entries(gt_dot_by_av, gt_dot_atks, gt_dot_cat, sim_dot_by_av, sim_dot_cat)

    gold_tot = float(rep["golden_total_damage"])
    sim_tot = float(rep["sim_total_damage"])
    tot_err = abs(sim_tot - gold_tot) / gold_tot if gold_tot > 0 else 0.0
    forced_recs = [r for r in traj.records if r.mode in ("forced", "failed")]
    forced_or_failed = len(forced_recs)
    forced_spirit_details = [
        f"[{r.mode}] av={r.official_av:.2f} sid={r.skill_id} name={r.name} fired_av={r.fired_av}"
        for r in forced_recs
    ]

    # 比对敌方回合实际命中我方本体集合 vs 日志提取受击集合（1 对 1 按 TurnBegin 对齐）
    used_sim_rec: Set[int] = set()
    for h in meta.enemy_hits:
        if not h.hit_allies:
            continue
        log_set = {nm for nm in h.hit_allies if not str(nm).startswith("UID_")}
        has_aoe_sp_union = bool(h.had_hp_drop and len(h.sp_gain_counts) >= 3)
        if not log_set and not has_aoe_sp_union:
            continue
        expected_name = meta.enemy_uid_map.get(h.enemy_uid, f"UID_{h.enemy_uid}")
        best_idx: Optional[int] = None
        best_dt = 0.25
        for idx, (_tseq, s_av, s_atk, _s_tgts, _s_sp_tgts, _sk_meta) in enumerate(sim_enemy_turn_records):
            if idx in used_sim_rec or not _s_tgts:
                continue
            dt = abs(s_av - h.av)
            if dt <= best_dt:
                if s_atk == expected_name or best_idx is None:
                    best_dt = dt
                    best_idx = idx
                    if s_atk == expected_name and dt <= 0.05:
                        break
        if best_idx is not None:
            used_sim_rec.add(best_idx)
            _tseq, _s_av, s_atk, raw_sim_set, raw_sp_set, (sk_id, sk_key, exp_scope, exp_hits) = sim_enemy_turn_records[best_idx]
            # 多段低额全体 AoE（如呼雷 Skill03）可能因单段扣血小未全入 hit_allies，仅全体技能从 sp_gain_counts 补全员
            use_sp_union = bool(exp_scope == "AllEnemy" and has_aoe_sp_union)
            if use_sp_union:
                log_set |= {nm for nm, cnt in h.sp_gain_counts.items() if cnt > 0 and not str(nm).startswith("UID_")}
            if not log_set:
                continue
            raw_set = (raw_sim_set | raw_sp_set) if use_sp_union else raw_sim_set
            sim_set = {nm for nm in raw_set if not str(nm).startswith("UID_")}
            if sim_set != log_set:
                enemy_hit_mismatches.append(
                    EnemyHitMismatch(
                        av=round(h.av, 2),
                        enemy_name=s_atk,
                        log_hits=tuple(sorted(log_set)),
                        sim_hits=tuple(sorted(sim_set)),
                        skill_id=sk_id,
                        skill_key=sk_key,
                        expected_scope=exp_scope,
                        expected_hits=exp_hits,
                    )
                )
        else:
            if has_aoe_sp_union:
                log_set |= {nm for nm, cnt in h.sp_gain_counts.items() if cnt > 0 and not str(nm).startswith("UID_")}
            if not log_set:
                continue
            enemy_hit_mismatches.append(
                EnemyHitMismatch(
                    av=round(h.av, 2),
                    enemy_name=expected_name,
                    log_hits=tuple(sorted(log_set)),
                    sim_hits=(),
                )
            )

    report = ReconcileReport(
        meta=meta,
        stage_mode=stage_mode,
        plugin_mode=plugin_mode,
        turn_matched=traj.replay.turn_matched,
        turn_total=traj.replay.turn_total,
        ult_matched=traj.replay.ult_matched,
        ult_total=traj.replay.ult_total,
        sp_granted=traj.sp_granted,
        memoria_granted=traj.memoria_granted,
        presence_grants=traj.presence_grants,
        forced_or_failed=forced_or_failed,
        golden_total_damage=gold_tot,
        sim_total_damage=sim_tot,
        total_err=tot_err,
        max_turn_err=max_turn_err,
        turn_diffs=turn_diffs,
        dot_diffs=dot_diffs,
        inferred_memosprite_hits=inferred_hits,
        unresolved_ambiguous_slots=len(ambiguous_slots),
        enemy_hit_mismatches=enemy_hit_mismatches,
        ult_energy_granted=float(getattr(traj, "ult_energy_granted", 0.0) or 0.0),
        forced_spirit_details=forced_spirit_details,
    )
    return report, ambiguous_slots, crit_records


def reconcile_log(
    log_path: str,
    *,
    db: Optional[CharacterDB] = None,
    loader: Optional[GameDataLoader] = None,
    team_override: Optional[Sequence[str]] = None,
    loadouts: Optional[Dict[int, Any]] = None,
    force_data_driven: bool = False,
    use_existing_plugin: bool = True,
    resolve_memosprites: bool = True,
    av_budget: Optional[float] = None,
    max_tl_av: Optional[float] = None,
    threshold: float = 0.0001,
    extra_maze_buff_ids: Sequence[int] = (),
    meta: Optional[LogMetadata] = None,
    golden: Optional[Any] = None,
    timeline: Optional[List[Any]] = None,
    on_sim_ready: Optional[Callable[[Any], None]] = None,
    initial_energies: Optional[Mapping[Union[int, str], float]] = None,
    technique_users: Optional[Sequence[str]] = None,
    resolve_dots: bool = True,
    resolve_chances: bool = True,
) -> ReconcileReport:
    """对任意官方战斗日志执行端到端 VM 对账并返回逐动诊断报告。"""
    char_db = db if db is not None else CharacterDB().load(DEFAULT_CHAR_DB_PATH)
    vm_loader = loader if loader is not None else GameDataLoader()
    stage_factory = StageFactory(game_loader=vm_loader)

    if meta is None or (team_override and list(team_override) != list(meta.team_names)):
        meta = extract_log_metadata(log_path, db=char_db, team_override=team_override)
    g = golden if golden is not None else parse_golden_jsonl(log_path)
    tl = list(timeline) if timeline is not None else extract_timeline(log_path)
    if max_tl_av is not None:
        tl = [item for item in tl if item.av < max_tl_av]

    plugin_fn: Optional[Callable[[Any], None]] = None
    non_crits: Set[Any] = set()
    if use_existing_plugin:
        plugin_fn, non_crits = _try_load_existing_plugin(meta.tag)

    overrides: Dict[Tuple[float, int, str], Tuple[str, ...]] = {}
    aha_dmg_overrides: Dict[Tuple[int, str], float] = {}
    randcfg_overrides: Dict[RngSlotKey, int] = {}
    chance_overrides: Dict[RngSlotKey, bool] = {}
    has_shielded_aha = any(a.shielded_enemy_uids for a in meta.aha_turns)
    sim_enemy_hp: Dict[Tuple[float, str], float] = {}
    rng_trace: List[RngTraceEntry] = []
    sim_dot_hits: List[SimDotHit] = []
    hit_targets_by_av: Dict[float, Set[str]] = {}

    def _exec_pass(
        *,
        ov: Optional[Dict[Tuple[float, int, str], Tuple[str, ...]]] = None,
        rc_ov: Optional[Dict[RngSlotKey, int]] = None,
        ch_ov: Optional[Dict[RngSlotKey, bool]] = None,
        budget: Optional[float] = av_budget,
        rec_crits: bool = True,
        track_hp: bool = False,
        ready_cb: Optional[Callable[[Any], None]] = on_sim_ready,
        record_rng: bool = True,
    ) -> Tuple[ReconcileReport, List[AmbiguousMemospriteSlot], List[Tuple[float, int, int, str, float, float, float]]]:
        if record_rng:
            rng_trace.clear()
            sim_dot_hits.clear()
            hit_targets_by_av.clear()
        return _run_single_pass(
            log_path,
            meta,
            g,
            tl,
            char_db=char_db,
            vm_loader=vm_loader,
            force_data_driven=force_data_driven,
            plugin_fn=plugin_fn,
            non_crits=non_crits,
            av_budget=budget,
            loadouts=loadouts,
            memosprite_overrides=overrides if ov is None else ov,
            aha_dmg_overrides=aha_dmg_overrides,
            sim_enemy_hp_out=sim_enemy_hp if (plugin_fn is None and has_shielded_aha and track_hp) else None,
            record_crits=rec_crits,
            extra_maze_buff_ids=extra_maze_buff_ids,
            on_sim_ready=ready_cb,
            initial_energies=initial_energies,
            technique_users=technique_users,
            randcfg_overrides=randcfg_overrides if rc_ov is None else rc_ov,
            chance_overrides=chance_overrides if ch_ov is None else ch_ov,
            rng_trace_out=rng_trace if (plugin_fn is None and record_rng) else None,
            sim_dot_hits_out=sim_dot_hits if (plugin_fn is None and record_rng) else None,
            hit_targets_out=hit_targets_by_av if (plugin_fn is None and record_rng) else None,
            stage_factory=stage_factory,
        )

    report, ambiguous_slots, crit_records = _exec_pass(track_hp=True)

    non_crit_details: List[str] = []
    seen_nc_states: Set[frozenset] = {frozenset(non_crits)}

    def _converge_non_crits(start_round: int, max_rounds: int, track_hp: bool) -> bool:
        nonlocal non_crits, report, ambiguous_slots, crit_records
        any_changed = False
        for idx in range(max_rounds):
            r_idx = start_round + idx
            newly_detected = _detect_non_crits_from_trace(
                g, crit_records, details_out=non_crit_details, round_idx=r_idx
            ) - non_crits
            stale_nc = (
                _prune_stale_non_crits(
                    g, crit_records, non_crits, details_out=non_crit_details, round_idx=r_idx
                )
                if plugin_fn is None and non_crits
                else set()
            )
            next_nc = (set(non_crits) - stale_nc) | newly_detected
            if next_nc == non_crits or frozenset(next_nc) in seen_nc_states:
                break
            non_crits = next_nc
            seen_nc_states.add(frozenset(non_crits))
            any_changed = True
            if track_hp:
                sim_enemy_hp.clear()
            report, ambiguous_slots, crit_records = _exec_pass(track_hp=track_hp)
        return any_changed

    # 自动检测未暴击 (act_idx, hit_idx) 并收敛（允许级联收敛，并自动剔除因早期偏差导致的过期误判）
    _converge_non_crits(0, 16, track_hp=True)

    # 被特殊护盾吸收的阿哈回合伤害：由首个破盾回合的 HP+盾 守恒反推精确吸收量
    if plugin_fn is None and has_shielded_aha and report.max_turn_err >= threshold:
        bad_turns = [td for td in report.turn_diffs if td.err >= threshold]
        if bad_turns:
            first_bad = bad_turns[0]
            shielded_prec = [
                (i, a) for i, a in enumerate(meta.aha_turns)
                if a.av < first_bad.av and a.shielded_enemy_uids
            ]
            if shielded_prec:
                aha_i, aha_rec = shielded_prec[-1]
                calibrated = False
                for euid in aha_rec.shielded_enemy_uids:
                    ename = meta.enemy_uid_map.get(euid, "")
                    if not ename:
                        continue
                    av_k = round(first_bad.av, 2)
                    log_hp = meta.enemy_hp_at_turn_end.get((av_k, ename))
                    sim_hp = sim_enemy_hp.get((av_k, ename))
                    if log_hp is not None and sim_hp is not None and abs(sim_hp - log_hp) > 1.0:
                        delta_aha = (sim_hp - log_hp) - (first_bad.gt_total - first_bad.sim_total)
                        base_aha = sum(
                            float(d) for eu, d in aha_rec.enemy_damages
                            if meta.enemy_uid_map.get(eu) == ename
                        )
                        if abs(delta_aha) > 1.0 and base_aha + delta_aha > 0.0:
                            aha_dmg_overrides[(aha_i, ename)] = base_aha + delta_aha
                            calibrated = True
                if calibrated:
                    report, ambiguous_slots, crit_records = _exec_pass(track_hp=False)

    committed_keys: Set[Tuple[float, int, str]] = set()

    def _run_resolve_ambiguous(*, allow_skip_earlier: bool = False) -> bool:
        nonlocal report, ambiguous_slots, non_crits
        if not (plugin_fn is None and resolve_memosprites and ambiguous_slots):
            return False

        def _later_key(rep: ReconcileReport, focus_av: float) -> Tuple[float, float, float]:
            later_bad = [td for td in rep.turn_diffs if td.av > focus_av + 0.05 and td.err >= threshold]
            if later_bad:
                return (-later_bad[0].av, round(later_bad[0].err, 6), rep.total_err)
            return (float("-inf"), 0.0, rep.total_err)

        def _eval_trial(
            trial_rep: ReconcileReport,
            best_rep: ReconcileReport,
            best_err: float,
            focus_av: float,
        ) -> Optional[float]:
            """评估候选 trial 是否优于当前 best，不劣化更早回合且优先解决后续分叉。"""
            orig_earlier = {
                round(td.av, 2): td.err for td in best_rep.turn_diffs if td.av < focus_av - 0.05
            }
            if any(
                td.av < focus_av - 0.05
                and td.err >= max(threshold, orig_earlier.get(round(td.av, 2), 0.0) + 1e-6)
                for td in trial_rep.turn_diffs
            ):
                return None
            trial_td = next((td for td in trial_rep.turn_diffs if abs(td.av - focus_av) < 0.05), None)
            trial_err = trial_td.err if trial_td is not None else 1.0
            if trial_err < threshold <= best_err:
                return trial_err
            if trial_err < threshold and best_err < threshold:
                if _later_key(trial_rep, focus_av) < _later_key(best_rep, focus_av):
                    return trial_err
                return None
            if trial_err >= threshold and best_err >= threshold and trial_err + 1e-4 < best_err:
                return trial_err
            return None

        any_committed = False
        tried_for_focus: Set[Tuple[float, Tuple[float, int, str]]] = set()
        for _round in range(12):
            bad_turns = [
                td
                for td in report.turn_diffs
                if td.err >= threshold and (av_budget is None or td.av <= float(av_budget) + 1e-6)
            ]
            if not bad_turns:
                break
            first_bad = None
            preceding = []
            cand_bad_list = bad_turns if allow_skip_earlier else bad_turns[:1]
            for cand_td in cand_bad_list:
                cand_focus = round(cand_td.av, 2)
                cand_prec = [
                    slot
                    for slot in ambiguous_slots
                    if slot.av <= cand_td.av + 0.05
                    and slot.key not in committed_keys
                    and (cand_focus, slot.key) not in tried_for_focus
                ]
                if cand_prec:
                    first_bad = cand_td
                    preceding = cand_prec
                    break
            if first_bad is None or not preceding:
                break
            focus_av_k = round(first_bad.av, 2)
            probe_b = min(float(av_budget), first_bad.av + 0.25) if av_budget is not None else (first_bad.av + 0.25)
            improved_any = False
            cand_slots = [
                slot
                for _, slot in sorted(
                    enumerate(preceding[-8:]),
                    key=lambda pair: (-round(pair[1].av, 2), pair[0]),
                )
            ]
            for slot in cand_slots:
                tried_for_focus.add((focus_av_k, slot.key))
                best_choice = slot.default_choice
                best_err = first_bad.err
                best_report = report
                for cand in slot.candidates:
                    if cand == slot.default_choice:
                        continue
                    trial_ov = dict(overrides)
                    trial_ov[slot.key] = cand
                    trial_rep, _, _ = _exec_pass(
                        ov=trial_ov, budget=probe_b, rec_crits=False, ready_cb=None, record_rng=False
                    )
                    new_err = _eval_trial(trial_rep, best_report, best_err, first_bad.av)
                    if new_err is not None:
                        best_err = new_err
                        best_choice = cand
                        best_report = trial_rep
                        if best_err < threshold:
                            break
                if best_choice != slot.default_choice:
                    if best_err < threshold:
                        committed_keys.add(slot.key)
                    overrides[slot.key] = best_choice
                    report, ambiguous_slots, new_crits = _exec_pass(track_hp=False)
                    crit_records.clear()
                    crit_records.extend(new_crits)
                    any_committed = True
                    improved_any = True
                    break
            if not improved_any:
                if allow_skip_earlier:
                    continue
                break

        if any_committed:
            for _nc_round in range(2):
                newly_detected = _detect_non_crits_from_trace(g, crit_records) - non_crits
                if not newly_detected:
                    break
                non_crits = set(non_crits) | newly_detected
                report, ambiguous_slots, new_crits = _exec_pass(track_hp=False)
                crit_records.clear()
                crit_records.extend(new_crits)
        return any_committed

    _run_resolve_ambiguous(allow_skip_earlier=any(s.kind == "retarget_shuffle" for s in ambiguous_slots))

    # Layer-4 通用 DoT RNG 求解与 non_crits 联合收敛（优先于通用 CHANCE 求解，避免 DoT 分支错配触发冗余 CHANCE 试探）
    def _has_budget_dot_err(rep: ReconcileReport) -> bool:
        return any(
            d.err >= threshold and (av_budget is None or d.av <= float(av_budget) + 1e-6)
            for d in rep.dot_diffs
        )

    dot_rng_details: List[str] = []
    gt_dot_hits_cache: Optional[List[Any]] = None

    def _run_resolve_dots(round_base: int = 100) -> bool:
        nonlocal report, randcfg_overrides, chance_overrides, gt_dot_hits_cache
        if not (resolve_dots and plugin_fn is None and _has_budget_dot_err(report)):
            return False
        if gt_dot_hits_cache is None:
            gt_dot_hits_cache = extract_gt_dot_hits(log_path, meta=meta, char_db=char_db)
        if not gt_dot_hits_cache:
            return False
        effective_final_av = float(av_budget) if av_budget is not None else 0.0

        def _dot_probe(
            rc_ov: Dict[RngSlotKey, int],
            ch_ov: Dict[RngSlotKey, bool],
            probe_budget: Optional[float],
            rec_crits: bool,
        ) -> Tuple[ReconcileReport, List[RngTraceEntry], List[SimDotHit]]:
            p_rep, _, p_crits = _exec_pass(
                rc_ov=rc_ov,
                ch_ov=ch_ov,
                budget=probe_budget,
                rec_crits=rec_crits,
                track_hp=False,
                ready_cb=on_sim_ready if rec_crits else None,
            )
            if rec_crits:
                crit_records.clear()
                crit_records.extend(p_crits)
            return p_rep, list(rng_trace), list(sim_dot_hits)

        any_dot_pass = False
        for _dot_outer in range(3):
            if not _has_budget_dot_err(report):
                break
            dot_changed, report, cur_trace, cur_dots, randcfg_overrides, chance_overrides = resolve_dot_rng(
                gt_hits=gt_dot_hits_cache,
                initial_report=report,
                initial_trace=rng_trace,
                initial_sim_dots=sim_dot_hits,
                probe_runner=_dot_probe,
                randcfg_overrides=randcfg_overrides,
                chance_overrides=chance_overrides,
                final_av=effective_final_av,
                threshold=threshold,
                details_out=dot_rng_details,
            )
            rng_trace[:] = cur_trace
            sim_dot_hits[:] = cur_dots
            nc_changed = _converge_non_crits(round_base + _dot_outer * 10, 4, track_hp=False)
            if dot_changed or nc_changed:
                any_dot_pass = True
            if not dot_changed and not nc_changed:
                break
        return any_dot_pass

    _run_resolve_dots(round_base=40)

    # Layer-4 非 DoT 概率负面状态（CHANCE / MOD_CHANCE）抵抗自动求解：仅针对可抵抗的玩家->敌方 AddModifier
    resolved_ch_keys: Set[RngSlotKey] = set()

    def _run_resolve_chances() -> bool:
        nonlocal report, ambiguous_slots
        if not (resolve_chances and plugin_fn is None and rng_trace):
            return False
        global _FORK_PROBE_CTX
        ch_any_changed = False
        tried_patches: Set[Tuple[RngSlotKey, ...]] = set()
        tried_bad_avs: Set[float] = set()
        ch_err_floor = max(threshold, 1e-4)
        ch_early_stop = max(threshold, 2e-5)
        consecutive_misses = 0
        probe_pool: Any = None
        n_probe_workers = min(6, max(1, (os.cpu_count() or 1) - 1))
        can_fork_probe = (
            n_probe_workers >= 2
            and os.name == "posix"
            and "fork" in multiprocessing.get_all_start_methods()
            and multiprocessing.current_process().name == "MainProcess"
            and not os.environ.get("PYTEST_XDIST_WORKER")
            and threading.active_count() == 1
            and os.environ.get("STARRAIL_DISABLE_FORK_PROBE", "") not in ("1", "true", "TRUE")
        )
        try:
            for _ch_round in range(24):
                bad_turns = [
                    td
                    for td in report.turn_diffs
                    if td.err >= ch_err_floor
                    and (av_budget is None or td.av <= float(av_budget) + 1e-6)
                    and round(td.av, 2) not in tried_bad_avs
                ]
                if not bad_turns:
                    break
                first_bad = bad_turns[0]
                cand_entries = [
                    e
                    for e in rng_trace
                    if e.kind in ("CHANCE", "MOD_CHANCE")
                    and e.av <= first_bad.av + 0.05
                    and e.key not in resolved_ch_keys
                ]
                if not cand_entries:
                    tried_bad_avs.add(round(first_bad.av, 2))
                    continue
                probe_b = min(float(av_budget), first_bad.av + 0.25) if av_budget is not None else (first_bad.av + 0.25)
                orig_earlier_errs = {
                    round(td.av, 2): td.err for td in report.turn_diffs if td.av < first_bad.av - 0.05
                }
                # 按最小扰动优先排序：先尝试所有单目标 (t_grp / b_grp)，再尝试同行动多目标组 (a_grp)，最后单槽翻转
                single_target_groups: List[Tuple[Tuple[RngSlotKey, ...], Dict[RngSlotKey, bool]]] = []
                multi_target_groups: List[Tuple[Tuple[RngSlotKey, ...], Dict[RngSlotKey, bool]]] = []
                single_slot_groups: List[Tuple[Tuple[RngSlotKey, ...], Dict[RngSlotKey, bool]]] = []
                seen_patches: Set[Tuple[RngSlotKey, ...]] = set()
                seen_tg: Set[Tuple[float, int, str, str, str]] = set()
                seen_btg: Set[Tuple[float, int, str, str, str]] = set()
                seen_g: Set[Tuple[float, int, str, str]] = set()
                ordered_tgs: List[Tuple[float, int, str, str, str]] = []
                for e in reversed(cand_entries):
                    tgk = (e.av, e.action_seq, e.caster_id, e.target_id, e.ability_name)
                    if tgk not in seen_tg:
                        seen_tg.add(tgk)
                        ordered_tgs.append(tgk)
                        if len(ordered_tgs) >= 32:
                            break
                for tgk in ordered_tgs:
                    t_grp = [
                        x
                        for x in cand_entries
                        if (x.av, x.action_seq, x.caster_id, x.target_id, x.ability_name) == tgk
                    ]
                    if t_grp:
                        t_keys = tuple(x.key for x in t_grp)
                        if t_keys not in seen_patches:
                            seen_patches.add(t_keys)
                            single_target_groups.append((t_keys, {x.key: not bool(x.chosen_idx) for x in t_grp}))
                    base_ab = tgk[4].split(":", 1)[0]
                    btgk = (tgk[0], tgk[1], tgk[2], tgk[3], base_ab)
                    if btgk not in seen_btg:
                        seen_btg.add(btgk)
                        b_grp = [
                            x
                            for x in cand_entries
                            if (x.av, x.action_seq, x.caster_id, x.target_id, x.ability_name.split(":", 1)[0]) == btgk
                        ]
                        if len(t_grp) < len(b_grp) <= 12:
                            b_keys = tuple(x.key for x in b_grp)
                            if b_keys not in seen_patches:
                                seen_patches.add(b_keys)
                                single_target_groups.append((b_keys, {x.key: not bool(x.chosen_idx) for x in b_grp}))
                    gk = (tgk[0], tgk[1], tgk[2], tgk[4])
                    if gk not in seen_g:
                        seen_g.add(gk)
                        a_grp = [
                            x
                            for x in cand_entries
                            if (x.av, x.action_seq, x.caster_id, x.ability_name) == gk
                        ]
                        if len(t_grp) < len(a_grp) <= 12:
                            a_keys = tuple(x.key for x in a_grp)
                            if a_keys not in seen_patches:
                                seen_patches.add(a_keys)
                                multi_target_groups.append((a_keys, {x.key: not bool(x.chosen_idx) for x in a_grp}))
                            # 仅对当前焦点 AV 的 3 目标扩散行动补充 2-目标子集组合（C(3,2)=3），避免历史行动组合爆炸
                            if abs(gk[0] - first_bad.av) < 0.05:
                                by_tgt: Dict[str, List[RngTraceEntry]] = {}
                                for x in a_grp:
                                    by_tgt.setdefault(x.target_id, []).append(x)
                                if len(by_tgt) == 3:
                                    tgt_lists = list(by_tgt.values())
                                    for i_t in range(len(tgt_lists)):
                                        for j_t in range(i_t + 1, len(tgt_lists)):
                                            pair_grp = tgt_lists[i_t] + tgt_lists[j_t]
                                            pair_keys = tuple(x.key for x in pair_grp)
                                            if pair_keys not in seen_patches:
                                                seen_patches.add(pair_keys)
                                                multi_target_groups.append(
                                                    (pair_keys, {x.key: not bool(x.chosen_idx) for x in pair_grp})
                                                )
                for e in reversed(cand_entries[-32:]):
                    s_keys = (e.key,)
                    if s_keys not in seen_patches:
                        tg_cnt = sum(
                            1
                            for x in cand_entries
                            if (x.av, x.action_seq, x.caster_id, x.target_id, x.ability_name)
                            == (e.av, e.action_seq, e.caster_id, e.target_id, e.ability_name)
                        )
                        if tg_cnt <= 2:
                            seen_patches.add(s_keys)
                            single_slot_groups.append((s_keys, {e.key: not bool(e.chosen_idx)}))

                focus_av_k = round(first_bad.av, 2)
                focus_targets = hit_targets_by_av.get(focus_av_k, set())

                # 对称目标消歧：当本回合出现负偏差 (sim < gt) 时，尝试把先前已判为抵抗 (False) 的单目标槽组
                # 与同 AV、同施法者、同技能的另一对称目标槽组整体互换 ({old_grp: True, alt_grp: False})，不劣化先前已归零回合。
                swap_groups: List[Tuple[Tuple[RngSlotKey, ...], Dict[RngSlotKey, bool]]] = []
                if first_bad.sim_total < first_bad.gt_total - max(0.5, first_bad.gt_total * 1e-4) and chance_overrides:
                    # 按 (av, caster_id, ability_name, target_id) 聚合历史 CHANCE/MOD_CHANCE 槽
                    by_act_tgt: Dict[Tuple[float, str, str, str], List[RngTraceEntry]] = {}
                    for tr_e in rng_trace:
                        if tr_e.kind not in ("CHANCE", "MOD_CHANCE") or tr_e.av > first_bad.av + 0.05:
                            continue
                        by_act_tgt.setdefault((tr_e.av, tr_e.caster_id, tr_e.ability_name, tr_e.target_id), []).append(tr_e)
                    seen_old_grp: Set[Tuple[float, str, str, str]] = set()
                    for old_e in reversed(rng_trace):
                        if old_e.kind not in ("CHANCE", "MOD_CHANCE") or old_e.av > first_bad.av + 0.05:
                            continue
                        if chance_overrides.get(old_e.key) is not False:
                            continue
                        if focus_targets and old_e.target_id not in focus_targets:
                            continue
                        old_gk = (old_e.av, old_e.caster_id, old_e.ability_name, old_e.target_id)
                        if old_gk in seen_old_grp:
                            continue
                        seen_old_grp.add(old_gk)
                        old_false_entries = [
                            x for x in by_act_tgt.get(old_gk, ()) if chance_overrides.get(x.key) is False
                        ]
                        if not old_false_entries:
                            continue
                        for (a_av, a_caster, a_ab, a_tgt), alt_entries in by_act_tgt.items():
                            if (
                                a_av == old_e.av
                                and a_caster == old_e.caster_id
                                and a_ab == old_e.ability_name
                                and a_tgt != old_e.target_id
                                and all(chance_overrides.get(x.key, True) is True for x in alt_entries)
                            ):
                                patch_d: Dict[RngSlotKey, bool] = {x.key: True for x in old_false_entries}
                                for x in alt_entries:
                                    patch_d[x.key] = False
                                sw_keys = tuple(patch_d.keys())
                                if sw_keys not in seen_patches:
                                    seen_patches.add(sw_keys)
                                    swap_groups.append((sw_keys, patch_d))

                def _order_tier(
                    grp_list: List[Tuple[Tuple[RngSlotKey, ...], Dict[RngSlotKey, bool]]]
                ) -> List[Tuple[Tuple[RngSlotKey, ...], Dict[RngSlotKey, bool]]]:
                    if not focus_targets:
                        return grp_list
                    hi = [item for item in grp_list if any(k[2] in focus_targets for k in item[0])]
                    lo = [item for item in grp_list if not any(k[2] in focus_targets for k in item[0])]
                    return hi + lo

                trial_groups = (
                    swap_groups
                    + _order_tier(single_target_groups)
                    + _order_tier(multi_target_groups)
                    + _order_tier(single_slot_groups)
                )
                pending_groups = [(kt, p) for kt, p in trial_groups if kt not in tried_patches]

                def _probe_group(patch_map: Dict[RngSlotKey, bool]) -> Tuple[bool, float]:
                    trial_ch = dict(chance_overrides)
                    trial_ch.update(patch_map)
                    t_rep, _, t_crits = _exec_pass(ch_ov=trial_ch, budget=probe_b, rec_crits=True, ready_cb=None, record_rng=False)
                    if any(
                        td.av < first_bad.av - 0.05
                        and td.err >= max(threshold, orig_earlier_errs.get(round(td.av, 2), 0.0) + 1e-6)
                        for td in t_rep.turn_diffs
                    ):
                        return True, 1.0
                    t_td = next((td for td in t_rep.turn_diffs if abs(td.av - first_bad.av) < 0.05), None)
                    return False, _calc_crit_adjusted_focus_err(g, t_td, t_crits, non_crits, threshold)

                best_keys: Optional[Tuple[RngSlotKey, ...]] = None
                best_patch: Optional[Dict[RngSlotKey, bool]] = None
                best_err = _calc_crit_adjusted_focus_err(g, first_bad, crit_records, non_crits, threshold)
                if can_fork_probe and len(pending_groups) >= 3 and probe_b >= 40.0:
                    if probe_pool is None:
                        _FORK_PROBE_CTX = {
                            "log_path": log_path,
                            "meta": meta,
                            "g": g,
                            "tl": tl,
                            "char_db": char_db,
                            "vm_loader": vm_loader,
                            "force_data_driven": force_data_driven,
                            "loadouts": loadouts,
                            "overrides": overrides,
                            "aha_dmg_overrides": aha_dmg_overrides,
                            "extra_maze_buff_ids": extra_maze_buff_ids,
                            "initial_energies": initial_energies,
                            "technique_users": technique_users,
                            "randcfg_overrides": randcfg_overrides,
                            "stage_factory": stage_factory,
                            "threshold": threshold,
                        }
                        probe_pool = multiprocessing.get_context("fork").Pool(n_probe_workers)
                    nc_snap = set(non_crits)
                    found_early = False
                    for b_start in range(0, len(pending_groups), n_probe_workers):
                        batch = pending_groups[b_start : b_start + n_probe_workers]
                        worker_args = []
                        for _kt, patch in batch:
                            trial_ch = dict(chance_overrides)
                            trial_ch.update(patch)
                            worker_args.append((trial_ch, nc_snap, probe_b, first_bad.av, orig_earlier_errs))
                        batch_res = probe_pool.map(_chance_probe_worker, worker_args)
                        for (keys_t, patch), (regressed, t_err) in zip(batch, batch_res):
                            if regressed:
                                continue
                            if t_err + 1e-5 < best_err:
                                best_err = t_err
                                best_keys = keys_t
                                best_patch = patch
                                if t_err < ch_early_stop:
                                    found_early = True
                                    break
                        if found_early:
                            break
                else:
                    for keys_t, patch in pending_groups:
                        regressed, t_err = _probe_group(patch)
                        if regressed:
                            continue
                        if t_err + 1e-5 < best_err:
                            best_err = t_err
                            best_keys = keys_t
                            best_patch = patch
                            if t_err < ch_early_stop:
                                break
                if best_patch is not None:
                    ch_any_changed = True
                    consecutive_misses = 0
                    if best_keys is not None:
                        tried_patches.add(best_keys)
                    chance_overrides.update(best_patch)
                    min_patch_av = min(float(k[0]) for k in best_patch.keys())
                    tried_bad_avs = {a for a in tried_bad_avs if a < min_patch_av - 0.05}
                    prev_nc_len = len(non_crits)
                    report, ambiguous_slots, new_ch_crits = _exec_pass(track_hp=False)
                    crit_records.clear()
                    crit_records.extend(new_ch_crits)
                    _converge_non_crits(50 + _ch_round * 4, 4, track_hp=False)
                    nc_changed = len(non_crits) != prev_nc_len
                    post_td = next((td for td in report.turn_diffs if abs(td.av - first_bad.av) < 0.05), None)
                    post_err = post_td.err if post_td is not None else 1.0
                    if (
                        post_err < ch_err_floor
                        or (
                            not nc_changed
                            and (
                                len(best_patch) == 1
                                or len({(k[0], k[1], k[2], k[3]) for k in best_patch}) == 1
                            )
                        )
                    ):
                        resolved_ch_keys.update(best_patch.keys())
                else:
                    tried_bad_avs.add(round(first_bad.av, 2))
                    consecutive_misses += 1
                    if (
                        (first_bad.err >= 0.99 and consecutive_misses >= 2)
                        or (report.turn_matched < report.turn_total and consecutive_misses >= 3)
                        or consecutive_misses >= 6
                    ):
                        break
        finally:
            if probe_pool is not None:
                probe_pool.close()
                probe_pool.join()
            _FORK_PROBE_CTX = None
        return ch_any_changed

    if _run_resolve_chances():
        _run_resolve_dots(round_base=100)

    for _post_round in range(4):
        has_budget_err = any(
            td.err >= threshold and (av_budget is None or td.av <= float(av_budget) + 1e-6)
            for td in report.turn_diffs
        )
        if not (has_budget_err and plugin_fn is None and resolve_memosprites and ambiguous_slots):
            break
        if not _run_resolve_ambiguous(allow_skip_earlier=True):
            break
        _run_resolve_dots(round_base=80 + _post_round * 10)
        if _run_resolve_chances():
            _run_resolve_dots(round_base=85 + _post_round * 10)

    report.non_crits = set(non_crits)
    report.non_crit_details = list(non_crit_details)
    report.dot_rng_details = list(dot_rng_details)
    return report
