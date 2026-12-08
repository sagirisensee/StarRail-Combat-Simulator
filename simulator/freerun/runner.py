# coding: utf-8
"""Free-Run 战斗仿真执行器、Monte-Carlo 分布统计与 CRN A/B 对比引擎。

特性：
- **零日志耦合**：严禁导入 `simulator.golden`、`simulator.plugins` 或 `simulator.vm.reconcile`；
- **期望 / 采样双口径**：默认 `CritMode.EXPECTED` 适合配装/光锥/词条 A/B 对比，
  `CritMode.SAMPLE` 配合 `run_monte_carlo` 评估暴击与受击波动风险；
- **共同随机数（CRN）**：`compare_variants` 与 `marginal_substat_analysis` 在相同种子序列下
  严格对比基线与各变体之间的真实收益差；
- **资产复用**：在 MC 与 A/B 批量对比期间复用单套 `GameDataLoader` / `StageFactory` / `CharacterDB` / `V2LogRoster`。
"""
from __future__ import annotations

from dataclasses import dataclass, field, replace
import math
import statistics
from typing import Any, Dict, Iterable, List, Mapping, Optional, Sequence, Tuple, Union

from simulator.actions import ActionKind
from simulator.db.character_db import CharacterDB
from simulator.db.tables import RELIC_SUB_RULES
from simulator.events import (
    ActionEndEvent,
    ActionExecuteEvent,
    DamageAppliedEvent,
    EnemyDefeatedEvent,
    EnemySpawnedEvent,
    HealAppliedEvent,
    ShieldAppliedEvent,
    SpiritSummonedEvent,
    WeaknessBreakEvent,
)
from simulator.freerun.policy import PolicyController, TeamPolicy, UltWindow
from simulator.freerun.rng import CritMode, FreeRunRNG
from simulator.freerun.roster import MemberSpec, RosterEntry, V2LogRoster, build_freerun_team
from simulator.freerun.scoring import wave_cycle_from_elapsed
from simulator.vm.factory import DEFAULT_CHAR_DB_PATH
from simulator.vm.loader import GameDataLoader
from simulator.vm.stage_director import build_data_driven_stage
from simulator.vm.stage_factory import StageFactory


def _assert_step_invariants(sim: Any, prev_av: float) -> None:
    """校验单步推进后微内核生命周期、调度栈与全实体数值均处于合法区间。"""
    vm_rt = getattr(sim, "vm_runtime", None)
    if vm_rt is not None:
        vm_rt.lifecycle.assert_clean()

    sched = sim.scheduler
    assert sched._action_frame_depth == 0, f"scheduler._action_frame_depth 泄漏: {sched._action_frame_depth}"
    if not sched.continuous_action_hold:
        assert not sched.has_pending(), "非连续锁定状态下 scheduler 存在未排空派生动作"

    cur_av = float(sim.current_av)
    assert math.isfinite(cur_av), f"非法 current_av={cur_av}"
    assert cur_av >= prev_av - 1e-9, f"AV 倒流: {prev_av} -> {cur_av}"

    sp = sim.sp
    assert 0 <= sp.current_sp <= sp.max_sp, f"SP 越界: {sp.current_sp}/{sp.max_sp}"

    for ent in sim.entities:
        if not getattr(ent, "is_infinite_hp", False):
            hp = float(ent.current_hp)
            assert math.isfinite(hp) and hp >= -1e-6, f"{ent.name} 生命值非法: {hp}"
        en = float(ent.energy)
        max_en = float(getattr(ent, "max_energy", 0.0) or 0.0)
        assert math.isfinite(en) and en >= -1e-6, f"{ent.name} 能量非法: {en}"
        if max_en > 0.0:
            assert en <= max_en + 1e-3, f"{ent.name} 能量超限: {en}/{max_en}"

        max_t = float(getattr(ent, "max_toughness", 0.0) or 0.0)
        if max_t > 0.0:
            cur_t = float(ent.current_toughness)
            assert math.isfinite(cur_t) and -1e-6 <= cur_t <= max_t + 1e-6, (
                f"{ent.name} 韧性越界: {cur_t}/{max_t}"
            )

        dist = float(ent.distance_remaining)
        assert not math.isnan(dist) and dist >= -1e-6, f"{ent.name} 跑道距离非法: {dist}"
        spd = float(ent.speed)
        assert math.isfinite(spd) and spd >= 0.0, f"{ent.name} 速度非法: {spd}"


def _is_stage_cleared(sim: Any, director: Optional[Any]) -> bool:
    if director is not None and getattr(director, "runner", None) is not None:
        runner = director.runner
        if runner.state.wave_index + 1 < runner.built_stage.num_waves:
            return False
        if [e for e in runner.living_enemies() if not getattr(e, "_is_stage_controller", False)]:
            return False
        if (
            runner.built_stage.source_spec.stage_infinite_group_id is not None
            and not runner.is_infinite_wave_pool_exhausted()
        ):
            return False
        return True
    return not any(
        getattr(e, "is_enemy", False)
        and not getattr(e, "is_countdown", False)
        and not getattr(e, "_is_stage_controller", False)
        and (float(getattr(e, "current_hp", 0.0)) > 0.0 or getattr(e, "is_infinite_hp", False))
        for e in getattr(sim, "entities", ())
    )


def _is_team_wiped(sim: Any) -> bool:
    return not any(
        not getattr(e, "is_enemy", False)
        and not getattr(e, "is_countdown", False)
        and not getattr(e, "is_battle_event", False)
        and float(getattr(e, "current_hp", 0.0)) > 0.0
        for e in getattr(sim, "entities", ())
    )


def _quantile(sorted_vals: Sequence[float], q: float) -> float:
    if not sorted_vals:
        return 0.0
    if len(sorted_vals) == 1:
        return float(sorted_vals[0])
    pos = max(0.0, min(1.0, q)) * (len(sorted_vals) - 1)
    lo = int(math.floor(pos))
    hi = int(math.ceil(pos))
    if lo == hi:
        return float(sorted_vals[lo])
    frac = pos - lo
    return float(sorted_vals[lo]) * (1.0 - frac) + float(sorted_vals[hi]) * frac


def parse_enemy_retarget_overrides(raw: Any) -> Tuple[Tuple[int, str], ...]:
    """解析敌方单体/扩散选靶覆写表，规范化为可哈希且确定有序的 `(hit_idx, ally_name)` 元组。"""
    items: Dict[int, str] = {}
    if isinstance(raw, Mapping):
        for k, v in raw.items():
            name = str(v or "").strip()
            if not name:
                continue
            try:
                idx = int(k)
            except (TypeError, ValueError):
                continue
            if idx >= 0:
                items[idx] = name
    elif isinstance(raw, (tuple, list)):
        for entry in raw:
            if isinstance(entry, (tuple, list)) and len(entry) == 2:
                name = str(entry[1] or "").strip()
                if not name:
                    continue
                try:
                    idx = int(entry[0])
                except (TypeError, ValueError):
                    continue
                if idx >= 0:
                    items[idx] = name
    return tuple(sorted(items.items(), key=lambda pair: pair[0]))


