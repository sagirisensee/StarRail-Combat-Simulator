# coding: utf-8
"""M4 自动搜轴引擎：字典序评分、AV 早停剪枝、多路探索、独立精炼与极简裁剪。

核心架构：
1. **字典序多目标评分 (`SearchOutcome` / `compare_outcomes`)**：
   按 `通关 > 减员数少 > AV 低(未通看剩余血量占比低) > 总伤害高 > 受击少 > 战技消耗少 > 覆写更简洁` 排序；
2. **热路径加速 (`score_only=True` + 动态 `early_stop_av` + `canonical_key()` 记忆化缓存)**：
   全程复用单套 `GameDataLoader`/`StageFactory`/`CharacterDB`/`V2LogRoster`，
   对已知不优于当前最优通关 AV 的分支在战斗中途早停；
3. **多路探索 + 独立精炼 (`RotationSearcher`)**：
   多路独立随机种子 (`seed + lane * 7919`) 探索不同局部最优盆地，对 Top-K 独立做局部坐标下降精炼，
   全过程严格遵守 `PlanLock` 前缀锁；
4. **极简裁剪与因果解释 (`simplify_plan` / `BasicReason`)**：
   对最终最优轴逐项尝试删减非锁定覆写，保留真正影响结果的极简轴并输出每项保留原因。
"""
from __future__ import annotations

from dataclasses import dataclass, replace
import random
from typing import Any, Callable, Dict, List, Optional, Sequence, Tuple

from simulator.db.character_db import CharacterDB
from simulator.freerun.plan import (
    MemberPlan,
    PlanController,
    PlanLock,
    RotationPlan,
    UltAnchor,
)
from simulator.freerun.policy import UltWindow
from simulator.freerun.roster import MemberSpec, RosterEntry, V2LogRoster
from simulator.freerun.runner import (
    BattleResult,
    FreeRunConfig,
    _resolve_shared_assets,
    run_battle,
)
from simulator.vm.loader import GameDataLoader
from simulator.vm.stage_factory import StageFactory


_ROTATION_CANDIDATES: Tuple[str, ...] = (
    "skill",
    "basic",
    "skill-every-2",
    "skill-every-3",
    "basic-every-2",
)

_ULT_DELAY_WINDOWS: Tuple[str, ...] = (
    UltWindow.TURN_BEGIN.value,
    UltWindow.AFTER_ACTION.value,
    UltWindow.AFTER_ULTIMATE.value,
    UltWindow.PRE_TURN_END.value,
    UltWindow.WAVE_START.value,
)


@dataclass(frozen=True)
class SearchOutcome:
    """单次排轴评估的字典序评分快照。"""

    cleared: bool
    downed_count: int
    final_av: float
    final_cycle: int
    remaining_hp_share: float
    total_damage: float
    hits_taken: int
    support_skills: int
    override_count: int
    early_stopped: bool = False

    @classmethod
    def from_result(cls, result: BattleResult, *, override_count: int = 0) -> "SearchOutcome":
        return cls(
            cleared=bool(result.cleared),
            downed_count=int(result.downed_count),
            final_av=float(result.final_av),
            final_cycle=int(result.final_cycle),
            remaining_hp_share=float(result.remaining_hp_share),
            total_damage=float(result.total_damage),
            hits_taken=int(result.hits_taken),
            support_skills=int(result.support_skills),
            override_count=int(override_count),
            early_stopped=bool(result.early_stopped),
        )

    def sort_key(self) -> Tuple[Any, ...]:
        primary_progress = (
            (self.final_cycle, round(self.final_av, 4))
            if self.cleared
            else (999999, round(self.remaining_hp_share, 6))
        )
        return (
            0 if self.cleared else 1,
            self.downed_count,
            primary_progress,
            -round(self.total_damage, 2),
            self.hits_taken,
            self.support_skills,
            self.override_count,
        )


