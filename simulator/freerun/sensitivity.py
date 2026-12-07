# coding: utf-8
"""受击目标敏感度分析与可控种子出分率评估（M3 稳定性分析）。

核心机制：
1. 先以基线配置与 `FreeRunRNG(record_enemy_targets=True)` 跑完一场标准对局，
   记录敌方每次随机选靶事件（`EnemyTargetEvent`）；
2. 对前 `max_hits` 次存在多个候选目标的受击节点，逐一用 `enemy_retarget_overrides`
   将当次受击目标替换为其他存活我方成员并重放对局（严格遵循共同随机数 CRN 与真实离散 VM）；
3. 输出每个受击节点的风险等级（`high` / `medium` / `low`）、AV/伤害波动与加权通关率；
4. 可选叠加 `mc_runs` 次可控种子 Monte-Carlo，直接给出整局出分率（通关率 / 0T 率）。
"""
from __future__ import annotations

from dataclasses import dataclass
from typing import Callable, List, Optional, Tuple

from simulator.db.character_db import CharacterDB
from simulator.freerun.policy import PolicyController
from simulator.freerun.rng import CritMode, FreeRunRNG
from simulator.freerun.roster import V2LogRoster
from simulator.freerun.runner import (
    BattleResult,
    FreeRunConfig,
    _resolve_shared_assets,
    run_battle,
)
from simulator.vm.loader import GameDataLoader
from simulator.vm.stage_factory import StageFactory


@dataclass(frozen=True)
class AlternativeTargetOutcome:
    """将某次受击目标改判为另一我方成员后的重放结果。"""

    target_name: str
    probability: float
    cleared: bool
    team_wiped: bool
    final_av: float
    final_cycle: int
    total_damage: float
    av_delta: float
    damage_delta: float
    status_changed: bool
    timeline_diverged: bool


@dataclass(frozen=True)
class HitSensitivityItem:
    """单个敌方受击节点的敏感度评估结果。"""

    hit_index: int
    av: float
    cycle: int
    wave: int
    attacker_name: str
    baseline_target: str
    baseline_probability: float
    candidates: Tuple[str, ...]
    alternatives: Tuple[AlternativeTargetOutcome, ...]
    risk_level: str  # "high" | "medium" | "low"
    max_av_delta: float
    min_av_delta: float
    max_damage_delta: float
    clear_rate_at_hit: float


@dataclass
class HitSensitivityReport:
    """整场战斗的受击目标敏感度与出分率报告。"""

    stage_id: int
    seed: int
    baseline: BattleResult
    total_enemy_hits: int
    analyzed_hits: int
    items: Tuple[HitSensitivityItem, ...]
    mc_runs: int = 0
    mc_crit_mode: Optional[str] = None
    mc_clear_rate: Optional[float] = None
    mc_zero_cycle_rate: Optional[float] = None

    def high_risk_hits(self) -> Tuple[HitSensitivityItem, ...]:
        return tuple(item for item in self.items if item.risk_level == "high")

    def summary_text(self) -> str:
        status = "通关" if self.baseline.cleared else ("团灭" if self.baseline.team_wiped else "超时")
        lines = [
            f"=== 关卡 {self.stage_id} 受击目标敏感度报告 (seed={self.seed}, 基线={status}, AV={self.baseline.final_av:.2f}) ===",
            f"  敌方总选靶次数={self.total_enemy_hits} | 已分析关键节点={self.analyzed_hits} | 高风险节点={len(self.high_risk_hits())}",
        ]
        if self.mc_runs > 0 and self.mc_clear_rate is not None and self.mc_zero_cycle_rate is not None:
            crit_label = self.mc_crit_mode or "unknown"
            lines.append(
                f"  可控种子 MC (n={self.mc_runs}, crit={crit_label}): 通关出分率={self.mc_clear_rate * 100:.1f}% | 0T 率={self.mc_zero_cycle_rate * 100:.1f}%"
            )
        for item in self.items:
            tag = {"high": "[高风险]", "medium": "[中风险]", "low": "[低风险]"}.get(item.risk_level, "[未知]")
            lines.append(
                (
                    f"  - Hit#{item.hit_index} AV={item.av:.2f} C{item.cycle} W{item.wave} {item.attacker_name} "
                    f"-> 基线:{item.baseline_target}({item.baseline_probability * 100:.1f}%) {tag} | "
                    f"节点加权通关率={item.clear_rate_at_hit * 100:.1f}% | "
                    f"AV波动=[{item.min_av_delta:+.2f}, {item.max_av_delta:+.2f}]"
                )
            )
            for alt in item.alternatives:
                if alt.status_changed or abs(alt.av_delta) > 1e-6 or alt.timeline_diverged:
                    alt_st = "通关" if alt.cleared else ("团灭" if alt.team_wiped else "未通")
                    lines.append(
                        f"      改打 {alt.target_name}({alt.probability * 100:.1f}%): {alt_st}, "
                        f"ΔAV={alt.av_delta:+.2f}, ΔDmg={alt.damage_delta:+,.0f}"
                    )
        return "\n".join(lines)