@dataclass(frozen=True)
class FreeRunConfig:
    """单次无日志自由仿真的完整输入配置。"""

    stage_id: int
    members: Sequence[Union[int, str, RosterEntry, MemberSpec]]
    extra_maze_buff_ids: Sequence[int] = ()
    policy: Optional[Union[TeamPolicy, Mapping[str, Any]]] = None
    crit_mode: Union[CritMode, str] = CritMode.EXPECTED
    deterministic_targets: bool = False
    seed: int = 42
    av_budget: float = 450.0
    max_steps: int = 200
    max_cycles: Optional[int] = None
    use_v2_roster: bool = True
    logs_dir: str = "battle_logs"
    entry_element: Optional[str] = None
    entry_toughness: float = 10.0
    team_leader: Optional[str] = None
    enemy_retarget_overrides: Tuple[Tuple[int, str], ...] = ()
    auto_ult: bool = True
    check_invariants: bool = False
    score_only: bool = False
    early_stop_av: Optional[float] = None
    early_stop_moc_cycles: Optional[int] = None
    early_stop_final_wave_av: Optional[float] = None
    early_stop_max_downed: Optional[int] = None

    def with_overrides(self, **kwargs: Any) -> "FreeRunConfig":
        return replace(self, **kwargs)

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> "FreeRunConfig":
        raw_members = data.get("members") or data.get("team") or ()
        parsed_members: List[Union[int, str, MemberSpec]] = []
        for item in raw_members:
            if isinstance(item, Mapping):
                parsed_members.append(
                    MemberSpec(
                        member=item.get("member", item.get("name", item.get("uid"))),
                        policy=item.get("policy"),
                        use_technique=bool(item.get("use_technique", True)),
                        eidolon=item.get("eidolon"),
                        light_cone_id=item.get("light_cone_id"),
                        light_cone_rank=item.get("light_cone_rank"),
                        light_cone_level=int(item.get("light_cone_level", 80)),
                        light_cone_promotion=item.get("light_cone_promotion"),
                        relic_sets=tuple(tuple(p) for p in item["relic_sets"]) if item.get("relic_sets") else None,
                        stat_deltas=dict(item.get("stat_deltas") or {}),
                        enhanced=item.get("enhanced"),
                        initial_energy=item.get("initial_energy"),
                        display_name=item.get("display_name"),
                    )
                )
            else:
                parsed_members.append(item)

        return cls(
            stage_id=int(data["stage_id"]),
            members=tuple(parsed_members),
            extra_maze_buff_ids=tuple(int(x) for x in (data.get("extra_maze_buff_ids") or data.get("buffs") or ())),
            policy=data.get("policy"),
            crit_mode=data.get("crit_mode", CritMode.EXPECTED),
            deterministic_targets=bool(data.get("deterministic_targets", False)),
            seed=int(data.get("seed", 42)),
            av_budget=float(data.get("av_budget", 450.0)),
            max_steps=int(data.get("max_steps", 200)),
            max_cycles=int(data["max_cycles"]) if data.get("max_cycles") is not None else None,
            use_v2_roster=bool(data.get("use_v2_roster", True)),
            logs_dir=str(data.get("logs_dir", "battle_logs")),
            entry_element=data.get("entry_element"),
            entry_toughness=float(data.get("entry_toughness", 10.0)),
            team_leader=data.get("team_leader") or None,
            enemy_retarget_overrides=parse_enemy_retarget_overrides(data.get("enemy_retarget_overrides")),
            auto_ult=bool(data.get("auto_ult", True)),
            check_invariants=bool(data.get("check_invariants", False)),
            score_only=bool(data.get("score_only", False)),
            early_stop_av=float(data["early_stop_av"]) if data.get("early_stop_av") is not None else None,
            early_stop_moc_cycles=(
                int(data["early_stop_moc_cycles"]) if data.get("early_stop_moc_cycles") is not None else None
            ),
            early_stop_final_wave_av=(
                float(data["early_stop_final_wave_av"]) if data.get("early_stop_final_wave_av") is not None else None
            ),
            early_stop_max_downed=(
                int(data["early_stop_max_downed"]) if data.get("early_stop_max_downed") is not None else None
            ),
        )


def _safe_finite(val: Any, default: float = 0.0) -> float:
    try:
        f = float(val)
        return f if math.isfinite(f) and abs(f) < 1e30 else default
    except Exception:
        return default


def _classify_target_scope(
    t_type: str,
    sub_target_type: str,
    skill_effect: str,
    target_mode: str,
) -> str:
    if t_type == "AllEnemy" or skill_effect == "AoEAttack":
        return "all_enemies"
    if t_type == "AllTeamMember":
        return "all_allies"
    if t_type == "Caster":
        return "self"
    if t_type == "FriendSelect":
        return "single_ally"
    if sub_target_type == "TargetAdjoinEntity" or skill_effect == "Blast":
        return "blast"
    if skill_effect == "Bounce":
        return "bounce"
    if t_type == "EnemySelect" or skill_effect == "SingleAttack":
        return "single_enemy"
    tm = str(target_mode or "").strip().lower()
    if tm in ("all_enemies", "all_allies", "single_ally", "self", "blast", "bounce", "single_enemy"):
        return tm
    return ""


def _capture_action_state_after(sim_inst: Any) -> Dict[str, Any]:
    """捕获单步结算完毕后的我方/敌方即时快照（供审查台战场状态与回放使用）。"""
    sp_mgr = getattr(sim_inst, "sp", None)
    cur_sp = int(getattr(sp_mgr, "current_sp", 0) or 0)
    max_sp = int(getattr(sp_mgr, "max_sp", 5) or 5)
    vm_rt = getattr(sim_inst, "vm_runtime", None)
    me = getattr(vm_rt, "modifier_engine", None) if vm_rt is not None else None
    port = getattr(sim_inst, "port", None)

    allies: List[Dict[str, Any]] = []
    enemies: List[Dict[str, Any]] = []

    for ent in getattr(sim_inst, "entities", ()) or ():
        if (
            getattr(ent, "_is_stage_controller", False)
            or getattr(ent, "is_countdown", False)
            or getattr(ent, "is_battle_event", False)
        ):
            continue
        is_enemy = bool(getattr(ent, "is_enemy", False))
        is_inf = bool(getattr(ent, "is_infinite_hp", False))
        cur_hp = round(_safe_finite(getattr(ent, "current_hp", 0.0)), 1)
        if is_enemy and cur_hp <= 0.0 and not is_inf:
            continue

        raw_max_hp = (
            port.max_hp(ent.name) if (port is not None and not is_inf) else getattr(ent, "max_hp", 1.0)
        )
        max_hp = 0.0 if is_inf else round(max(1.0, _safe_finite(raw_max_hp, 1.0)), 1)
        shield = round(_safe_finite(getattr(ent, "shield", 0.0)), 1)

        raw_mods: List[Dict[str, Any]] = []
        if me is not None:
            for m in me.by_owner.get(ent.name, ()) or ():
                if getattr(m, "_destroyed", False):
                    continue
                lt_val = getattr(m, "life_time", None)
                raw_mods.append(
                    {
                        "id": str(getattr(m, "name", "") or ""),
                        "layer": int(getattr(m, "layer", 1) or 1),
                        "max_layer": int(getattr(m, "max_layer", 1) or 1),
                        "life_time": round(_safe_finite(lt_val), 1) if lt_val is not None else None,
                        "caster": str(getattr(m, "caster_id", "") or ""),
                    }
                )

        if not is_enemy:
            rem_av_raw = _safe_finite(getattr(ent, "remaining_av", 0.0), -1.0)
            allies.append(
                {
                    "name": str(ent.name),
                    "avatar_id": int(getattr(ent, "avatar_id", 0) or 0),
                    "element": str(getattr(ent, "element", "") or "Physical"),
                    "is_memosprite": bool(getattr(ent, "is_memosprite", False)),
                    "master_name": getattr(ent, "master_name", None),
                    "alive": bool(cur_hp > 0.0 or is_inf),
                    "current_hp": cur_hp,
                    "max_hp": max_hp,
                    "shield": shield,
                    "energy": round(_safe_finite(getattr(ent, "energy", 0.0)), 1),
                    "max_energy": round(_safe_finite(getattr(ent, "max_energy", 0.0)), 1),
                    "speed": round(_safe_finite(getattr(ent, "speed", 0.0)), 2),
                    "remaining_av": round(rem_av_raw, 2) if 0.0 <= rem_av_raw < 1e8 else None,
                    "modifiers": raw_mods,
                }
            )
        else:
            enemies.append(
                {
                    "name": str(ent.name),
                    "is_boss": bool(getattr(ent, "is_boss", False)),
                    "current_hp": cur_hp,
                    "max_hp": max_hp,
                    "shield": shield,
                    "current_toughness": round(_safe_finite(getattr(ent, "current_toughness", 0.0)), 1),
                    "max_toughness": round(_safe_finite(getattr(ent, "max_toughness", 0.0)), 1),
                    "is_broken": bool(getattr(ent, "is_broken", False)),
                    "modifiers": raw_mods,
                }
            )

    return {
        "sp": cur_sp,
        "max_sp": max_sp,
        "allies": allies,
        "enemies": enemies,
    }