def compare_outcomes(a: SearchOutcome, b: SearchOutcome, *, av_epsilon: float = 0.05) -> int:
    """字典序比较两个排轴结果：返回 -1 表示 a 更优，+1 表示 b 更优，0 表示打平。"""
    if a.cleared != b.cleared:
        return -1 if a.cleared else 1
    if a.downed_count != b.downed_count:
        return -1 if a.downed_count < b.downed_count else 1
    if a.cleared:
        if a.final_cycle != b.final_cycle:
            return -1 if a.final_cycle < b.final_cycle else 1
        if abs(a.final_av - b.final_av) > av_epsilon:
            return -1 if a.final_av < b.final_av else 1
    else:
        if abs(a.remaining_hp_share - b.remaining_hp_share) > 1e-6:
            return -1 if a.remaining_hp_share < b.remaining_hp_share else 1
    if abs(a.total_damage - b.total_damage) > 1.0:
        return -1 if a.total_damage > b.total_damage else 1
    if a.hits_taken != b.hits_taken:
        return -1 if a.hits_taken < b.hits_taken else 1
    if a.support_skills != b.support_skills:
        return -1 if a.support_skills < b.support_skills else 1
    if a.override_count != b.override_count:
        return -1 if a.override_count < b.override_count else 1
    return 0


def _explain_regression(best: SearchOutcome, degraded: SearchOutcome) -> str:
    if best.cleared and not degraded.cleared:
        return "移除后将无法通关"
    if degraded.downed_count > best.downed_count:
        return f"移除后减员增加 (+{degraded.downed_count - best.downed_count})"
    if best.cleared and degraded.cleared and degraded.final_cycle > best.final_cycle:
        return f"移除后通关轮次增加 ({best.final_cycle}T -> {degraded.final_cycle}T)"
    if best.cleared and degraded.cleared and degraded.final_av - best.final_av > 0.05:
        return f"移除后通关 AV 增加 +{degraded.final_av - best.final_av:.2f}"
    if not best.cleared and degraded.remaining_hp_share - best.remaining_hp_share > 1e-4:
        return f"移除后敌方剩余血量占比上升 +{(degraded.remaining_hp_share - best.remaining_hp_share) * 100:.2f}%"
    if best.total_damage - degraded.total_damage > 1.0:
        return f"移除后总伤害下降 -{best.total_damage - degraded.total_damage:,.0f}"
    if degraded.hits_taken > best.hits_taken:
        return f"移除后受击次数增加 (+{degraded.hits_taken - best.hits_taken})"
    if degraded.support_skills > best.support_skills:
        return f"移除后战技消耗增加 (+{degraded.support_skills - best.support_skills})"
    return "移除后综合评分下降"


@dataclass(frozen=True)
class BasicReason:
    """极简裁剪后保留的每一项排轴覆写的因果说明。"""

    member: str
    category: str  # "rotation" | "action" | "target" | "ult_delay" | "ult_target" | "aim" | "ult_order"
    key: str
    value: str
    reason: str


@dataclass(frozen=True)
class SearchCandidate:
    """搜轴过程中的候选方案记录。"""

    plan: RotationPlan
    outcome: SearchOutcome
    lane: int
    phase: str  # "baseline" | "explore" | "refine" | "simplify"


@dataclass
class RotationSearchResult:
    """多路搜轴 + 精炼 + 极简裁剪的完整汇总。"""

    best_plan: RotationPlan
    best_outcome: SearchOutcome
    simplified_plan: RotationPlan
    simplified_outcome: SearchOutcome
    reasons: Tuple[BasicReason, ...]
    baseline_outcome: SearchOutcome
    evaluations: int
    cache_hits: int
    early_stops: int
    lanes_completed: int
    top_candidates: Tuple[SearchCandidate, ...] = ()

    def summary_text(self) -> str:
        st_base = "通关" if self.baseline_outcome.cleared else "未通"
        st_best = "通关" if self.simplified_outcome.cleared else "未通"
        lines = [
            "=== M4 自动搜轴与极简裁剪报告 ===",
            (
                f"  基线: {st_base}, AV={self.baseline_outcome.final_av:.2f}, "
                f"总伤={self.baseline_outcome.total_damage:,.0f}"
            ),
            (
                f"  最优极简轴: {st_best}, AV={self.simplified_outcome.final_av:.2f}, "
                f"总伤={self.simplified_outcome.total_damage:,.0f}, "
                f"覆写数={self.simplified_plan.override_count()} (裁剪前={self.best_plan.override_count()})"
            ),
            (
                f"  搜索统计: 路数={self.lanes_completed} | 实测仿真={self.evaluations} | "
                f"哈希缓存命中={self.cache_hits} | AV早停={self.early_stops}"
            ),
        ]
        if self.reasons:
            lines.append("  关键覆写保留原因:")
            for r in self.reasons:
                lines.append(f"    - [{r.member}] {r.key}={r.value}: {r.reason}")
        return "\n".join(lines)