def analyze_hit_sensitivity(
    config: FreeRunConfig,
    *,
    max_hits: int = 12,
    av_threshold: float = 1.0,
    dmg_pct_threshold: float = 0.02,
    mc_runs: int = 0,
    mc_base_seed: Optional[int] = None,
    mc_crit_mode: Optional[CritMode] = None,
    controller_factory: Optional[Callable[[], PolicyController]] = None,
    roster: Optional[V2LogRoster] = None,
    db: Optional[CharacterDB] = None,
    loader: Optional[GameDataLoader] = None,
    stage_factory: Optional[StageFactory] = None,
) -> HitSensitivityReport:
    """对前 `max_hits` 次敌方随机受击逐一改判目标，评估出分风险与轴线敏感度。"""
    v2_roster, char_db, vm_loader, s_factory = _resolve_shared_assets(
        config, roster=roster, db=db, loader=loader, stage_factory=stage_factory
    )

    base_rng = FreeRunRNG(
        seed=config.seed,
        crit_mode=config.crit_mode,
        deterministic_targets=config.deterministic_targets,
        record_enemy_targets=True,
    )
    base_ctrl = controller_factory() if controller_factory is not None else None
    base_res = run_battle(
        config,
        roster=v2_roster,
        db=char_db,
        loader=vm_loader,
        stage_factory=s_factory,
        controller=base_ctrl,
        rng_ctrl=base_rng,
    )

    events = list(base_rng.enemy_target_events)
    items: List[HitSensitivityItem] = []
    fast_cfg = config.with_overrides(score_only=True)
    base_dmg_ref = max(1.0, float(base_res.total_damage))

    for ev in events:
        if len(items) >= max(0, int(max_hits)):
            break
        if len(ev.candidates) < 2:
            continue

        total_w = sum(ev.weights) if ev.weights else 0.0
        prob_by_name = {
            name: (ev.weights[i] / total_w if total_w > 0.0 else 1.0 / len(ev.candidates))
            for i, name in enumerate(ev.candidates)
        }
        base_prob = prob_by_name.get(ev.chosen_name, 0.0)

        alts: List[AlternativeTargetOutcome] = []
        weighted_clear = base_prob * (1.0 if base_res.cleared else 0.0)
        any_high = False
        any_medium = False
        av_deltas: List[float] = [0.0]
        dmg_deltas: List[float] = [0.0]

        for cand_name in ev.candidates:
            if cand_name == ev.chosen_name:
                continue
            alt_rng = FreeRunRNG(
                seed=config.seed,
                crit_mode=config.crit_mode,
                deterministic_targets=config.deterministic_targets,
                enemy_retarget_overrides={ev.hit_index: cand_name},
            )
            alt_ctrl = controller_factory() if controller_factory is not None else None
            alt_res = run_battle(
                fast_cfg,
                roster=v2_roster,
                db=char_db,
                loader=vm_loader,
                stage_factory=s_factory,
                controller=alt_ctrl,
                rng_ctrl=alt_rng,
            )
            av_delta = float(alt_res.final_av - base_res.final_av)
            dmg_delta = float(alt_res.total_damage - base_res.total_damage)
            status_changed = (
                alt_res.cleared != base_res.cleared
                or alt_res.team_wiped != base_res.team_wiped
                or alt_res.final_cycle != base_res.final_cycle
            )
            timeline_diverged = (
                status_changed
                or abs(av_delta) > 1e-6
                or alt_res.action_counts != base_res.action_counts
                or alt_res.ult_counts != base_res.ult_counts
            )
            alt_prob = prob_by_name.get(cand_name, 0.0)
            weighted_clear += alt_prob * (1.0 if alt_res.cleared else 0.0)
            av_deltas.append(av_delta)
            dmg_deltas.append(dmg_delta)

            if (base_res.cleared and not alt_res.cleared) or (not base_res.team_wiped and alt_res.team_wiped) or (
                base_res.cleared and alt_res.cleared and alt_res.final_cycle > base_res.final_cycle
            ):
                any_high = True
            elif abs(av_delta) >= float(av_threshold) or abs(dmg_delta) / base_dmg_ref >= float(dmg_pct_threshold):
                any_medium = True

            alts.append(
                AlternativeTargetOutcome(
                    target_name=cand_name,
                    probability=alt_prob,
                    cleared=alt_res.cleared,
                    team_wiped=alt_res.team_wiped,
                    final_av=alt_res.final_av,
                    final_cycle=alt_res.final_cycle,
                    total_damage=alt_res.total_damage,
                    av_delta=av_delta,
                    damage_delta=dmg_delta,
                    status_changed=status_changed,
                    timeline_diverged=timeline_diverged,
                )
            )

        risk_level = "high" if any_high else ("medium" if any_medium else "low")
        items.append(
            HitSensitivityItem(
                hit_index=ev.hit_index,
                av=ev.av,
                cycle=ev.cycle,
                wave=ev.wave,
                attacker_name=ev.attacker_name,
                baseline_target=ev.chosen_name,
                baseline_probability=base_prob,
                candidates=ev.candidates,
                alternatives=tuple(alts),
                risk_level=risk_level,
                max_av_delta=max(av_deltas),
                min_av_delta=min(av_deltas),
                max_damage_delta=max(dmg_deltas, key=lambda x: abs(x)),
                clear_rate_at_hit=max(0.0, min(1.0, weighted_clear)),
            )
        )

    mc_crit_mode_str: Optional[str] = None
    mc_clear_rate: Optional[float] = None
    mc_zero_cycle_rate: Optional[float] = None
    n_mc = max(0, int(mc_runs))
    if n_mc > 0:
        seed0 = int(config.seed if mc_base_seed is None else mc_base_seed)
        eff_crit = mc_crit_mode if mc_crit_mode is not None else config.crit_mode
        mc_crit_mode_str = eff_crit.value if isinstance(eff_crit, CritMode) else str(eff_crit)
        mc_clears = 0
        mc_zeros = 0
        for i in range(n_mc):
            mc_cfg = fast_cfg.with_overrides(seed=seed0 + i, crit_mode=eff_crit, deterministic_targets=False)
            mc_ctrl = controller_factory() if controller_factory is not None else None
            mc_res = run_battle(
                mc_cfg,
                roster=v2_roster,
                db=char_db,
                loader=vm_loader,
                stage_factory=s_factory,
                controller=mc_ctrl,
            )
            if mc_res.cleared:
                mc_clears += 1
                if mc_res.final_cycle == 0:
                    mc_zeros += 1
        mc_clear_rate = mc_clears / float(n_mc)
        mc_zero_cycle_rate = mc_zeros / float(n_mc)

    return HitSensitivityReport(
        stage_id=int(config.stage_id),
        seed=int(config.seed),
        baseline=base_res,
        total_enemy_hits=len(events),
        analyzed_hits=len(items),
        items=tuple(items),
        mc_runs=n_mc,
        mc_crit_mode=mc_crit_mode_str,
        mc_clear_rate=mc_clear_rate,
        mc_zero_cycle_rate=mc_zero_cycle_rate,
    )