@dataclass(frozen=True)
class ActionRecord:
    """单次行动执行事实记录（用于行动轴回放）。"""

    seq: int
    av: float
    cycle: int
    wave: int
    actor_name: str
    is_enemy: bool
    action_type: str
    skill_config_id: int
    damage: float = 0.0
    targets: Tuple[str, ...] = ()
    target_scope: str = ""
    sp_after: Optional[int] = None
    sp_delta: int = 0
    damage_by_type: Tuple[Tuple[str, float], ...] = ()
    damage_by_target: Tuple[Tuple[str, float], ...] = ()
    energy_changes: Tuple[Dict[str, Any], ...] = ()
    heal_total: float = 0.0
    shield_total: float = 0.0
    state_after: Optional[Dict[str, Any]] = None
    triggered_break: bool = False
    triggered_kill: bool = False
    triggered_phase: bool = False
    energy_overflows: Tuple[Tuple[str, float], ...] = ()


@dataclass
class BattleResult:
    """单场战斗仿真完整统计结果。"""

    stage_id: int
    seed: int
    crit_mode: str
    cleared: bool
    team_wiped: bool
    final_av: float
    final_cycle: int
    final_wave: int
    steps: int
    total_damage: float
    dpav: float
    damage_by_actor: Dict[str, float]
    damage_by_owner: Dict[str, float]
    damage_by_type: Dict[str, float]
    ult_counts: Dict[str, int]
    action_counts: Dict[str, int]
    timeline: Tuple[ActionRecord, ...] = ()
    downed_count: int = 0
    first_down_av: Optional[float] = None
    remaining_hp_share: float = 0.0
    hits_taken: int = 0  # 敌方命中我方的去重受击次数（按 (action_id, target) 去重）
    support_skills: int = 0  # 计入消耗战技点的我方战技施放次数（零费战技/忆灵技不计入）
    early_stopped: bool = False
    challenge_mode: str = "Other"
    moc_cycles: int = 0
    global_cycle: int = 0
    wave_avs: Tuple[float, ...] = ()
    final_wave_av: float = 0.0
    ult_energy_overflow: float = 0.0
    ult_overflow_targets: Tuple[Tuple[str, int, str, float], ...] = ()
    ally_target_capable_members: Tuple[str, ...] = ()
    unapplied_overrides: Tuple[Tuple[str, str, int], ...] = ()

    def summary_text(self, *, include_timeline: bool = False) -> str:
        status = "通关" if self.cleared else ("团灭" if self.team_wiped else "到达预算上限")
        lines = [
            f"=== 关卡 {self.stage_id} 自由仿真 ({status}, seed={self.seed}, crit={self.crit_mode}) ===",
            (
                f"  AV={self.final_av:.2f} | Cycle={self.final_cycle} | Wave={self.final_wave} | "
                f"Steps={self.steps} | TotalDmg={self.total_damage:,.0f} | DPAV={self.dpav:,.1f}"
            ),
            "  角色伤害占比（含忆灵归属宿主）:",
        ]
        tot = self.total_damage if self.total_damage > 0.0 else 1.0
        for name, dmg in sorted(self.damage_by_owner.items(), key=lambda kv: -kv[1]):
            pct = dmg / tot * 100.0
            ults = self.ult_counts.get(name, 0)
            acts = self.action_counts.get(name, 0)
            lines.append(f"    - {name}: {dmg:,.0f} ({pct:.1f}%) | 行动={acts} | 终结技={ults}")
        if self.damage_by_type:
            parts = [f"{k}:{v/tot*100:.1f}%" for k, v in sorted(self.damage_by_type.items(), key=lambda kv: -kv[1])]
            lines.append(f"  伤害构成: {', '.join(parts)}")
        if include_timeline and self.timeline:
            lines.append("  行动轴前 30 动:")
            for rec in self.timeline[:30]:
                side = "[E]" if rec.is_enemy else "[A]"
                dmg_str = f" dmg={rec.damage:,.0f}" if rec.damage > 0.0 else ""
                lines.append(
                    f"    #{rec.seq:<3d} AV={rec.av:6.2f} C{rec.cycle} W{rec.wave} {side} {rec.actor_name}: {rec.action_type}{dmg_str}"
                )
        return "\n".join(lines)


@dataclass
class MonteCarloSummary:
    """N 次独立随机种子 Monte-Carlo 仿真统计分布。"""

    stage_id: int
    n_runs: int
    crit_mode: str
    clear_rate: float
    zero_cycle_rate: float
    wipe_rate: float
    mean_damage: float
    std_damage: float
    p10_damage: float
    p50_damage: float
    p90_damage: float
    mean_av: float
    p50_av: float
    p90_av: float
    mean_dpav: float
    mean_damage_by_owner: Dict[str, float]
    results: Tuple[BattleResult, ...] = ()

    def summary_text(self) -> str:
        lines = [
            f"=== 关卡 {self.stage_id} Monte-Carlo 汇总 (n={self.n_runs}, crit={self.crit_mode}) ===",
            (
                f"  通关率={self.clear_rate*100:.1f}% | 0T率={self.zero_cycle_rate*100:.1f}% | "
                f"团灭率={self.wipe_rate*100:.1f}%"
            ),
            (
                f"  总伤均值={self.mean_damage:,.0f} (std={self.std_damage:,.0f}, "
                f"P10={self.p10_damage:,.0f}, P50={self.p50_damage:,.0f}, P90={self.p90_damage:,.0f})"
            ),
            f"  AV均值={self.mean_av:.2f} (P50={self.p50_av:.2f}, P90={self.p90_av:.2f}) | 均值DPAV={self.mean_dpav:,.1f}",
        ]
        if self.mean_damage_by_owner:
            tot = self.mean_damage if self.mean_damage > 0.0 else 1.0
            parts = [
                f"{k}={v:,.0f}({v/tot*100:.1f}%)"
                for k, v in sorted(self.mean_damage_by_owner.items(), key=lambda kv: -kv[1])
            ]
            lines.append(f"  宿主均伤: {', '.join(parts)}")
        return "\n".join(lines)


@dataclass(frozen=True)
class VariantDelta:
    """单个变体相对基线的 CRN 对照收益。"""

    name: str
    baseline_damage: float
    variant_damage: float
    damage_delta: float
    damage_pct: float
    baseline_dpav: float
    variant_dpav: float
    dpav_delta: float
    dpav_pct: float
    baseline_av: float
    variant_av: float
    av_delta: float
    clear_rate_delta: float


@dataclass
class ComparisonReport:
    """基线与多个变体（光锥/星魂/排轴/副词条边际）的 CRN 对照报告。"""

    baseline_name: str
    n_runs: int
    crit_mode: str
    deltas: Tuple[VariantDelta, ...]

    def summary_text(self) -> str:
        lines = [
            f"=== CRN A/B 收益对照 (baseline={self.baseline_name}, n={self.n_runs}, crit={self.crit_mode}) ==="
        ]
        for d in self.deltas:
            lines.append(
                (
                    f"  - {d.name:<22s} | ΔDmg={d.damage_delta:+,.0f} ({d.damage_pct:+.2f}%) | "
                    f"ΔDPAV={d.dpav_delta:+,.1f} ({d.dpav_pct:+.2f}%) | "
                    f"ΔAV={d.av_delta:+.2f} | ΔClear={d.clear_rate_delta*100:+.1f}%"
                )
            )
        return "\n".join(lines)


def _normalize_policy(config: FreeRunConfig) -> TeamPolicy:
    if isinstance(config.policy, TeamPolicy):
        return config.policy
    if isinstance(config.policy, Mapping):
        return TeamPolicy.from_dict(config.policy)
    strategies: Dict[str, Any] = {}
    for item in config.members:
        if isinstance(item, MemberSpec) and item.policy is not None:
            key = item.display_name or (item.member.name if isinstance(item.member, RosterEntry) else str(item.member))
            strategies[key] = item.policy
    return TeamPolicy(strategies=strategies)


