# coding: utf-8
"""VM 端到端对账执行器（纯单遍 V2 在线真值回放与对账）。"""

from __future__ import annotations

from typing import Any, Callable, Dict, List, Mapping, Optional, Sequence, Set, Tuple, Union

from simulator.db.character_db import CharacterDB
from simulator.golden import (
    attach_exact_crit_oracle,
    diff_sequences,
    extract_timeline,
    parse_golden_jsonl,
    run_trajectory_replay,
)
from simulator.vm.factory import (
    build_vm_team,
    extract_relic_set_pairs,
    has_complete_pre_battle_panel,
)
from simulator.vm.loader import GameDataLoader
from simulator.vm.reconcile.auto_rng import (
    attach_auto_rng_plugin,
    attach_retarget_shuffle_provider,
    attach_v2_rng_truth_providers,
)
from simulator.vm.reconcile.metadata import extract_log_metadata
from simulator.vm.reconcile.models import (
    DEFAULT_CHAR_DB_PATH,
    ActionDiffEntry,
    EnemyHitMismatch,
    LogMetadata,
    ReconcileReport,
    TurnDiffEntry,
    load_optional_char_db,
)
from simulator.vm.stage_factory import StageFactory
from simulator.vm.stage_sim_adapter import build_data_driven_stage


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


def _require_complete_pre_battle_panels(meta: LogMetadata, log_path: str) -> None:
    """V2 日志必须携带最新版 Veritas 录制的完整战前面板，否则明确报错而非静默降级。"""
    pb_by_uid: Dict[int, Mapping[str, Any]] = {}
    for pb in getattr(meta, "v2_pre_battle_team", ()) or ():
        if not isinstance(pb, Mapping):
            continue
        uid = int(pb.get("uid") or 0)
        if uid > 0:
            pb_by_uid[uid] = pb
    missing = [
        int(uid)
        for uid in (getattr(meta, "team_uids", ()) or ())
        if not has_complete_pre_battle_panel(pb_by_uid.get(int(uid)))
    ]
    if missing:
        raise ValueError(
            f"V2 日志缺少完整战前面板: {log_path} (uid={missing})；请使用新版 Veritas 重新录制后再对账。"
        )


