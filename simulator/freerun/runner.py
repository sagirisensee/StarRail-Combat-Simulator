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
    ActionExecuteEvent,
    DamageAppliedEvent,
    SpiritSummonedEvent,
)
from simulator.freerun.policy import PolicyController, TeamPolicy, UltWindow
from simulator.freerun.rng import CritMode, FreeRunRNG
from simulator.freerun.roster import MemberSpec, RosterEntry, V2LogRoster, build_freerun_team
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
    auto_ult: bool = True
    check_invariants: bool = False
    score_only: bool = False
    early_stop_av: Optional[float] = None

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
            auto_ult=bool(data.get("auto_ult", True)),
            check_invariants=bool(data.get("check_invariants", False)),
            score_only=bool(data.get("score_only", False)),
            early_stop_av=float(data["early_stop_av"]) if data.get("early_stop_av") is not None else None,
        )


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
        if runner.built_stage.source_spec.stage_infinite_group_id is not None:
            wave_bp = runner.built_stage.waves[runner.state.wave_index]
            limit = min(len(wave_bp.enemies), runner.state.infinite_wave_max_count)
            if limit > 0:
                unspawned = max(0, limit - runner.state.infinite_wave_cursor)
                active_share_sum = sum(
                    max(0.0, float(getattr(e, "current_hp", 0.0))) / max(1.0, float(getattr(e, "max_hp", 1.0)))
                    for e in enemies
                )
                return max(0.0, min(1.0, (active_share_sum + float(unspawned)) / float(limit)))
        num_waves = max(1, int(runner.built_stage.num_waves))
        remaining_waves = max(0, num_waves - (int(runner.state.wave_index) + 1))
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
    )
    policy_ctrl = controller if controller is not None else PolicyController(team_policy)
    score_only = bool(config.score_only)

    servant_master: Dict[str, str] = {}
    damage_by_actor: Dict[str, float] = {}
    damage_by_owner: Dict[str, float] = {}
    damage_by_type: Dict[str, float] = {}
    ult_counts: Dict[str, int] = {}
    action_counts: Dict[str, int] = {}
    dmg_by_action_id: Dict[int, float] = {}
    raw_actions: List[Tuple[int, float, int, int, str, bool, str, int]] = []
    total_damage = 0.0
    hits_taken = 0
    seen_enemy_hits: set[Tuple[int, str]] = set()
    support_skills = 0
    downed_allies: set[str] = set()
    first_down_av: Optional[float] = None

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

        def _on_spirit_summoned(ev: SpiritSummonedEvent) -> None:
            servant_master[ev.spirit_name] = ev.owner_name

        def _on_dmg(ev: DamageAppliedEvent) -> None:
            nonlocal total_damage, hits_taken
            tgt = sim_inst.get_entity(ev.target_name)
            atk_ent = sim_inst.get_entity(ev.attacker_name)
            if tgt is None:
                return
            if not getattr(tgt, "is_enemy", False):
                if atk_ent is not None and getattr(atk_ent, "is_enemy", False):
                    aid = int(getattr(ev, "action_id", 0) or 0)
                    if aid > 0:
                        hit_key = (aid, str(getattr(tgt, "name", "")))
                        if hit_key not in seen_enemy_hits:
                            seen_enemy_hits.add(hit_key)
                            hits_taken += 1
                    else:
                        hits_taken += 1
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
                damage_by_type[str(dtype_val)] = damage_by_type.get(str(dtype_val), 0.0) + dmg
                aid = int(getattr(ev, "action_id", 0) or 0)
                if aid > 0:
                    dmg_by_action_id[aid] = dmg_by_action_id.get(aid, 0.0) + dmg

        def _on_action(ev: ActionExecuteEvent) -> None:
            nonlocal support_skills
            ent = sim_inst.get_entity(ev.actor_name)
            is_en = bool(getattr(ent, "is_enemy", False)) if ent is not None else False
            if not score_only:
                wave_num = int(getattr(sim_inst, "current_wave", 1) or 1)
                aid = int(getattr(ev, "action_id", 0) or 0)
                raw_actions.append(
                    (aid, float(ev.av), int(ev.cycle), wave_num, ev.actor_name, is_en, ev.action_type, int(ev.skill_config_id))
                )
            if not is_en:
                action_counts[ev.actor_name] = action_counts.get(ev.actor_name, 0) + 1
                ak = str(getattr(getattr(ev, "action_kind", None), "name", "") or "").upper()
                if ak == "ULTIMATE" or str(ev.action_type).startswith("Ultimate"):
                    ult_counts[ev.actor_name] = ult_counts.get(ev.actor_name, 0) + 1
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

        sim_inst.event_bus.subscribe(SpiritSummonedEvent, _on_spirit_summoned)
        sim_inst.event_bus.subscribe(DamageAppliedEvent, _on_dmg)
        sim_inst.event_bus.subscribe(ActionExecuteEvent, _on_action)

    sim, director = build_data_driven_stage(
        config.stage_id,
        team,
        technique_users=tech_users,
        auto_ult=config.auto_ult,
        extra_maze_buff_ids=tuple(config.extra_maze_buff_ids),
        entry_element=config.entry_element,
        entry_toughness=config.entry_toughness,
        initial_energies=init_energies or None,
        stage_factory=s_factory,
        pre_battle_hook=_pre_battle_wire,
    )

    prev_av = float(sim.current_av)
    if config.check_invariants:
        _assert_step_invariants(sim, prev_av)

    steps = 0
    cleared = _is_stage_cleared(sim, director)
    wiped = _is_team_wiped(sim)

    if not cleared and not wiped and not getattr(policy_ctrl, "should_stop", False):
        w_start = _current_wave_num(sim, director)
        policy_ctrl.poll_window(UltWindow.BATTLE_START)
        if director is not None:
            director.after_step()
        _track_downs(sim)
        if config.check_invariants:
            _assert_step_invariants(sim, float(sim.current_av))
        cleared = _is_stage_cleared(sim, director)
        wiped = _is_team_wiped(sim)
        if (
            not cleared
            and not wiped
            and not getattr(policy_ctrl, "should_stop", False)
            and _current_wave_num(sim, director) > w_start
        ):
            policy_ctrl.poll_window(UltWindow.WAVE_START)
            _track_downs(sim)
            if config.check_invariants:
                _assert_step_invariants(sim, float(sim.current_av))
            cleared = _is_stage_cleared(sim, director)
            wiped = _is_team_wiped(sim)

    early_stopped = False
    while not cleared and not wiped and not getattr(policy_ctrl, "should_stop", False) and steps < int(config.max_steps):
        landing_av = float(sim.peek_landing_av())
        if landing_av > float(config.av_budget) + 1e-9:
            break
        if config.early_stop_av is not None and landing_av > float(config.early_stop_av) + 1e-9:
            early_stopped = True
            break
        if config.max_cycles is not None:
            landing_cycle = 0 if landing_av <= 150.0 else 1 + int((landing_av - 150.0) // 100.0)
            if landing_cycle > int(config.max_cycles):
                break
        wave_before = _current_wave_num(sim, director)
        acted = sim.step()
        if director is not None:
            director.after_step()
        _track_downs(sim)
        if acted is None:
            if config.check_invariants:
                _assert_step_invariants(sim, prev_av)
            cleared = _is_stage_cleared(sim, director)
            wiped = _is_team_wiped(sim)
            break
        steps += 1
        prev_av = float(sim.current_av)
        if config.check_invariants:
            _assert_step_invariants(sim, prev_av)
        cleared = _is_stage_cleared(sim, director)
        wiped = _is_team_wiped(sim)
        if not cleared and config.early_stop_av is not None and prev_av > float(config.early_stop_av) + 1e-9:
            early_stopped = True
            break
        wave_after = _current_wave_num(sim, director)
        if (
            wave_after > wave_before
            and not cleared
            and not wiped
            and not getattr(policy_ctrl, "should_stop", False)
        ):
            policy_ctrl.poll_window(UltWindow.WAVE_START)
            if director is not None:
                director.after_step()
            _track_downs(sim)
            prev_av = float(sim.current_av)
            if config.check_invariants:
                _assert_step_invariants(sim, prev_av)
            cleared = _is_stage_cleared(sim, director)
            wiped = _is_team_wiped(sim)

    _track_downs(sim)
    final_av = float(sim.current_av)
    eff_av = max(1.0, final_av)
    timeline = () if score_only else tuple(
        ActionRecord(
            seq=i + 1,
            av=av,
            cycle=cyc,
            wave=wv,
            actor_name=aname,
            is_enemy=is_en,
            action_type=atype,
            skill_config_id=sk_id,
            damage=dmg_by_action_id.get(aid, 0.0) if aid > 0 else 0.0,
        )
        for i, (aid, av, cyc, wv, aname, is_en, atype, sk_id) in enumerate(raw_actions)
    )
    final_wave = (
        int(director.runner.state.wave_index) + 1
        if director is not None and getattr(director, "runner", None) is not None
        else int(getattr(sim, "current_wave", 1) or 1)
    )

    return BattleResult(
        stage_id=int(config.stage_id),
        seed=int(config.seed),
        crit_mode=active_rng.crit_mode.value,
        cleared=cleared,
        team_wiped=wiped,
        final_av=final_av,
        final_cycle=int(sim.current_cycle),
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