def _resolve_shared_assets(
    config: FreeRunConfig,
    *,
    roster: Optional[V2LogRoster],
    db: Optional[CharacterDB],
    loader: Optional[GameDataLoader],
    stage_factory: Optional[StageFactory],
) -> Tuple[Optional[V2LogRoster], CharacterDB, GameDataLoader, StageFactory]:
    vm_loader = loader if loader is not None else GameDataLoader()
    char_db = db if db is not None else CharacterDB().load(DEFAULT_CHAR_DB_PATH)
    s_factory = stage_factory if stage_factory is not None else StageFactory(game_loader=vm_loader)
    if roster is not None:
        v2_roster: Optional[V2LogRoster] = roster
    elif config.use_v2_roster:
        v2_roster = V2LogRoster.from_directory(config.logs_dir)
    else:
        v2_roster = None
    return v2_roster, char_db, vm_loader, s_factory


def _current_wave_num(sim: Any, director: Optional[Any]) -> int:
    if director is not None and getattr(director, "runner", None) is not None:
        return int(director.runner.state.wave_index) + 1
    return int(getattr(sim, "current_wave", 1) or 1)


def _compute_remaining_hp_share(sim: Any, director: Optional[Any], cleared: bool) -> float:
    if cleared:
        return 0.0
    enemies = [
        e
        for e in getattr(sim, "entities", ())
        if getattr(e, "is_enemy", False)
        and not getattr(e, "is_countdown", False)
        and not getattr(e, "_is_stage_controller", False)
        and not getattr(e, "is_infinite_hp", False)
    ]
    cur_hp = sum(max(0.0, float(getattr(e, "current_hp", 0.0))) for e in enemies)
    max_hp = sum(max(1.0, float(getattr(e, "max_hp", 1.0))) for e in enemies)
    wave_share = (cur_hp / max_hp) if max_hp > 0.0 else 0.0
    if director is not None and getattr(director, "runner", None) is not None:
        runner = director.runner
        num_waves = max(1, int(runner.built_stage.num_waves))
        remaining_waves = max(0, num_waves - (int(runner.state.wave_index) + 1))
        if runner.built_stage.source_spec.stage_infinite_group_id is not None:
            wave_bp = runner.built_stage.waves[runner.state.wave_index]
            limit = min(len(wave_bp.enemies), runner.state.infinite_wave_max_count)
            if limit > 0:
                unspawned = max(0, limit - runner.state.infinite_wave_cursor)
                active_share_sum = sum(
                    max(0.0, float(getattr(e, "current_hp", 0.0))) / max(1.0, float(getattr(e, "max_hp", 1.0)))
                    for e in enemies
                )
                cur_wave_share = max(0.0, min(1.0, (active_share_sum + float(unspawned)) / float(limit)))
                return max(0.0, min(1.0, (cur_wave_share + float(remaining_waves)) / float(num_waves)))
        return max(0.0, min(1.0, (wave_share + float(remaining_waves)) / float(num_waves)))
    return max(0.0, min(1.0, wave_share))