def _run_single_pass(
    log_path: str,
    meta: LogMetadata,
    g: Any,
    tl: List[Any],
    *,
    char_db: CharacterDB,
    vm_loader: GameDataLoader,
    force_data_driven: bool,
    non_crits: Set[Any],
    av_budget: Optional[float],
    loadouts: Optional[Dict[int, Any]] = None,
    extra_maze_buff_ids: Sequence[int] = (),
    on_sim_ready: Optional[Callable[[Any], None]] = None,
    pre_battle_hook: Optional[Callable[[Any], None]] = None,
    initial_energies: Optional[Mapping[Union[int, str], float]] = None,
    technique_users: Optional[Sequence[str]] = None,
    stage_factory: Optional[StageFactory] = None,
    skill_levels_by_uid: Optional[Mapping[int, Mapping[str, int]]] = None,
    disabled_traces_by_uid: Optional[Mapping[int, Sequence[str]]] = None,
) -> ReconcileReport:
    effective_loadouts = loadouts
    v2_pre_battle_by_uid: Dict[int, Mapping[str, Any]] = {}
    for pb in (getattr(meta, "v2_pre_battle_team", ()) or ()):
        pu = int(pb.get("uid") or 0)
        if pu > 0:
            v2_pre_battle_by_uid[pu] = pb
    v2_relics_by_uid = getattr(meta, "v2_relic_sets_by_uid", None) or {}
    if effective_loadouts is None and v2_pre_battle_by_uid:
        auto_loadouts: Dict[int, Any] = {}
        for uid_raw in meta.team_uids:
            uid_i = int(uid_raw)
            pb = v2_pre_battle_by_uid.get(uid_i)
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

    team_keys: List[Union[int, str]] = [int(u) for u in meta.team_uids]
    team = build_vm_team(
        team_keys,
        db=char_db,
        loader=vm_loader,
        loadouts=effective_loadouts,
        enhanced_avatars=meta.enhanced_avatars,
        pre_battle_panels=v2_pre_battle_by_uid or None,
        display_names=getattr(meta, "v2_avatar_names", None) or None,
        skill_levels_by_uid=skill_levels_by_uid,
        disabled_traces_by_uid=disabled_traces_by_uid,
    )
    def _pre_battle_rng_hook(sim_inst: Any) -> None:
        attach_retarget_shuffle_provider(sim_inst, meta)
        if meta.v2_has_modifier_stream:
            attach_v2_rng_truth_providers(sim_inst, meta)
        if callable(pre_battle_hook):
            pre_battle_hook(sim_inst)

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
        pre_battle_hook=_pre_battle_rng_hook,
    )

    online_non_crits: Set[Tuple[int, int]] = set(non_crits)
    online_non_crit_details: List[str] = []
    attach_exact_crit_oracle(
        sim,
        log_path=log_path,
        non_crits=non_crits,
        golden=g,
        enemy_uid_map=meta.enemy_uid_map,
        non_crits_out=online_non_crits,
        non_crit_details_out=online_non_crit_details,
    )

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
    if not getattr(sim, "enemy_uid_map", None) and meta.enemy_uid_map:
        sim.enemy_uid_map = dict(meta.enemy_uid_map)
    attach_auto_rng_plugin(sim, meta)
    if meta.v2_has_modifier_stream:
        attach_v2_rng_truth_providers(sim, meta)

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

    plugin_mode = (
        f"v2_truth({len([h for h in meta.enemy_hits if h.hit_allies or h.v2_hit_targets])} enemy hits, "
        f"{len(meta.aha_turns)} aha, {len(online_non_crits)} non_crits)"
    )

    gt_by_av: Dict[float, float] = {}
    gt_atks: Dict[float, Set[str]] = {}
    gt_cat: Dict[float, Dict[str, float]] = {}
    gt_aids: Dict[float, List[int]] = {}
    gt_ab_cat: Dict[float, Dict[str, float]] = {}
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
            if getattr(d, "action_id", None) is not None:
                aid_i = int(d.action_id)
                aid_lst = gt_aids.setdefault(av, [])
                if aid_i not in aid_lst:
                    aid_lst.append(aid_i)
            ab_cat = f"{cat}:{getattr(d, 'ability_name', None) or '-'}"
            gt_ab_cat.setdefault(av, {})[ab_cat] = gt_ab_cat.setdefault(av, {}).get(ab_cat, 0.0) + d.damage

    sim_by_av: Dict[float, float] = {}
    sim_cat: Dict[float, Dict[str, float]] = {}
    sim_aids: Dict[float, List[int]] = {}
    sim_ab_cat: Dict[float, Dict[str, float]] = {}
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
            if getattr(d, "action_id", None) is not None:
                aid_i = int(d.action_id)
                aid_lst = sim_aids.setdefault(av, [])
                if aid_i not in aid_lst:
                    aid_lst.append(aid_i)
            ab_cat = f"{cat}:{getattr(d, 'ability_name', None) or '-'}"
            sim_ab_cat.setdefault(av, {})[ab_cat] = sim_ab_cat.setdefault(av, {}).get(ab_cat, 0.0) + d.damage

    def _build_diff_entries(
        g_tot_map: Dict[float, float],
        g_atk_map: Dict[float, Set[str]],
        g_cat_map: Dict[float, Dict[str, float]],
        s_tot_map: Dict[float, float],
        s_cat_map: Dict[float, Dict[str, float]],
        *,
        g_aids_map: Optional[Dict[float, List[int]]] = None,
        s_aids_map: Optional[Dict[float, List[int]]] = None,
        g_ab_cat_map: Optional[Dict[float, Dict[str, float]]] = None,
        s_ab_cat_map: Optional[Dict[float, Dict[str, float]]] = None,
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
            g_ab_av = (g_ab_cat_map or {}).get(av_k, {})
            s_ab_av = (s_ab_cat_map or {}).get(av_k, {})
            ab_cats = sorted(set(g_ab_av.keys()) | set(s_ab_av.keys()))
            ab_breakdown = {c: (g_ab_av.get(c, 0.0), s_ab_av.get(c, 0.0)) for c in ab_cats}
            entries.append(
                TurnDiffEntry(
                    av=av_k,
                    gt_total=gd,
                    sim_total=sd,
                    err=err,
                    attackers=sorted(g_atk_map.get(av_k, set())),
                    breakdown=breakdown,
                    gt_action_ids=tuple((g_aids_map or {}).get(av_k, ())),
                    sim_action_ids=tuple((s_aids_map or {}).get(av_k, ())),
                    ability_breakdown=ab_breakdown,
                )
            )
        return entries, max_e

    def _build_action_diff_entries(
        g_turns: Sequence[Any],
        sim_turns: Sequence[Any],
    ) -> List[ActionDiffEntry]:
        def _collect_groups(turns: Sequence[Any]) -> Dict[float, List[Dict[str, Any]]]:
            by_av: Dict[float, List[Dict[str, Any]]] = {}
            bucket_idx_by_av: Dict[float, Dict[Optional[int], int]] = {}
            for t in turns:
                av_k = round(float(t.av), 2)
                for d in t.damages:
                    if d.damage_type == "DoT":
                        continue
                    raw_aid = getattr(d, "action_id", None)
                    aid_key = int(raw_aid) if raw_aid is not None else None
                    av_buckets = by_av.setdefault(av_k, [])
                    idx_map = bucket_idx_by_av.setdefault(av_k, {})
                    if aid_key not in idx_map:
                        idx_map[aid_key] = len(av_buckets)
                        av_buckets.append(
                            {
                                "aid": aid_key,
                                "total": 0.0,
                                "hits": 0,
                                "attackers": [],
                                "abilities": [],
                                "cat": {},
                            }
                        )
                    blk = av_buckets[idx_map[aid_key]]
                    dmg_f = float(d.damage)
                    blk["total"] += dmg_f
                    blk["hits"] += 1
                    if d.attacker not in blk["attackers"]:
                        blk["attackers"].append(d.attacker)
                    ab_nm = getattr(d, "ability_name", None) or ""
                    if ab_nm and ab_nm not in blk["abilities"]:
                        blk["abilities"].append(ab_nm)
                    ab_cat = f"{d.attacker}:{d.damage_type}:{ab_nm or '-'}"
                    blk["cat"][ab_cat] = blk["cat"].get(ab_cat, 0.0) + dmg_f
            return by_av

        gt_groups_by_av = _collect_groups(g_turns)
        sim_groups_by_av = _collect_groups(sim_turns)
        out: List[ActionDiffEntry] = []
        for av_k in sorted(set(gt_groups_by_av.keys()) | set(sim_groups_by_av.keys())):
            g_list = gt_groups_by_av.get(av_k, ())
            s_list = sim_groups_by_av.get(av_k, ())
            for idx in range(max(len(g_list), len(s_list))):
                gg = g_list[idx] if idx < len(g_list) else None
                sg = s_list[idx] if idx < len(s_list) else None
                gd = float(gg["total"]) if gg is not None else 0.0
                sd = float(sg["total"]) if sg is not None else 0.0
                err = (abs(sd - gd) / gd) if gd > 0.0 else (1.0 if sd > 0.0 else 0.0)
                g_cat_d = gg["cat"] if gg is not None else {}
                s_cat_d = sg["cat"] if sg is not None else {}
                cats = sorted(set(g_cat_d.keys()) | set(s_cat_d.keys()))
                bd = {c: (g_cat_d.get(c, 0.0), s_cat_d.get(c, 0.0)) for c in cats}
                attackers = list(dict.fromkeys([*(gg["attackers"] if gg is not None else ()), *(sg["attackers"] if sg is not None else ())]))
                abilities = list(dict.fromkeys([*(gg["abilities"] if gg is not None else ()), *(sg["abilities"] if sg is not None else ())]))
                out.append(
                    ActionDiffEntry(
                        av=av_k,
                        gt_action_id=gg["aid"] if gg is not None else None,
                        sim_action_id=sg["aid"] if sg is not None else None,
                        gt_total=gd,
                        sim_total=sd,
                        err=err,
                        gt_hits=int(gg["hits"]) if gg is not None else 0,
                        sim_hits=int(sg["hits"]) if sg is not None else 0,
                        attackers=attackers,
                        abilities=abilities,
                        breakdown=bd,
                    )
                )
        return out

    turn_diffs, max_turn_err = _build_diff_entries(
        gt_by_av,
        gt_atks,
        gt_cat,
        sim_by_av,
        sim_cat,
        g_aids_map=gt_aids,
        s_aids_map=sim_aids,
        g_ab_cat_map=gt_ab_cat,
        s_ab_cat_map=sim_ab_cat,
    )
    dot_diffs, _ = _build_diff_entries(gt_dot_by_av, gt_dot_atks, gt_dot_cat, sim_dot_by_av, sim_dot_cat)
    action_diffs = _build_action_diff_entries(g.turns, traj.replay.sequence.turns)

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
        if not log_set:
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
            _tseq, _s_av, s_atk, raw_sim_set, _raw_sp_set, (sk_id, sk_key, exp_scope, exp_hits) = sim_enemy_turn_records[best_idx]
            sim_set = {nm for nm in raw_sim_set if not str(nm).startswith("UID_")}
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
        action_diffs=action_diffs,
        enemy_hit_mismatches=enemy_hit_mismatches,
        ult_energy_granted=float(getattr(traj, "ult_energy_granted", 0.0) or 0.0),
        forced_spirit_details=forced_spirit_details,
        non_crits=set(online_non_crits),
        non_crit_details=list(online_non_crit_details),
    )
    return report