def _infer_member_names(config: FreeRunConfig) -> Tuple[str, ...]:
    names: List[str] = []
    for item in config.members:
        if isinstance(item, MemberSpec):
            ref = item.display_name or (item.member.name if isinstance(item.member, RosterEntry) else str(item.member))
        elif isinstance(item, RosterEntry):
            ref = item.name
        else:
            ref = str(item)
        names.append(ref)
    return tuple(names)


def _is_action_locked(lock: Optional[PlanLock], member: str, action_idx: int) -> bool:
    return lock is not None and lock.is_action_locked(member, action_idx)


def _is_ult_locked(lock: Optional[PlanLock], member: str, ult_idx: int) -> bool:
    return lock is not None and lock.is_ult_locked(member, ult_idx)


class RotationSearcher:
    """多路探索 + 独立精炼 + 极简裁剪的声明式搜轴器。"""

    def __init__(
        self,
        base_config: FreeRunConfig,
        *,
        base_plan: Optional[RotationPlan] = None,
        roster: Optional[V2LogRoster] = None,
        db: Optional[CharacterDB] = None,
        loader: Optional[GameDataLoader] = None,
        stage_factory: Optional[StageFactory] = None,
        evaluator: Optional[Callable[[RotationPlan, Optional[float]], SearchOutcome]] = None,
    ) -> None:
        self.base_config = base_config
        self.base_plan = base_plan if base_plan is not None else RotationPlan.default_for_members(_infer_member_names(base_config))
        self._custom_evaluator = evaluator
        self._roster: Optional[V2LogRoster] = roster
        self._db: Optional[CharacterDB] = db
        self._loader: Optional[GameDataLoader] = loader
        self._stage_factory: Optional[StageFactory] = stage_factory
        self._assets_ready = evaluator is not None

        self._eval_cache: Dict[str, Tuple[SearchOutcome, Optional[float]]] = {}
        self.evaluations: int = 0
        self.cache_hits: int = 0
        self.early_stops: int = 0

    def _ensure_assets(self) -> None:
        if self._assets_ready:
            return
        self._roster, self._db, self._loader, self._stage_factory = _resolve_shared_assets(
            self.base_config,
            roster=self._roster,
            db=self._db,
            loader=self._loader,
            stage_factory=self._stage_factory,
        )
        self._assets_ready = True

    def evaluate(
        self,
        plan: RotationPlan,
        *,
        early_stop_av: Optional[float] = None,
    ) -> SearchOutcome:
        """评估单个 `RotationPlan`，带 `canonical_key()` 记忆化缓存与 AV 早停。"""
        key = plan.canonical_key()
        entry = self._eval_cache.get(key)
        if entry is not None:
            cached_out, cached_bound = entry
            # 若缓存结果是被某 early_stop_av 提前截断的，仅当本次上限同样更紧（<= cached_bound）时可直接复用；否则重测
            if not cached_out.early_stopped or (
                early_stop_av is not None
                and cached_bound is not None
                and float(early_stop_av) <= cached_bound + 1e-6
            ):
                self.cache_hits += 1
                return cached_out

        self.evaluations += 1
        if self._custom_evaluator is not None:
            outcome = self._custom_evaluator(plan, early_stop_av)
        else:
            self._ensure_assets()
            run_cfg = self.base_config.with_overrides(
                score_only=True,
                early_stop_av=early_stop_av,
            )
            res = run_battle(
                run_cfg,
                roster=self._roster,
                db=self._db,
                loader=self._loader,
                stage_factory=self._stage_factory,
                controller=PlanController(plan),
            )
            outcome = SearchOutcome.from_result(res, override_count=plan.override_count())

        if outcome.early_stopped:
            self.early_stops += 1
            eff_bound = float(early_stop_av) if early_stop_av is not None else float(outcome.final_av)
            if entry is None or (
                entry[0].early_stopped and (entry[1] is None or eff_bound > entry[1])
            ):
                self._eval_cache[key] = (outcome, eff_bound)
        else:
            self._eval_cache[key] = (outcome, None)
        return outcome

    def _dynamic_av_bound(self, best: Optional[SearchOutcome], av_margin: float = 0.05) -> Optional[float]:
        if best is None or not best.cleared or best.downed_count > 0:
            return None
        return float(best.final_av) + float(av_margin)

    def _mutate_plan(
        self,
        plan: RotationPlan,
        rng: random.Random,
        *,
        max_action_idx: int,
        max_ult_idx: int,
    ) -> RotationPlan:
        if not plan.members:
            return plan
        lock = plan.lock
        op = rng.choice(("action", "action", "rotation", "ult_delay", "ult_delay", "aim", "ult_order"))

        if op == "ult_order":
            if len(plan.members) >= 2:
                names = list(plan.ult_order) if plan.ult_order else [m.member for m in plan.members]
                if len(names) >= 2:
                    i, j = rng.sample(range(len(names)), 2)
                    names[i], names[j] = names[j], names[i]
                    return replace(plan, ult_order=tuple(names))
            op = "action"

        if op == "aim":
            return replace(plan, aim="adds" if plan.aim == "boss" else "boss")

        m_idx = rng.randrange(len(plan.members))
        mp = plan.members[m_idx]

        if op == "rotation":
            if lock is not None and lock.locked_actions(mp.member) > 0:
                op = "action"
            else:
                choices = [r for r in _ROTATION_CANDIDATES if r != mp.rotation]
                new_mp = replace(mp, rotation=rng.choice(choices))
                return plan.with_member(m_idx, new_mp)

        if op == "action":
            start_idx = (lock.locked_actions(mp.member) if lock is not None else 0) + 1
            if start_idx <= max_action_idx:
                act_idx = rng.randint(start_idx, max_action_idx)
                new_actions = dict(mp.actions)
                cur = new_actions.get(act_idx)
                if cur is None:
                    new_actions[act_idx] = rng.choice(("skill", "basic"))
                elif rng.random() < 0.35:
                    new_actions.pop(act_idx, None)
                else:
                    new_actions[act_idx] = "basic" if cur == "skill" else "skill"
                return plan.with_member(m_idx, replace(mp, actions=new_actions))

        start_u = (lock.locked_ults(mp.member) if lock is not None else 0) + 1
        if start_u <= max_ult_idx:
            ult_idx = rng.randint(start_u, max_ult_idx)
            new_delays = dict(mp.ult_delays)
            if ult_idx in new_delays and rng.random() < 0.4:
                new_delays.pop(ult_idx, None)
            else:
                if rng.random() < 0.15:
                    new_delays[ult_idx] = UltAnchor(hold_never=True)
                else:
                    win = rng.choice(_ULT_DELAY_WINDOWS)
                    anchor_actor: Optional[str] = None
                    if win in ("after_action", "after_ultimate", "turn_begin", "pre_turn_end") and rng.random() < 0.3:
                        actor_cands = [m.member for m in plan.members]
                        if win != UltWindow.AFTER_ULTIMATE.value:
                            actor_cands.append("boss")
                        if actor_cands:
                            anchor_actor = rng.choice(actor_cands)
                    new_delays[ult_idx] = UltAnchor(window=win, actor=anchor_actor)
            return plan.with_member(m_idx, replace(mp, ult_delays=new_delays))

        return plan

    def _explore_lane(
        self,
        lane_idx: int,
        *,
        start_plan: RotationPlan,
        start_outcome: SearchOutcome,
        budget: int,
        seed: int,
        max_action_idx: int,
        max_ult_idx: int,
        global_best: Optional[SearchOutcome],
    ) -> Tuple[RotationPlan, SearchOutcome]:
        lane_rng = random.Random(int(seed) + int(lane_idx) * 7919)
        cur_plan = start_plan
        cur_out = start_outcome
        best_plan = start_plan
        best_out = start_outcome

        for _ in range(max(0, int(budget))):
            anchor_plan = best_plan if lane_rng.random() < 0.7 else cur_plan
            cand_plan = self._mutate_plan(
                anchor_plan,
                lane_rng,
                max_action_idx=max_action_idx,
                max_ult_idx=max_ult_idx,
            )
            if cand_plan.canonical_key() == anchor_plan.canonical_key():
                continue
            ref_best = best_out if (global_best is None or compare_outcomes(best_out, global_best) < 0) else global_best
            cand_out = self.evaluate(cand_plan, early_stop_av=self._dynamic_av_bound(ref_best))
            if compare_outcomes(cand_out, best_out) < 0:
                best_plan, best_out = cand_plan, cand_out
                cur_plan, cur_out = cand_plan, cand_out
            elif compare_outcomes(cand_out, cur_out) <= 0 or lane_rng.random() < 0.15:
                cur_plan, cur_out = cand_plan, cand_out

        return best_plan, best_out

    def refine_plan(
        self,
        plan: RotationPlan,
        *,
        current_outcome: Optional[SearchOutcome] = None,
        max_passes: int = 2,
        max_evals: int = 24,
        max_action_idx: int = 6,
        max_ult_idx: int = 3,
    ) -> Tuple[RotationPlan, SearchOutcome]:
        """对单个候选轴做局部坐标下降精炼（单动翻转、循环切换、延大窗口微调）。"""
        best_plan = plan
        best_out = current_outcome if current_outcome is not None else self.evaluate(plan)
        lock = plan.lock
        eval_used = 0

        def _interleave(buckets: Sequence[Sequence[RotationPlan]]) -> List[RotationPlan]:
            out: List[RotationPlan] = []
            max_len = max((len(b) for b in buckets), default=0)
            for idx in range(max_len):
                for b in buckets:
                    if idx < len(b):
                        out.append(b[idx])
            return out

        for _ in range(max(1, int(max_passes))):
            improved = False

            # 1. 集火目标切换
            aim_neighbors: List[RotationPlan] = [
                replace(best_plan, aim="adds" if best_plan.aim == "boss" else "boss")
            ]

            # 2. 按成员与类别分别构建邻域并轮流交错（避免紧预算时某类邻域独占评测预算）
            act_by_m: List[List[RotationPlan]] = []
            rot_by_m: List[List[RotationPlan]] = []
            ult_by_m: List[List[RotationPlan]] = []

            for m_idx, mp in enumerate(best_plan.members):
                m_rot: List[RotationPlan] = []
                if lock is None or lock.locked_actions(mp.member) == 0:
                    for rot in _ROTATION_CANDIDATES:
                        if rot != mp.rotation:
                            m_rot.append(best_plan.with_member(m_idx, replace(mp, rotation=rot)))
                rot_by_m.append(m_rot)

                m_act: List[RotationPlan] = []
                start_act = (lock.locked_actions(mp.member) if lock is not None else 0) + 1
                for act_idx in range(start_act, max_action_idx + 1):
                    cur_tok = mp.actions.get(act_idx)
                    for tok in ("skill", "basic"):
                        if tok != cur_tok:
                            new_acts = dict(mp.actions)
                            new_acts[act_idx] = tok
                            m_act.append(best_plan.with_member(m_idx, replace(mp, actions=new_acts)))
                act_by_m.append(m_act)

                m_ult: List[RotationPlan] = []
                start_ult = (lock.locked_ults(mp.member) if lock is not None else 0) + 1
                for ult_idx in range(start_ult, max_ult_idx + 1):
                    if ult_idx in mp.ult_delays:
                        new_d = dict(mp.ult_delays)
                        new_d.pop(ult_idx, None)
                        m_ult.append(best_plan.with_member(m_idx, replace(mp, ult_delays=new_d)))
                    for win in (UltWindow.TURN_BEGIN.value, UltWindow.AFTER_ULTIMATE.value, UltWindow.PRE_TURN_END.value):
                        new_d = dict(mp.ult_delays)
                        new_d[ult_idx] = UltAnchor(window=win)
                        m_ult.append(best_plan.with_member(m_idx, replace(mp, ult_delays=new_d)))
                ult_by_m.append(m_ult)

            neighbors = aim_neighbors + _interleave(
                [_interleave(act_by_m), _interleave(rot_by_m), _interleave(ult_by_m)]
            )

            seen_keys = {best_plan.canonical_key()}
            for cand in neighbors:
                if eval_used >= max_evals:
                    break
                ck = cand.canonical_key()
                if ck in seen_keys:
                    continue
                seen_keys.add(ck)
                eval_used += 1
                cand_out = self.evaluate(cand, early_stop_av=self._dynamic_av_bound(best_out))
                if compare_outcomes(cand_out, best_out) < 0:
                    best_plan, best_out = cand, cand_out
                    improved = True
                    break

            if not improved or eval_used >= max_evals:
                break

        return best_plan, best_out

    def simplify_plan(
        self,
        plan: RotationPlan,
        *,
        target_outcome: Optional[SearchOutcome] = None,
        av_tolerance: float = 0.05,
    ) -> Tuple[RotationPlan, SearchOutcome, Tuple[BasicReason, ...]]:
        """贪心极简裁剪：以初始目标结果为锚点逐项移除非锁定覆写，防止多步删减累积漂移。"""
        cur_plan = plan
        anchor_out = target_outcome if target_outcome is not None else self.evaluate(plan)
        cur_out = anchor_out
        lock = plan.lock
        reasons: List[BasicReason] = []

        def _try_drop(cand: RotationPlan) -> Tuple[bool, SearchOutcome]:
            nonlocal cur_plan, cur_out, anchor_out
            cand_out = self.evaluate(cand)
            if compare_outcomes(cand_out, anchor_out, av_epsilon=av_tolerance) <= 0:
                cur_plan, cur_out = cand, cand_out
                if compare_outcomes(cand_out, anchor_out, av_epsilon=0.0) < 0:
                    anchor_out = cand_out
                return True, cand_out
            return False, cand_out

        # 1. 尝试裁剪全局 aim 与 ult_order
        if cur_plan.aim != "boss":
            old_aim = cur_plan.aim
            ok, cand_out = _try_drop(replace(cur_plan, aim="boss"))
            if not ok:
                reasons.append(
                    BasicReason(
                        member="全队",
                        category="aim",
                        key="aim",
                        value=old_aim,
                        reason=_explain_regression(anchor_out, cand_out),
                    )
                )

        if cur_plan.ult_order is not None:
            old_uo = ",".join(cur_plan.ult_order)
            ok, cand_out = _try_drop(replace(cur_plan, ult_order=None))
            if not ok:
                reasons.append(
                    BasicReason(
                        member="全队",
                        category="ult_order",
                        key="ult_order",
                        value=old_uo,
                        reason=_explain_regression(anchor_out, cand_out),
                    )
                )

        # 2. 逐成员裁剪稀疏覆写（actions -> targets -> ult_targets -> ult_delays -> rotation）
        for m_idx in range(len(cur_plan.members)):
            mp = cur_plan.members[m_idx]

            for act_idx in sorted(list(mp.actions.keys()), reverse=True):
                if _is_action_locked(lock, mp.member, act_idx):
                    continue
                val = mp.actions[act_idx]
                new_acts = dict(mp.actions)
                new_acts.pop(act_idx, None)
                ok, cand_out = _try_drop(cur_plan.with_member(m_idx, replace(mp, actions=new_acts)))
                if ok:
                    mp = cur_plan.members[m_idx]
                else:
                    reasons.append(
                        BasicReason(
                            member=mp.member,
                            category="action",
                            key=f"action#{act_idx}",
                            value=val,
                            reason=_explain_regression(anchor_out, cand_out),
                        )
                    )

            for act_idx in sorted(list(mp.targets.keys()), reverse=True):
                if _is_action_locked(lock, mp.member, act_idx):
                    continue
                val = mp.targets[act_idx]
                new_tgts = dict(mp.targets)
                new_tgts.pop(act_idx, None)
                ok, cand_out = _try_drop(cur_plan.with_member(m_idx, replace(mp, targets=new_tgts)))
                if ok:
                    mp = cur_plan.members[m_idx]
                else:
                    reasons.append(
                        BasicReason(
                            member=mp.member,
                            category="target",
                            key=f"target#{act_idx}",
                            value=val,
                            reason=_explain_regression(anchor_out, cand_out),
                        )
                    )

            for ult_idx in sorted(list(mp.ult_targets.keys()), reverse=True):
                if _is_ult_locked(lock, mp.member, ult_idx):
                    continue
                val = mp.ult_targets[ult_idx]
                new_ut = dict(mp.ult_targets)
                new_ut.pop(ult_idx, None)
                ok, cand_out = _try_drop(cur_plan.with_member(m_idx, replace(mp, ult_targets=new_ut)))
                if ok:
                    mp = cur_plan.members[m_idx]
                else:
                    reasons.append(
                        BasicReason(
                            member=mp.member,
                            category="ult_target",
                            key=f"ult_target#{ult_idx}",
                            value=val,
                            reason=_explain_regression(anchor_out, cand_out),
                        )
                    )

            for ult_idx in sorted(list(mp.ult_delays.keys()), reverse=True):
                if _is_ult_locked(lock, mp.member, ult_idx):
                    continue
                anchor = mp.ult_delays[ult_idx]
                new_ud = dict(mp.ult_delays)
                new_ud.pop(ult_idx, None)
                ok, cand_out = _try_drop(cur_plan.with_member(m_idx, replace(mp, ult_delays=new_ud)))
                if ok:
                    mp = cur_plan.members[m_idx]
                else:
                    val_str = "hold_never" if anchor.hold_never else anchor.window
                    reasons.append(
                        BasicReason(
                            member=mp.member,
                            category="ult_delay",
                            key=f"ult_delay#{ult_idx}",
                            value=val_str,
                            reason=_explain_regression(anchor_out, cand_out),
                        )
                    )

            if mp.rotation is not None and (lock is None or lock.locked_actions(mp.member) == 0):
                base_mp = self.base_plan.get_member(mp.member)
                fallback_rot = base_mp.rotation if base_mp is not None else None
                if mp.rotation != fallback_rot:
                    old_rot = mp.rotation
                    ok, cand_out = _try_drop(cur_plan.with_member(m_idx, replace(mp, rotation=fallback_rot)))
                    if not ok:
                        reasons.append(
                            BasicReason(
                                member=mp.member,
                                category="rotation",
                                key="rotation",
                                value=old_rot,
                                reason=_explain_regression(anchor_out, cand_out),
                            )
                        )

        return cur_plan, cur_out, tuple(reasons)

    def search(
        self,
        *,
        lanes: int = 3,
        explore_budget_per_lane: int = 8,
        refine_budget: int = 16,
        refine_top_k: int = 2,
        max_action_idx: int = 6,
        max_ult_idx: int = 3,
        seed: Optional[int] = None,
        simplify: bool = True,
    ) -> RotationSearchResult:
        """执行「基线评估 -> 多路探索 -> Top-K 独立精炼 -> 极简裁剪」全流程。"""
        base_seed = int(self.base_config.seed if seed is None else seed)
        baseline_out = self.evaluate(self.base_plan)
        global_best_plan = self.base_plan
        global_best_out = baseline_out

        lane_winners: List[SearchCandidate] = [
            SearchCandidate(plan=self.base_plan, outcome=baseline_out, lane=0, phase="baseline")
        ]

        n_lanes = max(1, int(lanes))
        for lane_idx in range(n_lanes):
            l_plan, l_out = self._explore_lane(
                lane_idx,
                start_plan=self.base_plan,
                start_outcome=baseline_out,
                budget=explore_budget_per_lane,
                seed=base_seed,
                max_action_idx=max_action_idx,
                max_ult_idx=max_ult_idx,
                global_best=global_best_out,
            )
            lane_winners.append(SearchCandidate(plan=l_plan, outcome=l_out, lane=lane_idx, phase="explore"))
            if compare_outcomes(l_out, global_best_out) < 0:
                global_best_plan, global_best_out = l_plan, l_out

        # 去重后取 Top-K 独立精炼
        dedup: Dict[str, SearchCandidate] = {}
        for cand in sorted(lane_winners, key=lambda c: c.outcome.sort_key()):
            k = cand.plan.canonical_key()
            if k not in dedup:
                dedup[k] = cand

        refined: List[SearchCandidate] = []
        for cand in list(dedup.values())[: max(1, int(refine_top_k))]:
            r_plan, r_out = self.refine_plan(
                cand.plan,
                current_outcome=cand.outcome,
                max_evals=refine_budget,
                max_action_idx=max_action_idx,
                max_ult_idx=max_ult_idx,
            )
            refined.append(SearchCandidate(plan=r_plan, outcome=r_out, lane=cand.lane, phase="refine"))
            if compare_outcomes(r_out, global_best_out) < 0:
                global_best_plan, global_best_out = r_plan, r_out

        if simplify:
            simp_plan, simp_out, reasons = self.simplify_plan(global_best_plan, target_outcome=global_best_out)
        else:
            simp_plan, simp_out, reasons = global_best_plan, global_best_out, ()

        all_top = sorted(refined + list(dedup.values()), key=lambda c: c.outcome.sort_key())
        seen_top: set[str] = set()
        unique_top: List[SearchCandidate] = []
        for c in all_top:
            ck = c.plan.canonical_key()
            if ck not in seen_top:
                seen_top.add(ck)
                unique_top.append(c)
            if len(unique_top) >= 5:
                break

        return RotationSearchResult(
            best_plan=global_best_plan,
            best_outcome=global_best_out,
            simplified_plan=simp_plan,
            simplified_outcome=simp_out,
            reasons=reasons,
            baseline_outcome=baseline_out,
            evaluations=self.evaluations,
            cache_hits=self.cache_hits,
            early_stops=self.early_stops,
            lanes_completed=n_lanes,
            top_candidates=tuple(unique_top),
        )