def run_battle(
    config: FreeRunConfig,
    *,
    roster: Optional[V2LogRoster] = None,
    db: Optional[CharacterDB] = None,
    loader: Optional[GameDataLoader] = None,
    stage_factory: Optional[StageFactory] = None,
    controller: Optional[PolicyController] = None,
    rng_ctrl: Optional[FreeRunRNG] = None,
) -> BattleResult:
    """运行单场完整的无日志自由战斗仿真（支持 score_only 热路径与 early_stop_av 早停）。"""
    v2_roster, char_db, vm_loader, s_factory = _resolve_shared_assets(
        config, roster=roster, db=db, loader=loader, stage_factory=stage_factory
    )
    team, tech_users, init_energies = build_freerun_team(
        config.members,
        roster=v2_roster,
        db=char_db,
        loader=vm_loader,
    )
    team_policy = _normalize_policy(config)
    active_rng = rng_ctrl if rng_ctrl is not None else FreeRunRNG(
        seed=config.seed,
        crit_mode=config.crit_mode,
        deterministic_targets=config.deterministic_targets,
        enemy_retarget_overrides=(
            dict(config.enemy_retarget_overrides) if config.enemy_retarget_overrides else None
        ),
    )
    policy_ctrl = controller if controller is not None else PolicyController(team_policy)
    score_only = bool(config.score_only)

    servant_master: Dict[str, str] = {}
    damage_by_actor: Dict[str, float] = {}
    damage_by_owner: Dict[str, float] = {}
    damage_by_type: Dict[str, float] = {}
    ult_counts: Dict[str, int] = {}
    action_counts: Dict[str, int] = {}
    raw_actions: List[Dict[str, Any]] = []
    open_stack: List[int] = []
    aid_to_row: Dict[int, int] = {}
    pending_pre_ult: Dict[str, float] = {}
    active_sim_ref: List[Any] = []
    total_damage = 0.0
    hits_taken = 0
    seen_enemy_hits: set[Tuple[int, str]] = set()
    support_skills = 0
    downed_allies: set[str] = set()
    first_down_av: Optional[float] = None
    active_ally_ult_stack: List[Tuple[int, str, int]] = []
    ult_energy_overflow = 0.0
    ult_ovf_map: Dict[Tuple[str, int, str], float] = {}

    def _snapshot_ally_energies(sim_inst: Any) -> Tuple[List[str], Dict[str, float]]:
        order: List[str] = []
        energies: Dict[str, float] = {}
        for ent in getattr(sim_inst, "entities", ()) or ():
            if (
                getattr(ent, "is_enemy", False)
                or getattr(ent, "is_countdown", False)
                or getattr(ent, "is_battle_event", False)
                or getattr(ent, "_is_stage_controller", False)
            ):
                continue
            max_en = _safe_finite(getattr(ent, "max_energy", 0.0))
            if max_en <= 0.0 and getattr(ent, "is_memosprite", False):
                continue
            order.append(str(ent.name))
            energies[str(ent.name)] = _safe_finite(getattr(ent, "energy", 0.0))
        return order, energies

    def _close_row(r_idx: int) -> None:
        if r_idx < 0 or r_idx >= len(raw_actions) or not active_sim_ref:
            return
        row = raw_actions[r_idx]
        if row["closed"]:
            return
        sim_inst = active_sim_ref[0]
        sp_after = int(getattr(getattr(sim_inst, "sp", None), "current_sp", 0) or 0)
        row["sp_after"] = sp_after
        row["sp_delta"] = sp_after - int(row["sp_before"])

        cur_order, cur_en = _snapshot_ally_energies(sim_inst)
        bef_en: Dict[str, float] = row["energy_before"]
        seen_names: List[str] = []
        actor_name = str(row["actor_name"])
        if actor_name in cur_en or actor_name in bef_en:
            seen_names.append(actor_name)
        for nm in cur_order:
            if nm not in seen_names:
                seen_names.append(nm)
        for nm in bef_en:
            if nm not in seen_names:
                seen_names.append(nm)
        changes: List[Dict[str, Any]] = []
        for nm in seen_names:
            b_val = _safe_finite(bef_en.get(nm, 0.0))
            a_val = _safe_finite(cur_en.get(nm, b_val))
            delta = a_val - b_val
            if abs(delta) >= 0.05:
                changes.append(
                    {
                        "actor": nm,
                        "before": round(b_val, 1),
                        "after": round(a_val, 1),
                        "delta": round(delta, 1),
                    }
                )
        row["energy_changes"] = tuple(changes)
        row["state_after"] = _capture_action_state_after(sim_inst)
        row["closed"] = True

    def _flush_open_rows() -> None:
        while open_stack:
            r_idx = open_stack.pop()
            aid_val = int(raw_actions[r_idx].get("aid") or 0)
            if aid_val > 0 and aid_to_row.get(aid_val) == r_idx:
                aid_to_row.pop(aid_val, None)
            _close_row(r_idx)

    def _track_downs(sim_inst: Any) -> None:
        nonlocal first_down_av
        for ent in getattr(sim_inst, "entities", ()):
            if (
                getattr(ent, "is_enemy", False)
                or getattr(ent, "is_countdown", False)
                or getattr(ent, "is_battle_event", False)
                or getattr(ent, "is_memosprite", False)
            ):
                continue
            if float(getattr(ent, "current_hp", 0.0)) <= 0.0:
                if ent.name not in downed_allies:
                    downed_allies.add(ent.name)
                    if first_down_av is None:
                        first_down_av = float(getattr(sim_inst, "current_av", 0.0))

    def _pre_battle_wire(sim_inst: Any) -> None:
        active_rng.attach(sim_inst)
        policy_ctrl.bind(sim_inst)

        def _on_energy_overflow(target_name: str, overflow_val: float, _cause: str = "") -> None:
            nonlocal ult_energy_overflow
            if overflow_val <= 1e-6:
                return
            tgt = sim_inst.get_entity(target_name) if hasattr(sim_inst, "get_entity") else None
            if tgt is not None and (
                getattr(tgt, "is_enemy", False)
                or getattr(tgt, "is_countdown", False)
                or getattr(tgt, "is_battle_event", False)
            ):
                return
            tname = str(target_name or "")
            if active_ally_ult_stack:
                _, caster_name, u_idx = active_ally_ult_stack[-1]
                if tname and tname != caster_name:
                    ult_energy_overflow += float(overflow_val)
                    if not score_only:
                        ov_k = (caster_name, u_idx, tname)
                        ult_ovf_map[ov_k] = ult_ovf_map.get(ov_k, 0.0) + float(overflow_val)
            if not score_only and open_stack and tname:
                ov_dict = raw_actions[open_stack[-1]]["energy_overflows"]
                ov_dict[tname] = ov_dict.get(tname, 0.0) + float(overflow_val)

        sim_inst._on_energy_overflow = _on_energy_overflow
        if not score_only:
            active_sim_ref[:] = [sim_inst]
            sim_inst._on_before_ult_cost = lambda actor_name, old_e: pending_pre_ult.__setitem__(
                str(actor_name), float(old_e)
            )

            def _on_targets_resolved(
                aid: int,
                eff_targets: Tuple[str, ...],
                t_type: str,
                sub_target_type: str,
                skill_effect: str,
            ) -> None:
                r_idx = aid_to_row.get(int(aid)) if int(aid) > 0 else None
                if r_idx is None and open_stack:
                    r_idx = open_stack[-1]
                if r_idx is None or r_idx < 0 or r_idx >= len(raw_actions):
                    return
                row = raw_actions[r_idx]
                if row["resolved_set"]:
                    return
                row["resolved_set"] = True
                row["resolved_targets"] = tuple(str(x) for x in (eff_targets or ()) if x)
                row["t_type"] = str(t_type or "")
                row["sub_target_type"] = str(sub_target_type or "")
                row["skill_effect"] = str(skill_effect or "")

            sim_inst._on_action_targets_resolved = _on_targets_resolved

        def _on_spirit_summoned(ev: SpiritSummonedEvent) -> None:
            servant_master[ev.spirit_name] = ev.owner_name

        def _active_row_idx(aid: int) -> Optional[int]:
            if aid > 0 and aid in aid_to_row:
                return aid_to_row[aid]
            if open_stack:
                return open_stack[-1]
            return None

        def _on_dmg(ev: DamageAppliedEvent) -> None:
            nonlocal total_damage, hits_taken
            tgt = sim_inst.get_entity(ev.target_name)
            atk_ent = sim_inst.get_entity(ev.attacker_name)
            if tgt is None:
                return
            aid = int(getattr(ev, "action_id", 0) or 0)
            if not getattr(tgt, "is_enemy", False):
                if atk_ent is not None and getattr(atk_ent, "is_enemy", False):
                    if aid > 0:
                        hit_key = (aid, str(getattr(tgt, "name", "")))
                        if hit_key not in seen_enemy_hits:
                            seen_enemy_hits.add(hit_key)
                            hits_taken += 1
                    else:
                        hits_taken += 1
                    if not score_only:
                        r_idx = _active_row_idx(aid)
                        if r_idx is not None:
                            tname = str(getattr(tgt, "name", "") or "")
                            if tname and tname not in raw_actions[r_idx]["dmg_targets"]:
                                raw_actions[r_idx]["dmg_targets"].append(tname)
                return
            if atk_ent is not None and getattr(atk_ent, "is_enemy", False):
                return
            dmg = max(0.0, float(ev.damage or 0.0))
            if dmg <= 0.0:
                return
            total_damage += dmg
            if not score_only:
                actor_name = str(ev.attacker_name or "")
                damage_by_actor[actor_name] = damage_by_actor.get(actor_name, 0.0) + dmg
                owner_name = servant_master.get(actor_name)
                if owner_name is None and atk_ent is not None and getattr(atk_ent, "is_memosprite", False):
                    owner_name = getattr(atk_ent, "master_name", None) or actor_name
                    servant_master[actor_name] = owner_name
                owner_key = owner_name or actor_name
                damage_by_owner[owner_key] = damage_by_owner.get(owner_key, 0.0) + dmg
                dtype_val = getattr(getattr(ev, "damage_type", None), "value", None) or str(
                    getattr(ev, "damage_tag", "Direct") or "Direct"
                )
                dtype_str = str(dtype_val)
                damage_by_type[dtype_str] = damage_by_type.get(dtype_str, 0.0) + dmg
                r_idx = _active_row_idx(aid)
                if r_idx is not None:
                    row = raw_actions[r_idx]
                    row["damage"] += dmg
                    dbt = row["dmg_by_type"]
                    dbt[dtype_str] = dbt.get(dtype_str, 0.0) + dmg
                    tname = str(getattr(tgt, "name", "") or "")
                    if tname:
                        dbtgt = row["dmg_by_target"]
                        dbtgt[tname] = dbtgt.get(tname, 0.0) + dmg
                        if tname not in row["dmg_targets"]:
                            row["dmg_targets"].append(tname)

        def _on_action(ev: ActionExecuteEvent) -> None:
            nonlocal support_skills
            ent = sim_inst.get_entity(ev.actor_name)
            is_en = bool(getattr(ent, "is_enemy", False)) if ent is not None else False
            sched = getattr(sim_inst, "scheduler", None)
            if getattr(sched, "_action_frame_depth", 0) == 0:
                active_ally_ult_stack.clear()
            aid = int(getattr(ev, "action_id", 0) or 0)
            ak = str(getattr(getattr(ev, "action_kind", None), "name", "") or "").upper()
            if not score_only:
                if open_stack and (getattr(sched, "_action_frame_depth", 0) == 0 or int(raw_actions[open_stack[-1]]["aid"]) == 0):
                    if getattr(sched, "_action_frame_depth", 0) == 0:
                        _flush_open_rows()
                    else:
                        top_idx = open_stack.pop()
                        _close_row(top_idx)

                wave_num = int(getattr(sim_inst, "current_wave", 1) or 1)
                _, en_before = _snapshot_ally_energies(sim_inst)
                if (ak == "ULTIMATE" or str(ev.action_type).startswith("Ultimate")) and ev.actor_name in pending_pre_ult:
                    en_before[ev.actor_name] = pending_pre_ult.pop(ev.actor_name)
                r_idx = len(raw_actions)
                raw_actions.append(
                    {
                        "aid": aid,
                        "av": float(ev.av),
                        "cycle": int(ev.cycle),
                        "wave": wave_num,
                        "actor_name": str(ev.actor_name),
                        "is_enemy": is_en,
                        "action_type": str(ev.action_type),
                        "skill_config_id": int(ev.skill_config_id),
                        "event_targets": tuple(str(x) for x in (getattr(ev, "target_ids", ()) or ()) if x),
                        "target_mode": str(getattr(ev, "target_mode", "") or ""),
                        "resolved_set": False,
                        "resolved_targets": (),
                        "t_type": "",
                        "sub_target_type": "",
                        "skill_effect": "",
                        "dmg_targets": [],
                        "dmg_by_type": {},
                        "dmg_by_target": {},
                        "damage": 0.0,
                        "heal_total": 0.0,
                        "shield_total": 0.0,
                        "energy_before": en_before,
                        "sp_before": int(getattr(getattr(sim_inst, "sp", None), "current_sp", 0) or 0),
                        "sp_after": None,
                        "sp_delta": 0,
                        "energy_changes": (),
                        "state_after": None,
                        "triggered_break": False,
                        "triggered_kill": False,
                        "triggered_phase": False,
                        "energy_overflows": {},
                        "closed": False,
                    }
                )
                open_stack.append(r_idx)
                if aid > 0:
                    aid_to_row[aid] = r_idx
            if not is_en:
                action_counts[ev.actor_name] = action_counts.get(ev.actor_name, 0) + 1
                if ak == "ULTIMATE" or str(ev.action_type).startswith("Ultimate"):
                    u_cnt = ult_counts.get(ev.actor_name, 0) + 1
                    ult_counts[ev.actor_name] = u_cnt
                    active_ally_ult_stack.append((aid, str(ev.actor_name), u_cnt))
                elif ak == "SKILL" or str(ev.action_type) == "Skill":
                    sp_cost = 1
                    kit = getattr(ent, "kit", None) if ent is not None else None
                    if kit is not None:
                        try:
                            sp_cost = int(kit.definition(ActionKind.SKILL).cost.sp)
                        except Exception:
                            sp_cost = 1
                    if sp_cost > 0:
                        support_skills += 1

        def _on_action_end(ev: ActionEndEvent) -> None:
            aid = int(getattr(ev, "action_id", 0) or 0)
            if active_ally_ult_stack:
                if aid > 0:
                    for pos in range(len(active_ally_ult_stack) - 1, -1, -1):
                        if active_ally_ult_stack[pos][0] == aid:
                            del active_ally_ult_stack[pos]
                            break
                elif active_ally_ult_stack[-1][1] == str(ev.actor_name):
                    active_ally_ult_stack.pop()
            if score_only:
                return
            match_idx: Optional[int] = aid_to_row.pop(aid, None) if aid > 0 else None
            if match_idx is None and open_stack:
                if str(raw_actions[open_stack[-1]]["actor_name"]) == str(ev.actor_name):
                    match_idx = open_stack[-1]
            if match_idx is not None and match_idx in open_stack:
                while open_stack:
                    top_idx = open_stack.pop()
                    top_aid = int(raw_actions[top_idx].get("aid") or 0)
                    if top_aid > 0 and aid_to_row.get(top_aid) == top_idx:
                        aid_to_row.pop(top_aid, None)
                    _close_row(top_idx)
                    if top_idx == match_idx:
                        break
            elif match_idx is not None:
                _close_row(match_idx)

        sim_inst.event_bus.subscribe(SpiritSummonedEvent, _on_spirit_summoned)
        sim_inst.event_bus.subscribe(DamageAppliedEvent, _on_dmg)
        sim_inst.event_bus.subscribe(ActionExecuteEvent, _on_action)
        sim_inst.event_bus.subscribe(ActionEndEvent, _on_action_end)

        if not score_only:
            def _on_heal(ev: HealAppliedEvent) -> None:
                tgt = sim_inst.get_entity(ev.target_name)
                if tgt is not None and getattr(tgt, "is_enemy", False):
                    return
                if open_stack:
                    raw_actions[open_stack[-1]]["heal_total"] += max(0.0, _safe_finite(ev.amount))

            def _on_shield(ev: ShieldAppliedEvent) -> None:
                tgt = sim_inst.get_entity(ev.target_name)
                if tgt is not None and getattr(tgt, "is_enemy", False):
                    return
                if open_stack:
                    raw_actions[open_stack[-1]]["shield_total"] += max(0.0, _safe_finite(ev.amount))

            def _on_weakness_break(_ev: WeaknessBreakEvent) -> None:
                if open_stack:
                    raw_actions[open_stack[-1]]["triggered_break"] = True

            def _on_enemy_defeated(_ev: EnemyDefeatedEvent) -> None:
                if open_stack:
                    raw_actions[open_stack[-1]]["triggered_kill"] = True

            def _on_enemy_spawned(ev: EnemySpawnedEvent) -> None:
                if getattr(ev, "is_transition", False) and open_stack:
                    raw_actions[open_stack[-1]]["triggered_phase"] = True

            sim_inst.event_bus.subscribe(HealAppliedEvent, _on_heal)
            sim_inst.event_bus.subscribe(ShieldAppliedEvent, _on_shield)
            sim_inst.event_bus.subscribe(WeaknessBreakEvent, _on_weakness_break)
            sim_inst.event_bus.subscribe(EnemyDefeatedEvent, _on_enemy_defeated)
            sim_inst.event_bus.subscribe(EnemySpawnedEvent, _on_enemy_spawned)

    sim, director = build_data_driven_stage(
        config.stage_id,
        team,
        technique_users=tech_users,
        auto_ult=config.auto_ult,
        extra_maze_buff_ids=tuple(config.extra_maze_buff_ids),
        entry_element=config.entry_element,
        entry_toughness=config.entry_toughness,
        team_leader=config.team_leader,
        initial_energies=init_energies or None,
        stage_factory=s_factory,
        pre_battle_hook=_pre_battle_wire,
    )

    challenge_mode = str(getattr(director, "challenge_mode", "Other") or "Other")
    is_moc_stage = bool(getattr(director, "_is_moc", False))
    max_waves = max(1, int(getattr(director, "max_waves", 1) or 1))
    tracked_wave = _current_wave_num(sim, director)
    wave_start_av = 0.0
    wave_avs: List[float] = []
    accumulated_moc_cycles = 0

    def _sync_wave_transition(cur_av_val: float) -> int:
        nonlocal tracked_wave, wave_start_av, accumulated_moc_cycles
        new_wave = _current_wave_num(sim, director)
        if new_wave > tracked_wave:
            w_elapsed = max(0.0, float(cur_av_val) - wave_start_av)
            wave_avs.append(w_elapsed)
            accumulated_moc_cycles += wave_cycle_from_elapsed(w_elapsed)
            for _ in range(new_wave - tracked_wave - 1):
                wave_avs.append(0.0)
            wave_start_av = float(cur_av_val)
            tracked_wave = new_wave
        return tracked_wave

    def _exceeds_moc_early_stop(av_point: float, cur_wave: int) -> bool:
        if config.early_stop_moc_cycles is None:
            return False
        w_el = max(0.0, float(av_point) - wave_start_av)
        proj_moc_cycles = accumulated_moc_cycles + wave_cycle_from_elapsed(w_el)
        if proj_moc_cycles > int(config.early_stop_moc_cycles):
            return True
        if (
            cur_wave >= max_waves
            and proj_moc_cycles == int(config.early_stop_moc_cycles)
            and config.early_stop_final_wave_av is not None
            and w_el > float(config.early_stop_final_wave_av) + 1e-9
        ):
            return True
        return False

    def _exceeds_downed_early_stop() -> bool:
        return config.early_stop_max_downed is not None and len(downed_allies) > int(config.early_stop_max_downed)

    prev_av = float(sim.current_av)
    if config.check_invariants:
        _assert_step_invariants(sim, prev_av)

    steps = 0
    cleared = _is_stage_cleared(sim, director)
    wiped = _is_team_wiped(sim)
    early_stopped = False

    if not cleared and not wiped and not getattr(policy_ctrl, "should_stop", False):
        w_start = tracked_wave
        policy_ctrl.poll_window(UltWindow.BATTLE_START)
        if director is not None:
            director.after_step()
        if not score_only:
            _flush_open_rows()
        _track_downs(sim)
        _sync_wave_transition(float(sim.current_av))
        if config.check_invariants:
            _assert_step_invariants(sim, float(sim.current_av))
        cleared = _is_stage_cleared(sim, director)
        wiped = _is_team_wiped(sim)
        if not cleared and not wiped and _exceeds_downed_early_stop():
            early_stopped = True
        elif (
            not cleared
            and not wiped
            and not getattr(policy_ctrl, "should_stop", False)
            and tracked_wave > w_start
        ):
            policy_ctrl.poll_window(UltWindow.WAVE_START)
            if director is not None:
                director.after_step()
            if not score_only:
                _flush_open_rows()
            _track_downs(sim)
            _sync_wave_transition(float(sim.current_av))
            if config.check_invariants:
                _assert_step_invariants(sim, float(sim.current_av))
            cleared = _is_stage_cleared(sim, director)
            wiped = _is_team_wiped(sim)
            if not cleared and not wiped and _exceeds_downed_early_stop():
                early_stopped = True

    while (
        not early_stopped
        and not cleared
        and not wiped
        and not getattr(policy_ctrl, "should_stop", False)
        and steps < int(config.max_steps)
    ):
        landing_av = float(sim.peek_landing_av())
        if landing_av > float(config.av_budget) + 1e-9:
            break
        if config.early_stop_av is not None and landing_av > float(config.early_stop_av) + 1e-9:
            early_stopped = True
            break
        if _exceeds_moc_early_stop(landing_av, tracked_wave):
            early_stopped = True
            break
        if config.max_cycles is not None:
            if is_moc_stage:
                landing_cycle = accumulated_moc_cycles + wave_cycle_from_elapsed(
                    max(0.0, landing_av - wave_start_av)
                )
            else:
                landing_cycle = 0 if landing_av <= 150.0 else 1 + int((landing_av - 150.0) // 100.0)
            if landing_cycle > int(config.max_cycles):
                break
        wave_before = tracked_wave
        acted = sim.step()
        if director is not None:
            director.after_step()
        if not score_only:
            _flush_open_rows()
        _track_downs(sim)
        if acted is None:
            _sync_wave_transition(float(sim.current_av))
            if config.check_invariants:
                _assert_step_invariants(sim, prev_av)
            cleared = _is_stage_cleared(sim, director)
            wiped = _is_team_wiped(sim)
            break
        steps += 1
        prev_av = float(sim.current_av)
        _sync_wave_transition(prev_av)
        if config.check_invariants:
            _assert_step_invariants(sim, prev_av)
        cleared = _is_stage_cleared(sim, director)
        wiped = _is_team_wiped(sim)
        if not cleared and not wiped and _exceeds_downed_early_stop():
            early_stopped = True
            break
        wave_after = tracked_wave
        if (
            wave_after > wave_before
            and not cleared
            and not wiped
            and not getattr(policy_ctrl, "should_stop", False)
        ):
            policy_ctrl.poll_window(UltWindow.WAVE_START)
            if director is not None:
                director.after_step()
            if not score_only:
                _flush_open_rows()
            _track_downs(sim)
            prev_av = float(sim.current_av)
            _sync_wave_transition(prev_av)
            if config.check_invariants:
                _assert_step_invariants(sim, prev_av)
            cleared = _is_stage_cleared(sim, director)
            wiped = _is_team_wiped(sim)
        if not cleared and not wiped and (
            (config.early_stop_av is not None and prev_av > float(config.early_stop_av) + 1e-9)
            or _exceeds_moc_early_stop(prev_av, tracked_wave)
            or _exceeds_downed_early_stop()
        ):
            early_stopped = True
            break

    if not score_only:
        _flush_open_rows()
    _track_downs(sim)
    final_av = float(sim.current_av)
    eff_av = max(1.0, final_av)
    _sync_wave_transition(final_av)
    final_wave_av = max(0.0, final_av - wave_start_av)
    wave_avs.append(final_wave_av)
    moc_cycles = accumulated_moc_cycles + wave_cycle_from_elapsed(final_wave_av)
    global_cycle = int(sim.current_cycle)
    final_cycle = moc_cycles if is_moc_stage else global_cycle

    def _build_action_record(i: int, row: Dict[str, Any]) -> ActionRecord:
        merged_tgts: List[str] = []
        primary_src = row["resolved_targets"] or row["event_targets"]
        for t in primary_src:
            if t and t not in merged_tgts:
                merged_tgts.append(t)
        for t in row["dmg_targets"]:
            if t and t not in merged_tgts:
                merged_tgts.append(t)
        scope = _classify_target_scope(
            row["t_type"],
            row["sub_target_type"],
            row["skill_effect"],
            row["target_mode"],
        )
        return ActionRecord(
            seq=i + 1,
            av=row["av"],
            cycle=row["cycle"],
            wave=row["wave"],
            actor_name=row["actor_name"],
            is_enemy=row["is_enemy"],
            action_type=row["action_type"],
            skill_config_id=row["skill_config_id"],
            damage=row["damage"],
            targets=tuple(merged_tgts),
            target_scope=scope,
            sp_after=row["sp_after"],
            sp_delta=int(row["sp_delta"]),
            damage_by_type=tuple((k, float(v)) for k, v in row["dmg_by_type"].items()),
            damage_by_target=tuple((k, float(v)) for k, v in row["dmg_by_target"].items()),
            energy_changes=tuple(row["energy_changes"]),
            heal_total=float(row["heal_total"]),
            shield_total=float(row["shield_total"]),
            state_after=row["state_after"],
            triggered_break=bool(row.get("triggered_break", False)),
            triggered_kill=bool(row.get("triggered_kill", False)),
            triggered_phase=bool(row.get("triggered_phase", False)),
            energy_overflows=tuple(
                (str(k), round(float(v), 2))
                for k, v in sorted((row.get("energy_overflows") or {}).items(), key=lambda kv: (-kv[1], kv[0]))
            ),
        )

    timeline = () if score_only else tuple(_build_action_record(i, row) for i, row in enumerate(raw_actions))
    final_wave = (
        int(director.runner.state.wave_index) + 1
        if director is not None and getattr(director, "runner", None) is not None
        else int(getattr(sim, "current_wave", 1) or 1)
    )

    ally_target_capable: Tuple[str, ...] = ()
    ult_overflow_targets: Tuple[Tuple[str, int, str, float], ...] = ()
    if not score_only:
        capable_list: List[str] = []
        is_ally_tgt_fn = getattr(policy_ctrl, "_is_ally_target_skill", None)
        if callable(is_ally_tgt_fn):
            for ent in getattr(sim, "entities", ()) or ():
                if (
                    getattr(ent, "is_enemy", False)
                    or getattr(ent, "is_countdown", False)
                    or getattr(ent, "is_battle_event", False)
                    or getattr(ent, "_is_stage_controller", False)
                    or getattr(ent, "is_memosprite", False)
                ):
                    continue
                if (
                    is_ally_tgt_fn(ent, ActionKind.SKILL) is True
                    or is_ally_tgt_fn(ent, ActionKind.ULTIMATE) is True
                ):
                    capable_list.append(str(ent.name))
        ally_target_capable = tuple(capable_list)
        ult_overflow_targets = tuple(
            (c, u, t, round(v, 2))
            for (c, u, t), v in sorted(ult_ovf_map.items(), key=lambda kv: (-kv[1], kv[0]))
        )

    unapplied_overrides: Tuple[Tuple[str, str, int], ...] = ()
    if not early_stopped and hasattr(policy_ctrl, "get_unapplied_overrides"):
        unapplied_overrides = tuple(policy_ctrl.get_unapplied_overrides())

    return BattleResult(
        stage_id=int(config.stage_id),
        seed=int(config.seed),
        crit_mode=active_rng.crit_mode.value,
        cleared=cleared,
        team_wiped=wiped,
        final_av=final_av,
        final_cycle=final_cycle,
        final_wave=final_wave,
        steps=steps,
        total_damage=total_damage,
        dpav=total_damage / eff_av,
        damage_by_actor=damage_by_actor,
        damage_by_owner=damage_by_owner,
        damage_by_type=damage_by_type,
        ult_counts=ult_counts,
        action_counts=action_counts,
        timeline=timeline,
        downed_count=len(downed_allies),
        first_down_av=first_down_av,
        remaining_hp_share=_compute_remaining_hp_share(sim, director, cleared),
        hits_taken=hits_taken,
        support_skills=support_skills,
        early_stopped=early_stopped,
        challenge_mode=challenge_mode,
        moc_cycles=moc_cycles,
        global_cycle=global_cycle,
        wave_avs=tuple(round(float(x), 4) for x in wave_avs),
        final_wave_av=final_wave_av,
        ult_energy_overflow=round(float(ult_energy_overflow), 2),
        ult_overflow_targets=ult_overflow_targets,
        ally_target_capable_members=ally_target_capable,
        unapplied_overrides=unapplied_overrides,
    )


def run_monte_carlo(
    config: FreeRunConfig,
    n_runs: int = 20,
    *,
    base_seed: int = 1,
    crit_mode: Union[CritMode, str] = CritMode.SAMPLE,
    roster: Optional[V2LogRoster] = None,
    db: Optional[CharacterDB] = None,
    loader: Optional[GameDataLoader] = None,
    stage_factory: Optional[StageFactory] = None,
) -> MonteCarloSummary:
    """运行 N 次可控随机种子的 Monte-Carlo 战斗仿真并返回分布指标。"""
    n = max(1, int(n_runs))
    v2_roster, char_db, vm_loader, s_factory = _resolve_shared_assets(
        config, roster=roster, db=db, loader=loader, stage_factory=stage_factory
    )
    results: List[BattleResult] = []
    for i in range(n):
        run_cfg = config.with_overrides(seed=int(base_seed) + i, crit_mode=crit_mode)
        results.append(
            run_battle(
                run_cfg,
                roster=v2_roster,
                db=char_db,
                loader=vm_loader,
                stage_factory=s_factory,
            )
        )

    dmgs = sorted(r.total_damage for r in results)
    avs = sorted(r.final_av for r in results)
    dpavs = [r.dpav for r in results]
    clear_rate = sum(1 for r in results if r.cleared) / float(n)
    zero_cycle_rate = sum(1 for r in results if r.cleared and r.final_cycle == 0) / float(n)
    wipe_rate = sum(1 for r in results if r.team_wiped) / float(n)

    owner_sums: Dict[str, float] = {}
    for r in results:
        for k, v in r.damage_by_owner.items():
            owner_sums[k] = owner_sums.get(k, 0.0) + v
    mean_by_owner = {k: v / float(n) for k, v in owner_sums.items()}

    eff_mode = crit_mode.value if isinstance(crit_mode, CritMode) else str(crit_mode).lower()
    return MonteCarloSummary(
        stage_id=int(config.stage_id),
        n_runs=n,
        crit_mode=eff_mode,
        clear_rate=clear_rate,
        zero_cycle_rate=zero_cycle_rate,
        wipe_rate=wipe_rate,
        mean_damage=statistics.fmean(dmgs),
        std_damage=statistics.pstdev(dmgs) if n > 1 else 0.0,
        p10_damage=_quantile(dmgs, 0.10),
        p50_damage=_quantile(dmgs, 0.50),
        p90_damage=_quantile(dmgs, 0.90),
        mean_av=statistics.fmean(avs),
        p50_av=_quantile(avs, 0.50),
        p90_av=_quantile(avs, 0.90),
        mean_dpav=statistics.fmean(dpavs),
        mean_damage_by_owner=mean_by_owner,
        results=tuple(results),
    )


def compare_variants(
    base_config: FreeRunConfig,
    variants: Mapping[str, FreeRunConfig],
    *,
    baseline_name: str = "baseline",
    n_runs: int = 1,
    base_seed: Optional[int] = None,
    roster: Optional[V2LogRoster] = None,
    db: Optional[CharacterDB] = None,
    loader: Optional[GameDataLoader] = None,
    stage_factory: Optional[StageFactory] = None,
) -> ComparisonReport:
    """在共同随机种子 (CRN) 口径下对比基线与多个配装/排轴变体。"""
    v2_roster, char_db, vm_loader, s_factory = _resolve_shared_assets(
        base_config, roster=roster, db=db, loader=loader, stage_factory=stage_factory
    )
    seed0 = int(base_config.seed if base_seed is None else base_seed)
    n = max(1, int(n_runs))

    def _eval_cfg(cfg: FreeRunConfig) -> Tuple[float, float, float, float]:
        if n == 1:
            res = run_battle(
                cfg.with_overrides(seed=seed0),
                roster=v2_roster,
                db=char_db,
                loader=vm_loader,
                stage_factory=s_factory,
            )
            return res.total_damage, res.dpav, res.final_av, (1.0 if res.cleared else 0.0)
        mc = run_monte_carlo(
            cfg,
            n_runs=n,
            base_seed=seed0,
            crit_mode=cfg.crit_mode,
            roster=v2_roster,
            db=char_db,
            loader=vm_loader,
            stage_factory=s_factory,
        )
        return mc.mean_damage, mc.mean_dpav, mc.mean_av, mc.clear_rate

    b_dmg, b_dpav, b_av, b_clr = _eval_cfg(base_config)
    deltas: List[VariantDelta] = []
    for name, v_cfg in variants.items():
        v_dmg, v_dpav, v_av, v_clr = _eval_cfg(v_cfg)
        d_dmg = v_dmg - b_dmg
        d_dpav = v_dpav - b_dpav
        deltas.append(
            VariantDelta(
                name=str(name),
                baseline_damage=b_dmg,
                variant_damage=v_dmg,
                damage_delta=d_dmg,
                damage_pct=(d_dmg / b_dmg * 100.0) if b_dmg > 0.0 else 0.0,
                baseline_dpav=b_dpav,
                variant_dpav=v_dpav,
                dpav_delta=d_dpav,
                dpav_pct=(d_dpav / b_dpav * 100.0) if b_dpav > 0.0 else 0.0,
                baseline_av=b_av,
                variant_av=v_av,
                av_delta=v_av - b_av,
                clear_rate_delta=v_clr - b_clr,
            )
        )

    eff_mode = (
        base_config.crit_mode.value
        if isinstance(base_config.crit_mode, CritMode)
        else str(base_config.crit_mode).lower()
    )
    return ComparisonReport(
        baseline_name=baseline_name,
        n_runs=n,
        crit_mode=eff_mode,
        deltas=tuple(deltas),
    )


def marginal_substat_analysis(
    base_config: FreeRunConfig,
    target_member: str,
    *,
    substats: Optional[Sequence[str]] = None,
    rolls: int = 1,
    n_runs: int = 1,
    base_seed: Optional[int] = None,
    roster: Optional[V2LogRoster] = None,
    db: Optional[CharacterDB] = None,
    loader: Optional[GameDataLoader] = None,
    stage_factory: Optional[StageFactory] = None,
) -> ComparisonReport:
    """按官方 `RELIC_SUB_RULES` 中档（base + step_val）评估指定角色的边际词条收益。"""
    mid_roll_by_key: Dict[str, float] = {}
    for rule in RELIC_SUB_RULES.values():
        k = str(rule.get("key") or "")
        if k and k != "unknown":
            mid_roll_by_key[k] = float(rule["base"]) + float(rule["step_val"])

    cand_keys = list(
        substats
        if substats is not None
        else ("crit_rate", "crit_dmg", "atk_pct", "hp_pct", "def_pct", "break_effect", "spd")
    )
    target_norm = target_member.replace("•", "").replace("·", "").replace(" ", "").lower()

    def _member_matches(item: Union[int, str, RosterEntry, MemberSpec]) -> bool:
        if isinstance(item, MemberSpec):
            ref = item.display_name or (item.member.name if isinstance(item.member, RosterEntry) else str(item.member))
        elif isinstance(item, RosterEntry):
            ref = item.name
        else:
            ref = str(item)
        ref_norm = ref.replace("•", "").replace("·", "").replace(" ", "").lower()
        return ref_norm == target_norm or target_norm in ref_norm

    variants: Dict[str, FreeRunConfig] = {}
    for sk in cand_keys:
        if sk not in mid_roll_by_key:
            raise ValueError(f"RELIC_SUB_RULES 中未找到词条键 {sk!r}")
        delta_val = mid_roll_by_key[sk] * float(rolls)
        new_members: List[Union[int, str, RosterEntry, MemberSpec]] = []
        matched_any = False
        for item in base_config.members:
            if not matched_any and _member_matches(item):
                matched_any = True
                spec = item if isinstance(item, MemberSpec) else MemberSpec(member=item)
                merged = dict(spec.stat_deltas)
                merged[sk] = merged.get(sk, 0.0) + delta_val
                new_members.append(replace(spec, stat_deltas=merged))
            else:
                new_members.append(item)
        if not matched_any:
            raise KeyError(f"配置队伍中未找到目标成员: {target_member!r}")
        label = f"{target_member} +{rolls}x{sk} ({delta_val:+.4g})"
        variants[label] = base_config.with_overrides(members=tuple(new_members))

    return compare_variants(
        base_config,
        variants,
        baseline_name=f"{target_member} baseline",
        n_runs=n_runs,
        base_seed=base_seed,
        roster=roster,
        db=db,
        loader=loader,
        stage_factory=stage_factory,
    )
