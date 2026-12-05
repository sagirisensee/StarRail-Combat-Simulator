# coding: utf-8
"""VM 端到端对账执行器（单遍 V2 真值回放与自动未暴击收敛）。"""

from __future__ import annotations

from typing import Any, Callable, Dict, List, Mapping, Optional, Sequence, Set, Tuple, Union

from simulator.db.character_db import CharacterDB
from simulator.status import StatType
from simulator.golden import (
    attach_exact_crit_oracle,
    diff_sequences,
    extract_timeline,
    parse_golden_jsonl,
    run_trajectory_replay,
)
from simulator.vm.factory import (
    _infer_loadout_from_profile,
    build_vm_team,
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
    AmbiguousMemospriteSlot,
    EnemyHitMismatch,
    InferredMemospriteHit,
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
) -> List[
    Tuple[
        Tuple[float, str, str],
        List[Tuple[int, int, bool, float, float, float]],
        List[Tuple[float, Optional[bool]]],
        bool,
    ]
]:
    gt_hits: Dict[Tuple[float, str, str], List[Tuple[float, Optional[bool]]]] = {}
    for t in g.turns:
        av = round(t.av, 2)
        for d in t.damages:
            if d.damage_type == "DoT":
                continue
            atk_base = str(d.attacker).replace(" (忆灵)", "")
            gt_hits.setdefault((av, atk_base, d.damage_type), []).append(
                (float(d.damage), getattr(d, "is_crit", None))
            )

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

    V2 日志若携带精确的 ``is_crit`` 真值，直接依据真值判定并防止误判；
    未提供 ``is_crit`` 字段时，保持仅检查有效暴击率 < 99.9% 且比值与 1 + CritDMG 偏差 < 6% 的防呆规则。
    """
    detected: Set[Tuple[int, int]] = set()
    for key, s_list, g_list, same_len in _group_gt_and_sim_hits(g, crit_records):
        for (act_i, hit_i, is_crit, eff_cr, crit_mult, s_dmg), (g_dmg, gt_crit) in zip(s_list, g_list):
            matched = (abs(s_dmg - g_dmg) < 1e-4) if g_dmg <= 0.0 else (abs(s_dmg - g_dmg) / g_dmg < 1e-4)
            if gt_crit is False:
                if is_crit and eff_cr < 0.9999:
                    detected.add((act_i, hit_i))
                    if details_out is not None:
                        details_out.append(
                            f"r{round_idx} av={key[0]:.2f} ({act_i},{hit_i}) {key[1]}:{key[2]} "
                            f"v2_is_crit=False sim={s_dmg:.2f} gt={g_dmg:.2f} eff_cr={eff_cr:.4f}"
                        )
                if not same_len and not matched:
                    break
                continue
            if gt_crit is True:
                if not same_len and not matched:
                    break
                continue
            if g_dmg <= 0.0:
                if not same_len and not matched:
                    break
                continue
            if matched:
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
        for (act_i, hit_i, is_crit, eff_cr, crit_mult, s_dmg), (g_dmg, gt_crit) in zip(s_list, g_list):
            matched = (abs(s_dmg - g_dmg) < 1e-4) if g_dmg <= 0.0 else (abs(s_dmg - g_dmg) / g_dmg < 1e-4)
            if gt_crit is False:
                if not same_len and not matched:
                    break
                continue
            if gt_crit is True:
                if (act_i, hit_i) in non_crits and not is_crit:
                    stale.add((act_i, hit_i))
                    if details_out is not None:
                        details_out.append(
                            f"r{round_idx} PRUNE av={key[0]:.2f} ({act_i},{hit_i}) {key[1]}:{key[2]} "
                            f"v2_is_crit=True sim={s_dmg:.2f} gt={g_dmg:.2f} eff_cr={eff_cr:.4f}"
                        )
                if not same_len and not matched:
                    break
                continue
            if g_dmg <= 0.0:
                if not same_len and not matched:
                    break
                continue
            if (act_i, hit_i) in non_crits and not is_crit:
                if not matched:
                    inv_ratio = (g_dmg / s_dmg) if s_dmg > 0.0 else 0.0
                    if eff_cr >= 0.999 or (crit_mult > 1.05 and abs(inv_ratio - crit_mult) / crit_mult < 0.06):
                        stale.add((act_i, hit_i))
                        if details_out is not None:
                            details_out.append(
                                f"r{round_idx} PRUNE av={key[0]:.2f} ({act_i},{hit_i}) {key[1]}:{key[2]} "
                                f"sim={s_dmg:.2f} gt={g_dmg:.2f} gt/sim={inv_ratio:.4f} crit={crit_mult:.4f} eff_cr={eff_cr:.4f}"
                            )
            if not same_len and not matched:
                break
    return stale


def _bd_white(prof: Any, key: str) -> Optional[float]:
    panel = getattr(prof, "panel", None)
    bds = (getattr(panel, "breakdowns", None) or {}) if panel is not None else {}
    bd = bds.get(key)
    if bd is None:
        return None
    val = bd.get("base_white") if isinstance(bd, Mapping) else getattr(bd, "base_white", None)
    return float(val) if val is not None else None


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
    record_crits: bool = False,
    extra_maze_buff_ids: Sequence[int] = (),
    on_sim_ready: Optional[Callable[[Any], None]] = None,
    pre_battle_hook: Optional[Callable[[Any], None]] = None,
    initial_energies: Optional[Mapping[Union[int, str], float]] = None,
    technique_users: Optional[Sequence[str]] = None,
    stage_factory: Optional[StageFactory] = None,
) -> Tuple[ReconcileReport, List[AmbiguousMemospriteSlot], List[Tuple[float, int, int, str, float, float, float]]]:
    effective_loadouts = loadouts
    v2_snap_by_uid: Dict[int, Mapping[str, Any]] = {}
    if meta.v2_team_snapshots:
        for snap in meta.v2_team_snapshots:
            su = int(snap.get("uid") or 0)
            if su > 0:
                v2_snap_by_uid[su] = snap
    v2_pre_battle_by_uid: Dict[int, Mapping[str, Any]] = {}
    for pb in (getattr(meta, "v2_pre_battle_team", ()) or ()):
        pu = int(pb.get("uid") or 0)
        if pu > 0:
            v2_pre_battle_by_uid[pu] = pb
    complete_pre_battle_uids: Set[int] = {
        u for u, p in v2_pre_battle_by_uid.items() if has_complete_pre_battle_panel(p)
    }
    v2_relics_by_uid = getattr(meta, "v2_relic_sets_by_uid", None) or {}
    if effective_loadouts is None and (v2_pre_battle_by_uid or v2_snap_by_uid or v2_relics_by_uid):
        auto_loadouts: Dict[int, Any] = {}
        for uid_raw, prof_name in zip(meta.team_uids, meta.team_names):
            uid_i = int(uid_raw)
            pb = v2_pre_battle_by_uid.get(uid_i) or {}
            snap = v2_snap_by_uid.get(uid_i) or {}
            if not pb and not snap and uid_i not in v2_relics_by_uid:
                continue
            prof = char_db.get_by_name(prof_name) or char_db.get(uid_i)
            p_eid, p_lc_id, p_lc_rank, p_relics = (0, None, 1, [])
            if prof is not None:
                _aid, p_eid, p_lc_id, p_lc_rank, p_relics = _infer_loadout_from_profile(prof)
            obs_rank = (
                int(pb["rank"])
                if pb.get("rank") is not None
                else (int(snap["rank"]) if snap.get("rank") is not None else p_eid)
            )
            raw_lc = (
                pb["light_cone_id"]
                if pb.get("light_cone_id") is not None
                else snap.get("light_cone_id")
            )
            if raw_lc is not None:
                lc_val = int(raw_lc)
                obs_lc_id = lc_val if lc_val > 0 else None
            else:
                obs_lc_id = p_lc_id
            obs_lc_rank = (
                int(pb["light_cone_rank"])
                if pb.get("light_cone_rank") is not None
                else (int(snap["light_cone_rank"]) if snap.get("light_cone_rank") is not None else p_lc_rank)
            )
            obs_relics = list(v2_relics_by_uid[uid_i]) if uid_i in v2_relics_by_uid else list(p_relics)
            auto_loadouts[uid_i] = (uid_i, obs_rank, obs_lc_id, obs_lc_rank, obs_relics)
        if auto_loadouts:
            effective_loadouts = auto_loadouts

    team_keys: List[Union[int, str]] = [
        int(u)
        if int(u) in complete_pre_battle_uids
        else (
            prof_name
            if (char_db.get_by_name(prof_name) is not None or char_db.get(int(u)) is not None)
            else int(u)
        )
        for u, prof_name in zip(meta.team_uids, meta.team_names)
    ]
    team = build_vm_team(
        team_keys,
        db=char_db,
        loader=vm_loader,
        loadouts=effective_loadouts,
        enhanced_avatars=meta.enhanced_avatars,
        pre_battle_panels=v2_pre_battle_by_uid or None,
        display_names=getattr(meta, "v2_avatar_names", None) or None,
    )
    if v2_snap_by_uid:
        for ent in team:
            uid_i = int(getattr(ent, "avatar_id", 0) or 0)
            if uid_i in complete_pre_battle_uids:
                continue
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
            # 若角色在 DB 中缺失，则直接用日志头部快照初始化基础面板
            if char_db.get(uid_i) is None:
                if snap.get("max_hp") is not None:
                    ent.base_max_hp = float(snap["max_hp"])
                    ent.current_hp = float(extra.get("CurrentHP", ent.base_max_hp))
                if snap.get("attack") is not None:
                    ent.base_atk = float(snap["attack"])
                if snap.get("defence") is not None:
                    ent.base_def = float(snap["defence"])
                if snap.get("speed") is not None:
                    ent.base_speed = float(snap["speed"])
                if snap.get("crit_rate") is not None:
                    ent.base_crit_rate = float(snap["crit_rate"])
                if snap.get("crit_dmg") is not None:
                    ent.base_crit_dmg = float(snap["crit_dmg"])
                ent.base_effect_hit_rate = float(extra.get("StatusProbabilityBase", extra.get("StatusProbability", 0.0)) or 0.0)
                ent.base_effect_res = float(extra.get("StatusResistanceBase", extra.get("StatusResistance", 0.0)) or 0.0)
                ent.base_err = 1.0 + float(extra.get("SPRatioBase", 0.0) or 0.0) if "SPRatioBase" in extra else float(extra.get("SPRatio", 1.0) or 1.0)
                ent.base_outgoing_healing = float(extra.get("HealRatioBase", extra.get("HealRatio", 0.0)) or 0.0)
                elem_obj = getattr(ent, "element", None)
                raw_elem = str(getattr(elem_obj, "name", elem_obj) or "Physical").strip()
                cap_elem = raw_elem.capitalize()
                elem_key = {"Lightning": "Thunder"}.get(cap_elem, cap_elem)
                ent.base_elem_dmg_boost = float(extra.get(f"{elem_key}AddedRatio", 0.0) or 0.0)
                ent.base_dmg_boost = 0.0

    if meta.player_obs_speeds:
        for ent in team:
            uid_i = int(getattr(ent, "avatar_id", 0) or 0)
            if uid_i in complete_pre_battle_uids:
                continue
            cands = meta.player_obs_speeds.get(uid_i)
            if not cands:
                continue
            for obs_spd in cands:
                if int(obs_spd) == int(ent.base_speed) and 1e-4 < abs(obs_spd - ent.base_speed) < 0.999:
                    ent.base_speed = float(obs_spd)
                    break

    ambiguous_slots: List[AmbiguousMemospriteSlot] = []
    inferred_hits: List[InferredMemospriteHit] = []

    def _pre_battle_rng_hook(sim_inst: Any) -> None:
        attach_retarget_shuffle_provider(
            sim_inst,
            meta,
            ambiguous_out=ambiguous_slots,
        )
        if meta.v2_has_modifier_stream or meta.v2_rng_choices:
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

    if v2_snap_by_uid:
        calibrate_sim_from_v2_snapshots(sim, v2_snap_by_uid, skip_uids=complete_pre_battle_uids)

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
    if not getattr(sim, "enemy_uid_map", None) and meta.enemy_uid_map:
        sim.enemy_uid_map = dict(meta.enemy_uid_map)
    attach_auto_rng_plugin(
        sim,
        meta,
        ambiguous_out=ambiguous_slots,
        inferred_out=inferred_hits,
    )
    if meta.v2_has_modifier_stream or meta.v2_rng_choices:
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
) -> ReconcileReport:
    """对任意 V2 战斗日志执行纯单遍真值 VM 对账并返回逐动诊断报告。"""
    char_db = db if db is not None else load_optional_char_db(DEFAULT_CHAR_DB_PATH)
    vm_loader = loader if loader is not None else GameDataLoader()
    stage_factory = StageFactory(game_loader=vm_loader)

    if meta is None or (team_override and list(team_override) != list(meta.team_names)):
        meta = extract_log_metadata(log_path, db=char_db, team_override=team_override)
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

    non_crits: Set[Any] = set()

    def _exec_pass() -> Tuple[
        ReconcileReport,
        List[AmbiguousMemospriteSlot],
        List[Tuple[float, int, int, str, float, float, float]],
    ]:
        return _run_single_pass(
            log_path,
            meta,
            g,
            tl,
            char_db=char_db,
            vm_loader=vm_loader,
            force_data_driven=force_data_driven,
            non_crits=non_crits,
            av_budget=av_budget,
            loadouts=loadouts,
            record_crits=True,
            extra_maze_buff_ids=effective_extra_buffs,
            on_sim_ready=on_sim_ready,
            pre_battle_hook=pre_battle_hook,
            initial_energies=effective_initial_energies,
            technique_users=effective_tech_users,
            stage_factory=stage_factory,
        )

    report, _ambiguous_slots, crit_records = _exec_pass()

    non_crit_details: List[str] = []
    seen_nc_states: Set[frozenset] = {frozenset(non_crits)}

    for idx in range(16):
        newly_detected = _detect_non_crits_from_trace(
            g, crit_records, details_out=non_crit_details, round_idx=idx
        ) - non_crits
        stale_nc = (
            _prune_stale_non_crits(
                g, crit_records, non_crits, details_out=non_crit_details, round_idx=idx
            )
            if non_crits
            else set()
        )
        next_nc = (set(non_crits) - stale_nc) | newly_detected
        if next_nc == non_crits or frozenset(next_nc) in seen_nc_states:
            break
        non_crits = next_nc
        seen_nc_states.add(frozenset(non_crits))
        report, _ambiguous_slots, crit_records = _exec_pass()

    report.non_crits = set(non_crits)
    report.non_crit_details = list(non_crit_details)
    return report