def reconcile_log(
    log_path: str,
    *,
    db: Optional[CharacterDB] = None,
    loader: Optional[GameDataLoader] = None,
    team_override: Optional[Sequence[str]] = None,
    loadouts: Optional[Dict[int, Any]] = None,
    force_data_driven: bool = False,
    av_budget: Optional[float] = None,
    max_tl_av: Optional[float] = None,
    threshold: float = 0.0001,
    extra_maze_buff_ids: Sequence[int] = (),
    meta: Optional[LogMetadata] = None,
    golden: Optional[Any] = None,
    timeline: Optional[List[Any]] = None,
    on_sim_ready: Optional[Callable[[Any], None]] = None,
    pre_battle_hook: Optional[Callable[[Any], None]] = None,
    initial_energies: Optional[Mapping[Union[int, str], float]] = None,
    technique_users: Optional[Sequence[str]] = None,
    skill_levels_by_uid: Optional[Mapping[int, Mapping[str, int]]] = None,
    disabled_traces_by_uid: Optional[Mapping[int, Sequence[str]]] = None,
) -> ReconcileReport:
    """对任意 V2 战斗日志执行纯单遍真值 VM 对账并返回逐动诊断报告。"""
    char_db = (
        db
        if db is not None
        else (load_optional_char_db(DEFAULT_CHAR_DB_PATH) if team_override else CharacterDB())
    )
    vm_loader = loader if loader is not None else GameDataLoader()
    stage_factory = StageFactory(game_loader=vm_loader)

    if meta is None or (team_override and list(team_override) != list(meta.team_names)):
        meta = extract_log_metadata(log_path, db=char_db, team_override=team_override)
    _require_complete_pre_battle_panels(meta, log_path)
    g = golden if golden is not None else parse_golden_jsonl(log_path)
    tl = list(timeline) if timeline is not None else extract_timeline(log_path)
    if max_tl_av is not None:
        tl = [item for item in tl if item.av < max_tl_av]

    effective_extra_buffs: Tuple[int, ...] = tuple(
        dict.fromkeys(
            [
                *(int(b) for b in getattr(meta, "auto_extra_maze_buff_ids", ()) or ()),
                *(int(b) for b in extra_maze_buff_ids),
            ]
        )
    )
    if technique_users is not None:
        effective_tech_users: Optional[Sequence[str]] = technique_users
    else:
        effective_tech_users = tuple(getattr(meta, "technique_users_from_log", ()) or ())
    effective_initial_energies = (
        initial_energies
        if initial_energies is not None
        else (meta.v2_pre_tech_initial_energies or None)
    )

    return _run_single_pass(
        log_path,
        meta,
        g,
        tl,
        char_db=char_db,
        vm_loader=vm_loader,
        force_data_driven=force_data_driven,
        non_crits=set(),
        av_budget=av_budget,
        loadouts=loadouts,
        extra_maze_buff_ids=effective_extra_buffs,
        on_sim_ready=on_sim_ready,
        pre_battle_hook=pre_battle_hook,
        initial_energies=effective_initial_energies,
        technique_users=effective_tech_users,
        stage_factory=stage_factory,
        skill_levels_by_uid=skill_levels_by_uid,
        disabled_traces_by_uid=disabled_traces_by_uid,
    )
