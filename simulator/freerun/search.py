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

from concurrent.futures import FIRST_COMPLETED, ProcessPoolExecutor, wait
from contextlib import contextmanager
from dataclasses import dataclass, replace
import pickle
import random
import time
from typing import Any, Callable, Dict, Iterator, List, Optional, Sequence, Tuple

from simulator.db.character_db import CharacterDB
from simulator.freerun.plan import (
    MemberPlan,
    PlanController,
    PlanLock,
    RotationPlan,
    UltAnchor,
    rotation_to_cycle,
)
from simulator.freerun.policy import UltWindow
from simulator.freerun.roster import MemberSpec, RosterEntry, V2LogRoster
from simulator.freerun.runner import (
    BattleResult,
    FreeRunConfig,
    _resolve_shared_assets,
    run_battle,
)
from simulator.freerun.scoring import (
    VALID_SCORING_MODES,
    challenge_mode_label,
    resolve_scoring_mode,
    scoring_mode_label,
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

_COORDINATE_ROTATIONS: Tuple[str, ...] = (
    "skill",
    "basic",
    "skill-every-2",
    "skill-every-3",
    "basic-every-2",
    "basic-every-3",
)

_ROTATION_SP_WEIGHTS: Dict[str, float] = {
    "basic": 1.0,
    "skill-every-3": 1.0 / 3.0,
    "skill-every-2": 0.0,
    "basic-every-2": 0.0,
    "basic-every-3": -1.0 / 3.0,
    "skill": -1.0,
}

_SEARCH_WORKER_CTX: Dict[str, Any] = {}


def _extract_roster_entries(roster: Optional[V2LogRoster]) -> Optional[Tuple[RosterEntry, ...]]:
    """提取可跨进程序列化的角色面板快照元组（Windows spawn 兼容）。"""
    if roster is None:
        return None
    entries: List[RosterEntry] = []
    for variants in getattr(roster, "_variants_by_uid", {}).values():
        entries.extend(variants)
    return tuple(entries)


def _make_picklable_worker_config(config: FreeRunConfig) -> FreeRunConfig:
    """剥离不可序列化策略闭包，构建干净 Worker FreeRunConfig（PlanController 会接管全部决策）。"""
    clean_members: List[Any] = []
    for item in config.members:
        if isinstance(item, MemberSpec):
            clean_members.append(replace(item, policy=None))
        else:
            clean_members.append(item)
    return replace(
        config,
        members=tuple(clean_members),
        extra_maze_buff_ids=tuple(int(x) for x in config.extra_maze_buff_ids),
        policy=None,
    )


def _init_search_worker(
    base_config: FreeRunConfig,
    roster_entries: Optional[Tuple[RosterEntry, ...]],
) -> None:
    """多进程 Worker 初始化：每进程仅加载一次官方静态资源与 V2 角色库。"""
    roster = V2LogRoster(roster_entries) if roster_entries is not None else None
    res_roster, db, loader, stage_factory = _resolve_shared_assets(
        base_config,
        roster=roster,
        db=None,
        loader=None,
        stage_factory=None,
    )
    _SEARCH_WORKER_CTX.clear()
    _SEARCH_WORKER_CTX.update(
        {
            "base_config": base_config,
            "roster": res_roster,
            "db": db,
            "loader": loader,
            "stage_factory": stage_factory,
        }
    )


def _eval_plan_in_worker(
    plan: RotationPlan,
    early_stop_av: Optional[float],
    early_stop_moc_cycles: Optional[int] = None,
    early_stop_final_wave_av: Optional[float] = None,
    scoring_mode: str = "auto",
) -> "SearchOutcome":
    """Worker 进程内单次极速排轴评估入口。"""
    ctx = _SEARCH_WORKER_CTX
    run_cfg = ctx["base_config"].with_overrides(
        score_only=True,
        early_stop_av=early_stop_av,
        early_stop_moc_cycles=early_stop_moc_cycles,
        early_stop_final_wave_av=early_stop_final_wave_av,
    )
    res = run_battle(
        run_cfg,
        roster=ctx["roster"],
        db=ctx["db"],
        loader=ctx["loader"],
        stage_factory=ctx["stage_factory"],
        controller=PlanController(plan),
    )
    eff_mode = resolve_scoring_mode(scoring_mode, getattr(res, "challenge_mode", "Other"))
    return SearchOutcome.from_result(
        res,
        override_count=plan.override_count(),
        scoring_mode=eff_mode,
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
    final_wave_av: Optional[float] = None
    wave_avs: Tuple[float, ...] = ()
    moc_cycles: Optional[int] = None
    scoring_mode: str = "anomaly_av"

    @property
    def effective_moc_cycles(self) -> int:
        return int(self.moc_cycles) if self.moc_cycles is not None else int(self.final_cycle)

    @property
    def effective_final_wave_av(self) -> float:
        return float(self.final_wave_av) if self.final_wave_av is not None else float(self.final_av)

    @classmethod
    def from_result(
        cls,
        result: BattleResult,
        *,
        override_count: int = 0,
        scoring_mode: Optional[str] = None,
    ) -> "SearchOutcome":
        eff_mode = resolve_scoring_mode(scoring_mode, getattr(result, "challenge_mode", "Other"))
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
            final_wave_av=float(getattr(result, "final_wave_av", result.final_av)),
            wave_avs=tuple(float(x) for x in (getattr(result, "wave_avs", ()) or ())),
            moc_cycles=int(getattr(result, "moc_cycles", result.final_cycle)),
            scoring_mode=eff_mode,
        )

    def sort_key(self, scoring_mode: Optional[str] = None) -> Tuple[Any, ...]:
        mode = scoring_mode or self.scoring_mode or "anomaly_av"
        if not self.cleared:
            if mode == "pf_score":
                primary_progress: Tuple[Any, ...] = (
                    999999,
                    round(self.remaining_hp_share, 6),
                    -round(self.total_damage, 2),
                )
            else:
                primary_progress = (999999, round(self.remaining_hp_share, 6))
        elif mode == "moc_cycle":
            primary_progress = (
                0,
                self.effective_moc_cycles,
                round(self.effective_final_wave_av, 4),
                round(self.final_av, 4),
            )
        elif mode in ("as_av", "pf_score"):
            primary_progress = (0, round(self.final_av, 4))
        else:
            primary_progress = (0, self.final_cycle, round(self.final_av, 4))
        return (
            0 if self.cleared else 1,
            self.downed_count,
            primary_progress,
            -round(self.total_damage, 2),
            self.hits_taken,
            self.support_skills,
            self.override_count,
        )


def compare_outcomes(
    a: SearchOutcome,
    b: SearchOutcome,
    *,
    av_epsilon: float = 0.05,
    scoring_mode: Optional[str] = None,
) -> int:
    """字典序比较两个排轴结果：返回 -1 表示 a 更优，+1 表示 b 更优，0 表示打平。"""
    if a.cleared != b.cleared:
        return -1 if a.cleared else 1
    if a.downed_count != b.downed_count:
        return -1 if a.downed_count < b.downed_count else 1
    mode = scoring_mode or a.scoring_mode or b.scoring_mode or "anomaly_av"
    if a.cleared:
        if mode == "moc_cycle":
            if a.effective_moc_cycles != b.effective_moc_cycles:
                return -1 if a.effective_moc_cycles < b.effective_moc_cycles else 1
            if abs(a.effective_final_wave_av - b.effective_final_wave_av) > av_epsilon:
                return -1 if a.effective_final_wave_av < b.effective_final_wave_av else 1
            if abs(a.final_av - b.final_av) > av_epsilon:
                return -1 if a.final_av < b.final_av else 1
        elif mode in ("as_av", "pf_score"):
            if abs(a.final_av - b.final_av) > av_epsilon:
                return -1 if a.final_av < b.final_av else 1
        else:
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


def _explain_regression(
    best: SearchOutcome,
    degraded: SearchOutcome,
    *,
    scoring_mode: Optional[str] = None,
) -> str:
    mode = scoring_mode or best.scoring_mode or degraded.scoring_mode or "anomaly_av"
    if best.cleared and not degraded.cleared:
        return "移除后将无法通关"
    if degraded.downed_count > best.downed_count:
        return f"移除后减员增加 (+{degraded.downed_count - best.downed_count})"
    if best.cleared and degraded.cleared:
        if mode == "moc_cycle":
            if degraded.effective_moc_cycles > best.effective_moc_cycles:
                return f"移除后混沌轮次增加 ({best.effective_moc_cycles}T -> {degraded.effective_moc_cycles}T)"
            if degraded.effective_final_wave_av - best.effective_final_wave_av > 0.05:
                return f"移除后末波 AV 增加 +{degraded.effective_final_wave_av - best.effective_final_wave_av:.2f}"
        elif mode == "as_av":
            if degraded.final_av - best.final_av > 0.05:
                return f"移除后末日通关 AV 增加 +{degraded.final_av - best.final_av:.2f}"
        elif mode == "pf_score":
            if degraded.final_av - best.final_av > 0.05:
                return f"移除后通关 AV 增加 +{degraded.final_av - best.final_av:.2f}"
        else:
            if degraded.final_cycle > best.final_cycle:
                return f"移除后通关轮次增加 ({best.final_cycle}T -> {degraded.final_cycle}T)"
            if degraded.final_av - best.final_av > 0.05:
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
    workers_used: int = 1
    elapsed_s: float = 0.0
    challenge_mode: str = "Other"
    scoring_mode: str = "anomaly_av"

    def summary_text(self) -> str:
        st_base = "通关" if self.baseline_outcome.cleared else "未通"
        st_best = "通关" if self.simplified_outcome.cleared else "未通"
        mode_tag = f"{challenge_mode_label(self.challenge_mode)} · {scoring_mode_label(self.scoring_mode)}"
        base_wave_note = (
            f", 末波={self.baseline_outcome.effective_final_wave_av:.2f} AV"
            if self.scoring_mode == "moc_cycle"
            else ""
        )
        best_wave_note = (
            f", 末波={self.simplified_outcome.effective_final_wave_av:.2f} AV"
            if self.scoring_mode == "moc_cycle"
            else ""
        )
        lines = [
            f"=== M4 自动搜轴与极简裁剪报告 ({mode_tag}) ===",
            (
                f"  基线: {st_base}, {self.baseline_outcome.final_cycle}T / AV={self.baseline_outcome.final_av:.2f}"
                f"{base_wave_note}, 总伤={self.baseline_outcome.total_damage:,.0f}"
            ),
            (
                f"  最优极简轴: {st_best}, {self.simplified_outcome.final_cycle}T / AV={self.simplified_outcome.final_av:.2f}"
                f"{best_wave_note}, 总伤={self.simplified_outcome.total_damage:,.0f}, "
                f"覆写数={self.simplified_plan.override_count()} (裁剪前={self.best_plan.override_count()})"
            ),
            (
                f"  搜索统计: 路数={self.lanes_completed} | 并发进程={self.workers_used} | "
                f"耗时={self.elapsed_s:.2f}s | 实测仿真={self.evaluations} | "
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


def diagnose_bottlenecks(result: BattleResult, plan: RotationPlan) -> List[str]:
    """根据单次战斗结果与排轴方案输出简洁中文瓶颈诊断（供本地搜轴与 LLM 顾问参考）。"""
    diags: List[str] = []
    if result.team_wiped:
        diags.append(
            f"队伍发生团灭（减员 {result.downed_count} 人，首名阵亡于 {result.first_down_av or result.final_av:.1f} AV），需优先保生存或加快击破/减员控制。"
        )
    elif result.downed_count > 0:
        diags.append(f"战斗中有 {result.downed_count} 名角色倒下（首个倒下 AV={result.first_down_av or 0.0:.1f}），输出或生存循环受损。")

    if not result.cleared:
        rem_pct = result.remaining_hp_share * 100.0
        diags.append(
            f"在当前 AV 预算内未通关（到达 Wave {result.final_wave} / {result.final_cycle}T / {result.final_av:.1f} AV），敌方仍剩余约 {rem_pct:.1f}% 总血量。"
        )
    else:
        diags.append(
            f"已通关（{result.final_cycle}T / {result.final_av:.2f} AV，总伤 {result.total_damage:,.0f}，DPAV {result.dpav:,.1f}），可进一步压低 AV 或减少无效战技消耗。"
        )

    if result.hits_taken >= 8:
        diags.append(f"敌方共命中我方 {result.hits_taken} 次，受击次数偏高，可通过提速击破或延后终结技插入打断敌方节奏。")
    if result.support_skills >= 12:
        diags.append(f"全队共消耗了 {result.support_skills} 次战技点，可能存在 SP 吃紧或低收益战技，可尝试将部分辅助改为 EA/EAA/A。")

    for mp in plan.members:
        acts = result.action_counts.get(mp.member, 0)
        ults = result.ult_counts.get(mp.member, 0)
        if acts >= 3 and ults == 0 and mp.auto_ult:
            diags.append(f"{mp.member} 全场行动 {acts} 次但终结技施放 0 次，可能能量断档或受延大锚点阻塞。")
        dmg = result.damage_by_owner.get(mp.member, 0.0)
        if result.total_damage > 0 and dmg / result.total_damage >= 0.45 and mp.rotation in ("basic", "basic-every-2"):
            diags.append(f"主输出 {mp.member} 伤害占比达 {dmg / result.total_damage * 100:.1f}%，但基础循环偏普攻向，可考虑提升战技覆盖率。")

    return diags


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
        scoring_mode: str = "auto",
    ) -> None:
        self.base_config = base_config
        self.base_plan = base_plan if base_plan is not None else RotationPlan.default_for_members(_infer_member_names(base_config))
        self._custom_evaluator = evaluator
        self._roster: Optional[V2LogRoster] = roster
        self._db: Optional[CharacterDB] = db
        self._loader: Optional[GameDataLoader] = loader
        self._stage_factory: Optional[StageFactory] = stage_factory
        self._assets_ready = evaluator is not None
        self._requested_scoring_mode = str(scoring_mode or "auto").strip().lower() or "auto"

        if stage_factory is not None and getattr(stage_factory, "stage_loader", None) is not None:
            self.challenge_mode: str = stage_factory.stage_loader.detect_challenge_mode(base_config.stage_id)
            self.scoring_mode: str = resolve_scoring_mode(self._requested_scoring_mode, self.challenge_mode)
        else:
            self.challenge_mode = "Other"
            self.scoring_mode = (
                self._requested_scoring_mode
                if self._requested_scoring_mode in VALID_SCORING_MODES
                else "anomaly_av"
            )

        self._eval_cache: Dict[
            str, Tuple[SearchOutcome, Optional[Tuple[Optional[float], Optional[int], Optional[float]]]]
        ] = {}
        self.evaluations: int = 0
        self.cache_hits: int = 0
        self.early_stops: int = 0
        self._active_pool: Optional[ProcessPoolExecutor] = None
        self._active_workers: int = 1
        self._pool_cancel_requested: bool = False

    def _ensure_assets(self) -> None:
        if not self._assets_ready:
            self._roster, self._db, self._loader, self._stage_factory = _resolve_shared_assets(
                self.base_config,
                roster=self._roster,
                db=self._db,
                loader=self._loader,
                stage_factory=self._stage_factory,
            )
            self._assets_ready = True
        if self._stage_factory is not None and getattr(self._stage_factory, "stage_loader", None) is not None:
            self.challenge_mode = self._stage_factory.stage_loader.detect_challenge_mode(self.base_config.stage_id)
            self.scoring_mode = resolve_scoring_mode(self._requested_scoring_mode, self.challenge_mode)

    @contextmanager
    def _worker_pool(self, workers: int) -> Iterator[int]:
        """按需启动多进程 Worker 池；沙箱/不可序列化/单线程场景自动安全回退串行。"""
        req_workers = max(1, int(workers or 1))
        self._pool_cancel_requested = False
        if req_workers <= 1 or self._custom_evaluator is not None:
            self._active_pool = None
            self._active_workers = 1
            yield 1
            return

        self._ensure_assets()
        pool: Optional[ProcessPoolExecutor] = None
        try:
            worker_cfg = _make_picklable_worker_config(self.base_config)
            roster_entries = _extract_roster_entries(self._roster)
            pickle.dumps((worker_cfg, roster_entries))
            pool = ProcessPoolExecutor(
                max_workers=req_workers,
                initializer=_init_search_worker,
                initargs=(worker_cfg, roster_entries),
            )
            self._active_pool = pool
            self._active_workers = req_workers
        except (PermissionError, OSError, RuntimeError, pickle.PicklingError, TypeError):
            if pool is not None:
                pool.shutdown(wait=False, cancel_futures=True)
            self._active_pool = None
            self._active_workers = 1
            yield 1
            return

        was_exc = False
        try:
            yield req_workers
        except BaseException:
            was_exc = True
            raise
        finally:
            self._active_pool = None
            self._active_workers = 1
            if pool is not None:
                if was_exc or self._pool_cancel_requested:
                    pool.shutdown(wait=False, cancel_futures=True)
                else:
                    pool.shutdown(wait=True, cancel_futures=False)

    @staticmethod
    def _is_bound_tighter_or_equal(
        req: Tuple[Optional[float], Optional[int], Optional[float]],
        cached: Tuple[Optional[float], Optional[int], Optional[float]],
    ) -> bool:
        req_av, req_moc, req_w_av = req
        c_av, c_moc, c_w_av = cached
        if c_av is not None:
            if req_av is not None and float(req_av) <= float(c_av) + 1e-6:
                return True
        if c_moc is not None:
            if req_moc is not None:
                if int(req_moc) < int(c_moc):
                    return True
                if int(req_moc) == int(c_moc):
                    if c_w_av is None:
                        return True
                    if req_w_av is not None and float(req_w_av) <= float(c_w_av) + 1e-6:
                        return True
        return False

    def _cache_lookup(
        self,
        key: str,
        early_stop_av: Optional[float],
        early_stop_moc_cycles: Optional[int] = None,
        early_stop_final_wave_av: Optional[float] = None,
    ) -> Optional[SearchOutcome]:
        entry = self._eval_cache.get(key)
        if entry is None:
            return None
        cached_out, cached_bound = entry
        if not cached_out.early_stopped:
            return cached_out
        if cached_bound is None:
            return None
        req_bound = (early_stop_av, early_stop_moc_cycles, early_stop_final_wave_av)
        if self._is_bound_tighter_or_equal(req_bound, cached_bound):
            return cached_out
        return None

    def _cache_store(
        self,
        key: str,
        outcome: SearchOutcome,
        early_stop_av: Optional[float],
        early_stop_moc_cycles: Optional[int] = None,
        early_stop_final_wave_av: Optional[float] = None,
    ) -> None:
        entry = self._eval_cache.get(key)
        if outcome.early_stopped:
            eff_bound: Tuple[Optional[float], Optional[int], Optional[float]] = (
                float(early_stop_av) if early_stop_av is not None else (
                    float(outcome.final_av) if early_stop_moc_cycles is None else None
                ),
                int(early_stop_moc_cycles) if early_stop_moc_cycles is not None else None,
                float(early_stop_final_wave_av) if early_stop_final_wave_av is not None else None,
            )
            if entry is None:
                self._eval_cache[key] = (outcome, eff_bound)
            elif entry[0].early_stopped and (
                entry[1] is None or self._is_bound_tighter_or_equal(entry[1], eff_bound)
            ):
                self._eval_cache[key] = (outcome, eff_bound)
        else:
            self._eval_cache[key] = (outcome, None)

    def evaluate(
        self,
        plan: RotationPlan,
        *,
        early_stop_av: Optional[float] = None,
        early_stop_moc_cycles: Optional[int] = None,
        early_stop_final_wave_av: Optional[float] = None,
    ) -> SearchOutcome:
        """评估单个 `RotationPlan`，带 `canonical_key()` 记忆化缓存与模式感知 AV/轮次早停。"""
        key = plan.canonical_key()
        cached = self._cache_lookup(
            key,
            early_stop_av,
            early_stop_moc_cycles=early_stop_moc_cycles,
            early_stop_final_wave_av=early_stop_final_wave_av,
        )
        if cached is not None:
            self.cache_hits += 1
            return cached

        self.evaluations += 1
        if self._custom_evaluator is not None:
            outcome = self._custom_evaluator(plan, early_stop_av)
        else:
            self._ensure_assets()
            run_cfg = self.base_config.with_overrides(
                score_only=True,
                early_stop_av=early_stop_av,
                early_stop_moc_cycles=early_stop_moc_cycles,
                early_stop_final_wave_av=early_stop_final_wave_av,
            )
            res = run_battle(
                run_cfg,
                roster=self._roster,
                db=self._db,
                loader=self._loader,
                stage_factory=self._stage_factory,
                controller=PlanController(plan),
            )
            outcome = SearchOutcome.from_result(
                res,
                override_count=plan.override_count(),
                scoring_mode=self.scoring_mode,
            )

        if outcome.early_stopped:
            self.early_stops += 1
        self._cache_store(
            key,
            outcome,
            early_stop_av,
            early_stop_moc_cycles=early_stop_moc_cycles,
            early_stop_final_wave_av=early_stop_final_wave_av,
        )
        return outcome

    def evaluate_batch(
        self,
        plans: Sequence[RotationPlan],
        *,
        early_stop_av: Optional[float] = None,
        early_stop_moc_cycles: Optional[int] = None,
        early_stop_final_wave_av: Optional[float] = None,
        cancel_check: Optional[Callable[[], bool]] = None,
    ) -> List[Tuple[RotationPlan, SearchOutcome]]:
        """批量并行评估一批候选排轴（命中缓存自动去重，Worker 池可用时按波次并行分发）。"""
        if not plans:
            return []

        keys = [p.canonical_key() for p in plans]
        results_by_key: Dict[str, SearchOutcome] = {}
        misses: List[Tuple[str, RotationPlan]] = []
        seen_miss: set[str] = set()

        for p, key in zip(plans, keys):
            if key in results_by_key:
                self.cache_hits += 1
                continue
            cached = self._cache_lookup(
                key,
                early_stop_av,
                early_stop_moc_cycles=early_stop_moc_cycles,
                early_stop_final_wave_av=early_stop_final_wave_av,
            )
            if cached is not None:
                self.cache_hits += 1
                results_by_key[key] = cached
                continue
            if key in seen_miss:
                self.cache_hits += 1
                continue
            seen_miss.add(key)
            misses.append((key, p))

        if len(misses) == 1 or self._active_pool is None:
            for key, p in misses:
                if cancel_check is not None and cancel_check():
                    self._pool_cancel_requested = True
                    break
                results_by_key[key] = self.evaluate(
                    p,
                    early_stop_av=early_stop_av,
                    early_stop_moc_cycles=early_stop_moc_cycles,
                    early_stop_final_wave_av=early_stop_final_wave_av,
                )
        elif misses:
            wave_size = max(self._active_workers * 2, 16)
            for start in range(0, len(misses), wave_size):
                if cancel_check is not None and cancel_check():
                    self._pool_cancel_requested = True
                    break
                chunk = misses[start : start + wave_size]
                fut_map = {
                    self._active_pool.submit(
                        _eval_plan_in_worker,
                        p,
                        early_stop_av,
                        early_stop_moc_cycles,
                        early_stop_final_wave_av,
                        self.scoring_mode,
                    ): key
                    for key, p in chunk
                }
                pending = set(fut_map.keys())
                while pending:
                    if cancel_check is not None and cancel_check():
                        self._pool_cancel_requested = True
                        for rem in pending:
                            rem.cancel()
                        pending.clear()
                        break
                    done, pending = wait(pending, timeout=0.1, return_when=FIRST_COMPLETED)
                    for fut in done:
                        key = fut_map[fut]
                        out = fut.result()
                        self.evaluations += 1
                        if out.early_stopped:
                            self.early_stops += 1
                        self._cache_store(
                            key,
                            out,
                            early_stop_av,
                            early_stop_moc_cycles=early_stop_moc_cycles,
                            early_stop_final_wave_av=early_stop_final_wave_av,
                        )
                        results_by_key[key] = out
                if self._pool_cancel_requested:
                    break

        return [(p, results_by_key[k]) for p, k in zip(plans, keys) if k in results_by_key]

    def _run_full_replay(self, plan: RotationPlan) -> Optional[BattleResult]:
        """运行单次完整时间线回放（`score_only=False`），用于提取终结技/配对翻牌等结构化锚点并同步填充缓存。"""
        if self._custom_evaluator is not None:
            return None
        self._ensure_assets()
        run_cfg = self.base_config.with_overrides(score_only=False, early_stop_av=None)
        res = run_battle(
            run_cfg,
            roster=self._roster,
            db=self._db,
            loader=self._loader,
            stage_factory=self._stage_factory,
            controller=PlanController(plan),
        )
        key = plan.canonical_key()
        if self._cache_lookup(key, None) is None:
            self.evaluations += 1
        out = SearchOutcome.from_result(
            res,
            override_count=plan.override_count(),
            scoring_mode=self.scoring_mode,
        )
        self._cache_store(key, out, None)
        return res

    def _dynamic_stop_bounds(
        self,
        best: Optional[SearchOutcome],
        av_margin: float = 0.05,
    ) -> Tuple[Optional[float], Optional[int], Optional[float]]:
        if best is None or not best.cleared or best.downed_count > 0:
            return None, None, None
        if self.scoring_mode == "moc_cycle":
            return None, int(best.effective_moc_cycles), float(best.effective_final_wave_av) + float(av_margin)
        return float(best.final_av) + float(av_margin), None, None

    def _dynamic_av_bound(self, best: Optional[SearchOutcome], av_margin: float = 0.05) -> Optional[float]:
        return self._dynamic_stop_bounds(best, av_margin=av_margin)[0]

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
                choices = [r for r in _COORDINATE_ROTATIONS if r != mp.rotation]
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

    def _probe_active_dimensions(
        self,
        plan: RotationPlan,
        replay: Optional[BattleResult],
    ) -> Dict[str, Any]:
        """探测未锁定成员、各成员实际行动/大招数、伤害占比与波次数量。"""
        lock = plan.lock
        unlocked_members = [
            m.member for m in plan.members if lock is None or lock.locked_actions(m.member) == 0
        ]
        turns_by_member = dict(replay.action_counts) if replay is not None else {}
        ults_by_member = dict(replay.ult_counts) if replay is not None else {}
        tot_dmg = float(replay.total_damage) if (replay is not None and replay.total_damage > 0.0) else 0.0
        damage_share = {
            m.member: (float(replay.damage_by_owner.get(m.member, 0.0)) / tot_dmg if (replay is not None and tot_dmg > 0.0) else 0.0)
            for m in plan.members
        }
        wave_count = max((int(a.wave) for a in replay.timeline), default=1) if replay is not None else 1
        return {
            "unlocked_members": unlocked_members,
            "turns_by_member": turns_by_member,
            "ults_by_member": ults_by_member,
            "damage_share": damage_share,
            "wave_count": wave_count,
        }

    def _coordinate_descent_single(
        self,
        plan: RotationPlan,
        current_out: SearchOutcome,
        *,
        budget: int,
        replay: Optional[BattleResult] = None,
        cancel_check: Optional[Callable[[], bool]] = None,
    ) -> Tuple[RotationPlan, SearchOutcome, Dict[str, List[Tuple[str, SearchOutcome]]], List[SearchCandidate]]:
        """单维度结构化坐标扫掠：对未锁定成员轮询基础循环、`aim` 与 `ult_order`。"""
        if budget <= 0 or not plan.members:
            return plan, current_out, {}, []

        lock = plan.lock
        rot_buckets: List[List[Tuple[RotationPlan, Optional[Tuple[str, str]]]]] = []
        for m_idx, mp in enumerate(plan.members):
            if lock is not None and lock.locked_actions(mp.member) > 0:
                continue
            bucket: List[Tuple[RotationPlan, Optional[Tuple[str, str]]]] = []
            for rot in _COORDINATE_ROTATIONS:
                if rot != mp.rotation:
                    bucket.append((plan.with_member(m_idx, replace(mp, rotation=rot)), (mp.member, rot)))
            if bucket:
                rot_buckets.append(bucket)

        candidates: List[Tuple[RotationPlan, Optional[Tuple[str, str]]]] = []
        max_len = max((len(b) for b in rot_buckets), default=0)
        for i in range(max_len):
            for b in rot_buckets:
                if i < len(b):
                    candidates.append(b[i])

        # 加入集火目标切换与大招顺序两两对调
        candidates.append((replace(plan, aim="adds" if plan.aim == "boss" else "boss"), None))
        base_order = list(plan.ult_order) if plan.ult_order else [m.member for m in plan.members]
        if len(base_order) >= 2:
            for i in range(len(base_order) - 1):
                swapped = list(base_order)
                swapped[i], swapped[i + 1] = swapped[i + 1], swapped[i]
                candidates.append((replace(plan, ult_order=tuple(swapped)), None))

        seen_keys = {plan.canonical_key()}
        batch_plans: List[RotationPlan] = []
        meta_by_key: Dict[str, Optional[Tuple[str, str]]] = {}
        for cand_p, meta in candidates:
            ck = cand_p.canonical_key()
            if ck in seen_keys:
                continue
            seen_keys.add(ck)
            batch_plans.append(cand_p)
            meta_by_key[ck] = meta
            if len(batch_plans) >= int(budget):
                break

        es_av, es_moc, es_w_av = self._dynamic_stop_bounds(current_out)
        eval_pairs = self.evaluate_batch(
            batch_plans,
            early_stop_av=es_av,
            early_stop_moc_cycles=es_moc,
            early_stop_final_wave_av=es_w_av,
            cancel_check=cancel_check,
        )

        ranked_member_rotations: Dict[str, List[Tuple[str, SearchOutcome]]] = {
            mp.member: ([(mp.rotation, current_out)] if mp.rotation else [])
            for mp in plan.members
            if lock is None or lock.locked_actions(mp.member) == 0
        }
        best_plan, best_out = plan, current_out
        recorded: List[SearchCandidate] = []
        for idx, (cand_p, cand_out) in enumerate(eval_pairs):
            recorded.append(SearchCandidate(plan=cand_p, outcome=cand_out, lane=idx, phase="coordinate"))
            meta = meta_by_key.get(cand_p.canonical_key())
            if meta is not None:
                m_name, rot = meta
                ranked_member_rotations.setdefault(m_name, []).append((rot, cand_out))
            if compare_outcomes(cand_out, best_out, scoring_mode=self.scoring_mode) < 0:
                best_plan, best_out = cand_p, cand_out

        for m_name, items in ranked_member_rotations.items():
            items.sort(key=lambda kv: kv[1].sort_key(scoring_mode=self.scoring_mode))

        return best_plan, best_out, ranked_member_rotations, recorded

    def _search_rotation_pairs(
        self,
        plan: RotationPlan,
        current_out: SearchOutcome,
        *,
        budget: int,
        ranked_member_rotations: Dict[str, List[Tuple[str, SearchOutcome]]],
        global_best: Optional[SearchOutcome] = None,
        cancel_check: Optional[Callable[[], bool]] = None,
    ) -> Tuple[RotationPlan, SearchOutcome, List[SearchCandidate]]:
        """双人联合配点搜寻：按 SP 互补性与单维排名优先组合两名未锁定成员的基础循环。"""
        if budget <= 0 or len(plan.members) < 2:
            return plan, current_out, []

        lock = plan.lock
        unlocked = [
            (idx, mp)
            for idx, mp in enumerate(plan.members)
            if lock is None or lock.locked_actions(mp.member) == 0
        ]
        if len(unlocked) < 2:
            return plan, current_out, []

        top_rots: Dict[str, List[str]] = {}
        for _, mp in unlocked:
            ranked = [r for r, _ in ranked_member_rotations.get(mp.member, ()) if r != mp.rotation]
            for r in _COORDINATE_ROTATIONS:
                if r != mp.rotation and r not in ranked:
                    ranked.append(r)
            top_rots[mp.member] = ranked[:4]

        scored_pairs: List[Tuple[Tuple[int, float, int], int, int, str, str]] = []
        for a_pos in range(len(unlocked)):
            idx_a, mp_a = unlocked[a_pos]
            w_base_a = _ROTATION_SP_WEIGHTS.get(mp_a.rotation or "skill-every-2", 0.0)
            for b_pos in range(a_pos + 1, len(unlocked)):
                idx_b, mp_b = unlocked[b_pos]
                w_base_b = _ROTATION_SP_WEIGHTS.get(mp_b.rotation or "skill-every-2", 0.0)
                for rank_a, rot_a in enumerate(top_rots[mp_a.member]):
                    d_a = _ROTATION_SP_WEIGHTS.get(rot_a, 0.0) - w_base_a
                    for rank_b, rot_b in enumerate(top_rots[mp_b.member]):
                        d_b = _ROTATION_SP_WEIGHTS.get(rot_b, 0.0) - w_base_b
                        is_complementary = 0 if (d_a * d_b < -1e-6) else 1
                        prio = (is_complementary, round(abs(d_a + d_b), 4), rank_a + rank_b)
                        scored_pairs.append((prio, idx_a, idx_b, rot_a, rot_b))

        scored_pairs.sort(key=lambda item: item[0])
        seen_keys = {plan.canonical_key()}
        batch_plans: List[RotationPlan] = []
        for _, idx_a, idx_b, rot_a, rot_b in scored_pairs:
            p1 = plan.with_member(idx_a, replace(plan.members[idx_a], rotation=rot_a))
            p2 = p1.with_member(idx_b, replace(p1.members[idx_b], rotation=rot_b))
            ck = p2.canonical_key()
            if ck in seen_keys:
                continue
            seen_keys.add(ck)
            batch_plans.append(p2)
            if len(batch_plans) >= int(budget):
                break

        ref_best = (
            global_best
            if (global_best is not None and compare_outcomes(global_best, current_out, scoring_mode=self.scoring_mode) < 0)
            else current_out
        )
        es_av, es_moc, es_w_av = self._dynamic_stop_bounds(ref_best)
        eval_pairs = self.evaluate_batch(
            batch_plans,
            early_stop_av=es_av,
            early_stop_moc_cycles=es_moc,
            early_stop_final_wave_av=es_w_av,
            cancel_check=cancel_check,
        )
        best_plan, best_out = plan, current_out
        recorded: List[SearchCandidate] = []
        for idx, (cand_p, cand_out) in enumerate(eval_pairs):
            recorded.append(SearchCandidate(plan=cand_p, outcome=cand_out, lane=idx, phase="pairs"))
            if compare_outcomes(cand_out, best_out, scoring_mode=self.scoring_mode) < 0:
                best_plan, best_out = cand_p, cand_out
        return best_plan, best_out, recorded

    def _extract_pacing_candidates(
        self,
        plan: RotationPlan,
        replay: Optional[BattleResult],
        *,
        max_ult_idx: int,
    ) -> List[RotationPlan]:
        """基于时间线事件构造大招延大锚点候选（留第2波、对齐队友回合前后、Boss 动作后、混沌联合留大齐射与取消现有延大）。"""
        if not plan.members or max_ult_idx < 1:
            return []
        lock = plan.lock
        wave_count = max((int(a.wave) for a in replay.timeline), default=1) if replay is not None else 2

        ult_av_map: Dict[Tuple[str, int], Tuple[float, int]] = {}
        ally_turns: List[Tuple[str, int, float]] = []
        wave1_end_av = 0.0
        if replay is not None:
            member_names = {m.member for m in plan.members}
            turn_cnt: Dict[str, int] = {}
            ult_cnt: Dict[str, int] = {}
            for rec in replay.timeline:
                if int(rec.wave) == 1:
                    wave1_end_av = max(wave1_end_av, float(rec.av))
                if rec.is_enemy or rec.actor_name not in member_names:
                    continue
                atype = str(rec.action_type or "")
                low = atype.lower()
                if atype.startswith("Ultimate"):
                    u_i = ult_cnt.get(rec.actor_name, 0) + 1
                    ult_cnt[rec.actor_name] = u_i
                    ult_av_map[(rec.actor_name, u_i)] = (float(rec.av), int(rec.wave))
                elif atype in ("BasicAttack", "Skill", "Basic", "BPSkill") and (
                    "followup" not in low
                    and "insert" not in low
                    and "servant" not in low
                    and "counter" not in low
                ):
                    t_i = turn_cnt.get(rec.actor_name, 0) + 1
                    turn_cnt[rec.actor_name] = t_i
                    ally_turns.append((rec.actor_name, t_i, float(rec.av)))

        # 混沌回忆双波次：合成「波尾多成员联合留大到 Wave 2 齐射」候选
        joint_wave_hold_cands: List[RotationPlan] = []
        if self.scoring_mode == "moc_cycle" and replay is not None and wave_count >= 2:
            dmg_by_owner = getattr(replay, "damage_by_owner", {}) or {}
            late_threshold = max(30.0, wave1_end_av - 70.0) if wave1_end_av > 0.0 else 0.0
            late_w1_ults: List[Tuple[int, str, int, float]] = []
            fallback_w1_ults: List[Tuple[int, str, int, float]] = []
            for m_idx, mp in enumerate(plan.members):
                start_u = (lock.locked_ults(mp.member) if lock is not None else 0) + 1
                w1_casts = [
                    (u_i, u_av)
                    for (actor_name, u_i), (u_av, u_w) in ult_av_map.items()
                    if actor_name == mp.member and u_w == 1 and start_u <= u_i <= int(max_ult_idx)
                ]
                if not w1_casts:
                    continue
                last_u_i, last_u_av = max(w1_casts, key=lambda kv: (kv[1], kv[0]))
                fallback_w1_ults.append((m_idx, mp.member, last_u_i, last_u_av))
                if last_u_av >= late_threshold:
                    late_w1_ults.append((m_idx, mp.member, last_u_i, last_u_av))

            hold_pool = late_w1_ults if len(late_w1_ults) >= 2 else fallback_w1_ults
            hold_pool_sorted = sorted(
                hold_pool,
                key=lambda item: (-float(dmg_by_owner.get(item[1], 0.0)), -item[3], item[0]),
            )
            if len(hold_pool_sorted) >= 2:
                # 1) 全员一起留第 2 波开局
                all_hold = plan
                for m_idx, _, u_i, _ in hold_pool_sorted:
                    cur_mp = all_hold.members[m_idx]
                    new_d = dict(cur_mp.ult_delays)
                    new_d[u_i] = UltAnchor(window=UltWindow.WAVE_START.value, wave=2)
                    all_hold = all_hold.with_member(m_idx, replace(cur_mp, ult_delays=new_d))
                joint_wave_hold_cands.append(all_hold)

                # 2) 前两名成对留第 2 波开局 + 主C等辅助波2先开大后接大
                for a_pos in range(len(hold_pool_sorted)):
                    for b_pos in range(a_pos + 1, len(hold_pool_sorted)):
                        m_a, name_a, u_a, _ = hold_pool_sorted[a_pos]
                        m_b, name_b, u_b, _ = hold_pool_sorted[b_pos]
                        p_pair = plan
                        mp_a = p_pair.members[m_a]
                        d_a = dict(mp_a.ult_delays)
                        d_a[u_a] = UltAnchor(window=UltWindow.WAVE_START.value, wave=2)
                        p_pair = p_pair.with_member(m_a, replace(mp_a, ult_delays=d_a))
                        mp_b = p_pair.members[m_b]
                        d_b = dict(mp_b.ult_delays)
                        d_b[u_b] = UltAnchor(window=UltWindow.WAVE_START.value, wave=2)
                        p_pair = p_pair.with_member(m_b, replace(mp_b, ult_delays=d_b))
                        joint_wave_hold_cands.append(p_pair)

                        # 主C等辅助 Wave 2 先开大后再接大（A 为伤害较高者）
                        p_combo = plan
                        mp_b2 = p_combo.members[m_b]
                        db2 = dict(mp_b2.ult_delays)
                        db2[u_b] = UltAnchor(window=UltWindow.WAVE_START.value, wave=2)
                        p_combo = p_combo.with_member(m_b, replace(mp_b2, ult_delays=db2))
                        mp_a2 = p_combo.members[m_a]
                        da2 = dict(mp_a2.ult_delays)
                        da2[u_a] = UltAnchor(window=UltWindow.AFTER_ULTIMATE.value, actor=name_b, wave=2)
                        p_combo = p_combo.with_member(m_a, replace(mp_a2, ult_delays=da2))
                        joint_wave_hold_cands.append(p_combo)

        buckets: List[List[RotationPlan]] = []
        for m_idx, mp in enumerate(plan.members):
            obs_u = replay.ult_counts.get(mp.member, max_ult_idx) if replay is not None else max_ult_idx
            cap_u = min(max(1, int(obs_u)), int(max_ult_idx))
            start_u = (lock.locked_ults(mp.member) if lock is not None else 0) + 1
            if start_u > cap_u:
                continue
            other_members = [m.member for m in plan.members if m.member != mp.member]
            m_cands: List[RotationPlan] = []
            for ult_idx in range(start_u, cap_u + 1):
                if ult_idx in mp.ult_delays:
                    cleared_d = dict(mp.ult_delays)
                    cleared_d.pop(ult_idx, None)
                    m_cands.append(plan.with_member(m_idx, replace(mp, ult_delays=cleared_d)))

                anchors: List[UltAnchor] = []
                if wave_count >= 2:
                    anchors.append(UltAnchor(window=UltWindow.WAVE_START.value, wave=2))
                    anchors.append(UltAnchor(window=UltWindow.AFTER_ACTION.value, wave=2))

                u_info = ult_av_map.get((mp.member, ult_idx))
                u_av = u_info[0] if u_info is not None else None
                if replay is not None and u_av is not None and ally_turns:
                    nearby = [
                        (a_name, t_i)
                        for a_name, t_i, a_av in ally_turns
                        if a_name != mp.member and -5.0 <= (a_av - u_av) <= 120.0
                    ][:2]
                    for a_name, t_i in nearby:
                        anchors.append(UltAnchor(window=UltWindow.TURN_BEGIN.value, actor=a_name, action=t_i))
                        anchors.append(UltAnchor(window=UltWindow.AFTER_ACTION.value, actor=a_name, action=t_i))
                elif other_members:
                    anchors.append(
                        UltAnchor(window=UltWindow.AFTER_ACTION.value, actor=other_members[0], action=max(1, ult_idx))
                    )

                # Boss 锚点必须显式保持 action=None（敌方不累计数人回合计数）
                anchors.append(UltAnchor(window=UltWindow.AFTER_ACTION.value, actor="boss", action=None))

                for anch in anchors:
                    new_d = dict(mp.ult_delays)
                    new_d[ult_idx] = anch
                    m_cands.append(plan.with_member(m_idx, replace(mp, ult_delays=new_d)))
            if m_cands:
                buckets.append(m_cands)

        out: List[RotationPlan] = []
        seen = {plan.canonical_key()}
        for jcand in joint_wave_hold_cands:
            ck = jcand.canonical_key()
            if ck not in seen:
                seen.add(ck)
                out.append(jcand)
        max_len = max((len(b) for b in buckets), default=0)
        for i in range(max_len):
            for b in buckets:
                if i < len(b):
                    cand = b[i]
                    ck = cand.canonical_key()
                    if ck not in seen:
                        seen.add(ck)
                        out.append(cand)
        return out

    def _extract_paired_action_flips(
        self,
        plan: RotationPlan,
        replay: Optional[BattleResult],
        *,
        max_action_idx: int,
        max_pairs: int = 16,
    ) -> List[RotationPlan]:
        """提取 SP 守恒的成对换点候选（A 第 tA 动 E->A 且 B 第 tB 动 A->E；混沌模式兼顾跨波前攒后发）。"""
        if max_pairs <= 0 or len(plan.members) < 2 or max_action_idx < 1:
            return []
        lock = plan.lock
        member_idx_map = {mp.member: idx for idx, mp in enumerate(plan.members)}
        skill_turns: List[Tuple[str, int, float, int]] = []
        basic_turns: List[Tuple[str, int, float, int]] = []

        if replay is not None and replay.timeline:
            turn_cnt: Dict[str, int] = {}
            for rec in replay.timeline:
                if rec.is_enemy or rec.actor_name not in member_idx_map:
                    continue
                atype = str(rec.action_type or "")
                low = atype.lower()
                if atype not in ("BasicAttack", "Skill", "Basic", "BPSkill") or (
                    "followup" in low
                    or "insert" in low
                    or "servant" in low
                    or "counter" in low
                ):
                    continue
                t_i = turn_cnt.get(rec.actor_name, 0) + 1
                turn_cnt[rec.actor_name] = t_i
                if t_i > max_action_idx or _is_action_locked(lock, rec.actor_name, t_i):
                    continue
                if atype in ("Skill", "BPSkill"):
                    skill_turns.append((rec.actor_name, t_i, float(rec.av), int(rec.wave)))
                else:
                    basic_turns.append((rec.actor_name, t_i, float(rec.av), int(rec.wave)))
        else:
            for mp in plan.members:
                cycle = rotation_to_cycle(mp.rotation, fallback="EAA")
                start_t = (lock.locked_actions(mp.member) if lock is not None else 0) + 1
                for t_i in range(start_t, max_action_idx + 1):
                    tok = mp.actions.get(t_i)
                    if tok is None:
                        tok = "skill" if cycle[(t_i - 1) % len(cycle)] == "E" else "basic"
                    if tok == "skill":
                        skill_turns.append((mp.member, t_i, float(t_i) * 100.0, 1))
                    else:
                        basic_turns.append((mp.member, t_i, float(t_i) * 100.0, 1))

        def _make_pair_plan(m_a: str, t_a: int, m_b: str, t_b: int) -> Optional[RotationPlan]:
            if m_a == m_b and t_a == t_b:
                return None
            idx_a = member_idx_map[m_a]
            idx_b = member_idx_map[m_b]
            if idx_a == idx_b:
                mp_same = plan.members[idx_a]
                acts_same = dict(mp_same.actions)
                acts_same[t_a] = "basic"
                acts_same[t_b] = "skill"
                return plan.with_member(idx_a, replace(mp_same, actions=acts_same))
            mp_a = plan.members[idx_a]
            mp_b = plan.members[idx_b]
            acts_a = dict(mp_a.actions)
            acts_a[t_a] = "basic"
            acts_b = dict(mp_b.actions)
            acts_b[t_b] = "skill"
            p1 = plan.with_member(idx_a, replace(mp_a, actions=acts_a))
            return p1.with_member(idx_b, replace(mp_b, actions=acts_b))

        sync_pairs: List[Tuple[Tuple[float, int, int, int], str, int, str, int]] = []
        for m_a, t_a, av_a, _ in skill_turns:
            for m_b, t_b, av_b, _ in basic_turns:
                if m_a == m_b:
                    continue
                sync_pairs.append(((abs(av_a - av_b), abs(t_a - t_b), t_a, t_b), m_a, t_a, m_b, t_b))
        sync_pairs.sort(key=lambda item: item[0])

        cross_wave_pairs: List[Tuple[Tuple[float, float, int, int], str, int, str, int]] = []
        if self.scoring_mode == "moc_cycle" and replay is not None:
            w1_skills = [x for x in skill_turns if x[3] == 1]
            w2_basics = [x for x in basic_turns if x[3] >= 2]
            for m_a, t_a, av_a, _ in w1_skills:
                for m_b, t_b, av_b, _ in w2_basics:
                    if m_a == m_b and t_a == t_b:
                        continue
                    cross_wave_pairs.append(((-av_a, av_b, t_a, t_b), m_a, t_a, m_b, t_b))
            cross_wave_pairs.sort(key=lambda item: item[0])

        seen = {plan.canonical_key()}
        out: List[RotationPlan] = []
        if cross_wave_pairs:
            s_idx = 0
            c_idx = 0
            while len(out) < int(max_pairs) and (s_idx < len(sync_pairs) or c_idx < len(cross_wave_pairs)):
                if c_idx < len(cross_wave_pairs):
                    _, m_a, t_a, m_b, t_b = cross_wave_pairs[c_idx]
                    c_idx += 1
                    cand = _make_pair_plan(m_a, t_a, m_b, t_b)
                    if cand is not None:
                        ck = cand.canonical_key()
                        if ck not in seen:
                            seen.add(ck)
                            out.append(cand)
                            if len(out) >= int(max_pairs):
                                break
                if s_idx < len(sync_pairs):
                    _, m_a, t_a, m_b, t_b = sync_pairs[s_idx]
                    s_idx += 1
                    cand = _make_pair_plan(m_a, t_a, m_b, t_b)
                    if cand is not None:
                        ck = cand.canonical_key()
                        if ck not in seen:
                            seen.add(ck)
                            out.append(cand)
                            if len(out) >= int(max_pairs):
                                break
            return out

        for _, m_a, t_a, m_b, t_b in sync_pairs:
            cand = _make_pair_plan(m_a, t_a, m_b, t_b)
            if cand is None:
                continue
            ck = cand.canonical_key()
            if ck not in seen:
                seen.add(ck)
                out.append(cand)
                if len(out) >= int(max_pairs):
                    return out
        return out

    def _explore_lanes_parallel(
        self,
        start_seeds: Sequence[Tuple[RotationPlan, SearchOutcome]],
        *,
        n_lanes: int,
        budget_per_lane: int,
        base_seed: int,
        max_action_idx: int,
        max_ult_idx: int,
        global_best: SearchOutcome,
        cancel_check: Optional[Callable[[], bool]] = None,
        round_callback: Optional[Callable[[int, int, SearchOutcome], None]] = None,
    ) -> Tuple[List[SearchCandidate], int]:
        """多路同步并行随机扰动探索：每一轮跨全部路并行提交 `evaluate_batch` 并实时收紧全局 AV 早停上界。"""
        n_lanes = max(1, int(n_lanes))
        rounds = max(0, int(budget_per_lane))
        rngs = [random.Random(int(base_seed) + i * 7919) for i in range(n_lanes)]
        seed_pool = list(start_seeds) if start_seeds else [(self.base_plan, global_best)]
        cur_plans = [seed_pool[i % len(seed_pool)][0] for i in range(n_lanes)]
        cur_outs = [seed_pool[i % len(seed_pool)][1] for i in range(n_lanes)]
        best_plans = list(cur_plans)
        best_outs = list(cur_outs)
        g_best = global_best

        for r_idx in range(rounds):
            if cancel_check is not None and cancel_check():
                break
            wave_cands: List[Tuple[int, RotationPlan]] = []
            for l_idx in range(n_lanes):
                anchor = best_plans[l_idx] if rngs[l_idx].random() < 0.7 else cur_plans[l_idx]
                cand = None
                for _attempt in range(3):
                    trial = self._mutate_plan(
                        anchor,
                        rngs[l_idx],
                        max_action_idx=max_action_idx,
                        max_ult_idx=max_ult_idx,
                    )
                    if trial.canonical_key() != anchor.canonical_key():
                        cand = trial
                        break
                if cand is not None:
                    wave_cands.append((l_idx, cand))

            if wave_cands:
                es_av, es_moc, es_w_av = self._dynamic_stop_bounds(g_best)
                eval_res = self.evaluate_batch(
                    [c for _, c in wave_cands],
                    early_stop_av=es_av,
                    early_stop_moc_cycles=es_moc,
                    early_stop_final_wave_av=es_w_av,
                    cancel_check=cancel_check,
                )
                for (l_idx, _), (cand_p, cand_out) in zip(wave_cands, eval_res):
                    if compare_outcomes(cand_out, best_outs[l_idx], scoring_mode=self.scoring_mode) < 0:
                        best_plans[l_idx], best_outs[l_idx] = cand_p, cand_out
                        cur_plans[l_idx], cur_outs[l_idx] = cand_p, cand_out
                    elif compare_outcomes(cand_out, cur_outs[l_idx], scoring_mode=self.scoring_mode) <= 0 or rngs[l_idx].random() < 0.15:
                        cur_plans[l_idx], cur_outs[l_idx] = cand_p, cand_out
                    if compare_outcomes(cand_out, g_best, scoring_mode=self.scoring_mode) < 0:
                        g_best = cand_out

            if round_callback is not None:
                round_callback(r_idx + 1, rounds, g_best)

        winners = [
            SearchCandidate(plan=best_plans[i], outcome=best_outs[i], lane=i, phase="explore")
            for i in range(n_lanes)
        ]
        return winners, n_lanes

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
        cancel_check: Optional[Callable[[], bool]] = None,
    ) -> Tuple[RotationPlan, SearchOutcome]:
        lane_rng = random.Random(int(seed) + int(lane_idx) * 7919)
        cur_plan = start_plan
        cur_out = start_outcome
        best_plan = start_plan
        best_out = start_outcome

        for _ in range(max(0, int(budget))):
            if cancel_check is not None and cancel_check():
                break
            anchor_plan = best_plan if lane_rng.random() < 0.7 else cur_plan
            cand_plan = self._mutate_plan(
                anchor_plan,
                lane_rng,
                max_action_idx=max_action_idx,
                max_ult_idx=max_ult_idx,
            )
            if cand_plan.canonical_key() == anchor_plan.canonical_key():
                continue
            ref_best = (
                best_out
                if (global_best is None or compare_outcomes(best_out, global_best, scoring_mode=self.scoring_mode) < 0)
                else global_best
            )
            es_av, es_moc, es_w_av = self._dynamic_stop_bounds(ref_best)
            cand_out = self.evaluate(
                cand_plan,
                early_stop_av=es_av,
                early_stop_moc_cycles=es_moc,
                early_stop_final_wave_av=es_w_av,
            )
            if compare_outcomes(cand_out, best_out, scoring_mode=self.scoring_mode) < 0:
                best_plan, best_out = cand_plan, cand_out
                cur_plan, cur_out = cand_plan, cand_out
            elif compare_outcomes(cand_out, cur_out, scoring_mode=self.scoring_mode) <= 0 or lane_rng.random() < 0.15:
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
        replay: Optional[BattleResult] = None,
        cancel_check: Optional[Callable[[], bool]] = None,
    ) -> Tuple[RotationPlan, SearchOutcome]:
        """对单个候选轴做局部坐标下降精炼（单动翻转、成对换点、循环切换、延大窗口微调，支持并行波次）。"""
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
                    for rot in _COORDINATE_ROTATIONS:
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

            paired_flips = (
                self._extract_paired_action_flips(best_plan, replay, max_action_idx=max_action_idx, max_pairs=12)
                if max_evals >= 10
                else []
            )

            neighbors = aim_neighbors + _interleave(
                [_interleave(act_by_m), _interleave(rot_by_m), paired_flips, _interleave(ult_by_m)]
            )

            seen_keys = {best_plan.canonical_key()}
            unique_neighbors: List[RotationPlan] = []
            for cand in neighbors:
                ck = cand.canonical_key()
                if ck in seen_keys:
                    continue
                seen_keys.add(ck)
                unique_neighbors.append(cand)

            if self._active_pool is not None and len(unique_neighbors) > 1:
                wave_sz = max(self._active_workers, 4)
                pos = 0
                while pos < len(unique_neighbors) and eval_used < max_evals:
                    if cancel_check is not None and cancel_check():
                        break
                    take = min(wave_sz, max_evals - eval_used, len(unique_neighbors) - pos)
                    chunk = unique_neighbors[pos : pos + take]
                    pos += take
                    eval_used += len(chunk)
                    es_av, es_moc, es_w_av = self._dynamic_stop_bounds(best_out)
                    res_pairs = self.evaluate_batch(
                        chunk,
                        early_stop_av=es_av,
                        early_stop_moc_cycles=es_moc,
                        early_stop_final_wave_av=es_w_av,
                        cancel_check=cancel_check,
                    )
                    wave_winner: Optional[Tuple[RotationPlan, SearchOutcome]] = None
                    for cand_p, cand_out in res_pairs:
                        if compare_outcomes(cand_out, best_out, scoring_mode=self.scoring_mode) < 0:
                            if wave_winner is None or compare_outcomes(cand_out, wave_winner[1], scoring_mode=self.scoring_mode) < 0:
                                wave_winner = (cand_p, cand_out)
                    if wave_winner is not None:
                        best_plan, best_out = wave_winner
                        improved = True
                        break
            else:
                for cand in unique_neighbors:
                    if eval_used >= max_evals or (cancel_check is not None and cancel_check()):
                        break
                    eval_used += 1
                    es_av, es_moc, es_w_av = self._dynamic_stop_bounds(best_out)
                    cand_out = self.evaluate(
                        cand,
                        early_stop_av=es_av,
                        early_stop_moc_cycles=es_moc,
                        early_stop_final_wave_av=es_w_av,
                    )
                    if compare_outcomes(cand_out, best_out, scoring_mode=self.scoring_mode) < 0:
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
        """贪心极简裁剪：以初始目标结果为锚点移除非锁定覆写（多进程时并行预筛+批量组合裁剪）。"""
        cur_plan = plan
        anchor_out = target_outcome if target_outcome is not None else self.evaluate(plan)
        cur_out = anchor_out
        lock = plan.lock
        reasons: List[BasicReason] = []

        if self._active_pool is not None:
            # 并行预筛每条可裁剪覆写的单删效果，若无严格改善且可全删组合不退化则一步到位完成裁剪
            drop_specs: List[Tuple[str, str, str, str, Optional[int], Any, RotationPlan]] = []
            if cur_plan.aim != "boss":
                drop_specs.append(("全队", "aim", "aim", cur_plan.aim, None, "boss", replace(cur_plan, aim="boss")))
            if cur_plan.ult_order is not None:
                drop_specs.append(
                    ("全队", "ult_order", "ult_order", ",".join(cur_plan.ult_order), None, None, replace(cur_plan, ult_order=None))
                )
            for m_idx, mp in enumerate(cur_plan.members):
                for act_idx in sorted(list(mp.actions.keys()), reverse=True):
                    if _is_action_locked(lock, mp.member, act_idx):
                        continue
                    na = dict(mp.actions)
                    val = na.pop(act_idx)
                    drop_specs.append(
                        (mp.member, "action", f"action#{act_idx}", val, m_idx, ("action", act_idx), cur_plan.with_member(m_idx, replace(mp, actions=na)))
                    )
                for act_idx in sorted(list(mp.targets.keys()), reverse=True):
                    if _is_action_locked(lock, mp.member, act_idx):
                        continue
                    nt = dict(mp.targets)
                    val = nt.pop(act_idx)
                    drop_specs.append(
                        (mp.member, "target", f"target#{act_idx}", val, m_idx, ("target", act_idx), cur_plan.with_member(m_idx, replace(mp, targets=nt)))
                    )
                for ult_idx in sorted(list(mp.ult_targets.keys()), reverse=True):
                    if _is_ult_locked(lock, mp.member, ult_idx):
                        continue
                    nut = dict(mp.ult_targets)
                    val = nut.pop(ult_idx)
                    drop_specs.append(
                        (mp.member, "ult_target", f"ult_target#{ult_idx}", val, m_idx, ("ult_target", ult_idx), cur_plan.with_member(m_idx, replace(mp, ult_targets=nut)))
                    )
                for ult_idx in sorted(list(mp.ult_delays.keys()), reverse=True):
                    if _is_ult_locked(lock, mp.member, ult_idx):
                        continue
                    nud = dict(mp.ult_delays)
                    anch = nud.pop(ult_idx)
                    val_str = "hold_never" if anch.hold_never else anch.window
                    drop_specs.append(
                        (mp.member, "ult_delay", f"ult_delay#{ult_idx}", val_str, m_idx, ("ult_delay", ult_idx), cur_plan.with_member(m_idx, replace(mp, ult_delays=nud)))
                    )
                if mp.rotation is not None and (lock is None or lock.locked_actions(mp.member) == 0):
                    base_mp = self.base_plan.get_member(mp.member)
                    fallback_rot = base_mp.rotation if base_mp is not None else None
                    if mp.rotation != fallback_rot:
                        drop_specs.append(
                            (mp.member, "rotation", "rotation", mp.rotation, m_idx, ("rotation", fallback_rot), cur_plan.with_member(m_idx, replace(mp, rotation=fallback_rot)))
                        )

            if len(drop_specs) >= 2:
                screened = self.evaluate_batch([item[6] for item in drop_specs])
                if len(screened) == len(drop_specs):
                    strict_improved = any(
                        compare_outcomes(cand_out, anchor_out, av_epsilon=0.0, scoring_mode=self.scoring_mode) < 0
                        for _, cand_out in screened
                    )
                    if not strict_improved:
                        droppable_items: List[Tuple[str, str, str, str, Optional[int], Any, RotationPlan]] = []
                        fast_reasons: List[BasicReason] = []
                        single_ok_out: Optional[SearchOutcome] = None
                        for spec_item, (_, cand_out) in zip(drop_specs, screened):
                            if compare_outcomes(cand_out, anchor_out, av_epsilon=av_tolerance, scoring_mode=self.scoring_mode) <= 0:
                                droppable_items.append(spec_item)
                                single_ok_out = cand_out
                            else:
                                fast_reasons.append(
                                    BasicReason(
                                        member=spec_item[0],
                                        category=spec_item[1],
                                        key=spec_item[2],
                                        value=spec_item[3],
                                        reason=_explain_regression(anchor_out, cand_out, scoring_mode=self.scoring_mode),
                                    )
                                )
                        if not droppable_items:
                            return cur_plan, cur_out, tuple(fast_reasons)
                        if len(droppable_items) == 1:
                            return droppable_items[0][6], single_ok_out or cur_out, tuple(fast_reasons)
                        combined = cur_plan
                        for spec_item in droppable_items:
                            cat, m_idx_opt, payload = spec_item[1], spec_item[4], spec_item[5]
                            if m_idx_opt is None:
                                if cat == "aim":
                                    combined = replace(combined, aim="boss")
                                elif cat == "ult_order":
                                    combined = replace(combined, ult_order=None)
                            else:
                                cur_mp = combined.members[m_idx_opt]
                                op_kind, op_arg = payload
                                if op_kind == "action":
                                    d = dict(cur_mp.actions)
                                    d.pop(op_arg, None)
                                    combined = combined.with_member(m_idx_opt, replace(cur_mp, actions=d))
                                elif op_kind == "target":
                                    d = dict(cur_mp.targets)
                                    d.pop(op_arg, None)
                                    combined = combined.with_member(m_idx_opt, replace(cur_mp, targets=d))
                                elif op_kind == "ult_target":
                                    d = dict(cur_mp.ult_targets)
                                    d.pop(op_arg, None)
                                    combined = combined.with_member(m_idx_opt, replace(cur_mp, ult_targets=d))
                                elif op_kind == "ult_delay":
                                    d = dict(cur_mp.ult_delays)
                                    d.pop(op_arg, None)
                                    combined = combined.with_member(m_idx_opt, replace(cur_mp, ult_delays=d))
                                elif op_kind == "rotation":
                                    combined = combined.with_member(m_idx_opt, replace(cur_mp, rotation=op_arg))
                        comb_out = self.evaluate(combined)
                        if compare_outcomes(comb_out, anchor_out, av_epsilon=av_tolerance, scoring_mode=self.scoring_mode) <= 0:
                            return combined, comb_out, tuple(fast_reasons)

        def _try_drop(cand: RotationPlan) -> Tuple[bool, SearchOutcome]:
            nonlocal cur_plan, cur_out, anchor_out
            cand_out = self.evaluate(cand)
            if compare_outcomes(cand_out, anchor_out, av_epsilon=av_tolerance, scoring_mode=self.scoring_mode) <= 0:
                cur_plan, cur_out = cand, cand_out
                if compare_outcomes(cand_out, anchor_out, av_epsilon=0.0, scoring_mode=self.scoring_mode) < 0:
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
                        reason=_explain_regression(anchor_out, cand_out, scoring_mode=self.scoring_mode),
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
                        reason=_explain_regression(anchor_out, cand_out, scoring_mode=self.scoring_mode),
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
                            reason=_explain_regression(anchor_out, cand_out, scoring_mode=self.scoring_mode),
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
                            reason=_explain_regression(anchor_out, cand_out, scoring_mode=self.scoring_mode),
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
                            reason=_explain_regression(anchor_out, cand_out, scoring_mode=self.scoring_mode),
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
                            reason=_explain_regression(anchor_out, cand_out, scoring_mode=self.scoring_mode),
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
                                reason=_explain_regression(anchor_out, cand_out, scoring_mode=self.scoring_mode),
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
        extra_seed_plans: Sequence[RotationPlan] = (),
        progress_callback: Optional[Callable[[Dict[str, Any]], None]] = None,
        cancel_check: Optional[Callable[[], bool]] = None,
        workers: int = 1,
        single_budget: Optional[int] = None,
        pair_budget: Optional[int] = None,
        pacing_budget: Optional[int] = None,
    ) -> RotationSearchResult:
        """执行「基线回放 -> 外部种子 -> 单维坐标 -> 双人配点 -> 延大锚点 -> 多路探索 -> 局部精炼 -> 极简裁剪」全流程。"""
        t0 = time.perf_counter()
        eff_single = (
            int(single_budget)
            if single_budget is not None
            else (0 if int(refine_budget) <= 4 else min(24, max(8, int(refine_budget))))
        )
        eff_pair = (
            int(pair_budget)
            if pair_budget is not None
            else (0 if int(refine_budget) <= 4 else min(32, max(12, int(refine_budget))))
        )
        eff_pacing = (
            int(pacing_budget)
            if pacing_budget is not None
            else (0 if int(refine_budget) <= 4 else min(20, max(8, int(refine_budget) // 2)))
        )

        def _cancelled() -> bool:
            if cancel_check is not None and cancel_check():
                self._pool_cancel_requested = True
                return True
            return False

        with self._worker_pool(workers) as workers_used:
            if self._custom_evaluator is None:
                self._ensure_assets()

            def _emit(phase: str, progress: float, message: str, best_out: SearchOutcome) -> None:
                if progress_callback is None:
                    return
                progress_callback(
                    {
                        "phase": phase,
                        "progress": round(float(progress), 4),
                        "message": message,
                        "challenge_mode": self.challenge_mode,
                        "scoring_mode": self.scoring_mode,
                        "evaluations": self.evaluations,
                        "cache_hits": self.cache_hits,
                        "early_stops": self.early_stops,
                        "workers_used": workers_used,
                        "elapsed_s": round(time.perf_counter() - t0, 2),
                        "best": {
                            "cleared": best_out.cleared,
                            "final_cycle": best_out.final_cycle,
                            "final_av": round(best_out.final_av, 2),
                            "final_wave_av": round(best_out.effective_final_wave_av, 2),
                            "moc_cycles": int(best_out.effective_moc_cycles),
                            "remaining_hp_share": round(float(best_out.remaining_hp_share), 4),
                            "total_damage": round(best_out.total_damage, 2),
                            "downed_count": best_out.downed_count,
                            "override_count": best_out.override_count,
                        },
                    }
                )

            base_seed = int(self.base_config.seed if seed is None else seed)
            baseline_replay: Optional[BattleResult] = None
            if self._custom_evaluator is None and (eff_single > 0 or eff_pair > 0 or eff_pacing > 0):
                baseline_replay = self._run_full_replay(self.base_plan)
            if baseline_replay is not None:
                baseline_out = SearchOutcome.from_result(
                    baseline_replay,
                    override_count=self.base_plan.override_count(),
                    scoring_mode=self.scoring_mode,
                )
            else:
                baseline_out = self.evaluate(self.base_plan)

            self._probe_active_dimensions(self.base_plan, baseline_replay)
            best_replay: Optional[BattleResult] = baseline_replay
            global_best_plan = self.base_plan
            global_best_out = baseline_out
            _emit(
                "baseline",
                0.06,
                f"基线评估完成 ({challenge_mode_label(self.challenge_mode)}·{scoring_mode_label(self.scoring_mode)}): {baseline_out.final_cycle}T / {baseline_out.final_av:.2f} AV",
                global_best_out,
            )

            lane_winners: List[SearchCandidate] = [
                SearchCandidate(plan=self.base_plan, outcome=baseline_out, lane=0, phase="baseline")
            ]

            seed_list = list(extra_seed_plans or ())
            if seed_list and not _cancelled():
                es_av, es_moc, es_w_av = self._dynamic_stop_bounds(global_best_out)
                seed_evals = self.evaluate_batch(
                    seed_list,
                    early_stop_av=es_av,
                    early_stop_moc_cycles=es_moc,
                    early_stop_final_wave_av=es_w_av,
                    cancel_check=_cancelled,
                )
                for s_idx, (seed_plan, s_out) in enumerate(seed_evals):
                    lane_winners.append(SearchCandidate(plan=seed_plan, outcome=s_out, lane=s_idx, phase="seed"))
                    if compare_outcomes(s_out, global_best_out, scoring_mode=self.scoring_mode) < 0:
                        global_best_plan, global_best_out = seed_plan, s_out
                _emit(
                    "seed",
                    0.12,
                    f"已并行验证 {len(seed_evals)}/{len(seed_list)} 套外部候选方案",
                    global_best_out,
                )

            ranked_member_rotations: Dict[str, List[Tuple[str, SearchOutcome]]] = {}
            if eff_single > 0 and not _cancelled():
                c_plan, c_out, ranked_member_rotations, c_cands = self._coordinate_descent_single(
                    global_best_plan,
                    global_best_out,
                    budget=eff_single,
                    replay=best_replay,
                    cancel_check=_cancelled,
                )
                lane_winners.extend(c_cands)
                if compare_outcomes(c_out, global_best_out, scoring_mode=self.scoring_mode) < 0:
                    global_best_plan, global_best_out = c_plan, c_out
                _emit(
                    "coordinate",
                    0.24,
                    f"单维循环坐标扫掠完成（评测 {len(c_cands)} 组）",
                    global_best_out,
                )

            if eff_pair > 0 and not _cancelled():
                p_plan, p_out, p_cands = self._search_rotation_pairs(
                    global_best_plan,
                    global_best_out,
                    budget=eff_pair,
                    ranked_member_rotations=ranked_member_rotations,
                    global_best=global_best_out,
                    cancel_check=_cancelled,
                )
                lane_winners.extend(p_cands)
                if compare_outcomes(p_out, global_best_out, scoring_mode=self.scoring_mode) < 0:
                    global_best_plan, global_best_out = p_plan, p_out
                _emit(
                    "pairs",
                    0.38,
                    f"双人联合配点搜索完成（评测 {len(p_cands)} 组 SP 互补组合）",
                    global_best_out,
                )

            if eff_pacing > 0 and not _cancelled():
                if global_best_plan.canonical_key() != self.base_plan.canonical_key() and self._custom_evaluator is None:
                    best_replay = self._run_full_replay(global_best_plan)
                pacing_cands = self._extract_pacing_candidates(
                    global_best_plan,
                    best_replay,
                    max_ult_idx=max_ult_idx,
                )[:eff_pacing]
                if pacing_cands:
                    es_av, es_moc, es_w_av = self._dynamic_stop_bounds(global_best_out)
                    pac_evals = self.evaluate_batch(
                        pacing_cands,
                        early_stop_av=es_av,
                        early_stop_moc_cycles=es_moc,
                        early_stop_final_wave_av=es_w_av,
                        cancel_check=_cancelled,
                    )
                    for idx, (pac_p, pac_out) in enumerate(pac_evals):
                        lane_winners.append(SearchCandidate(plan=pac_p, outcome=pac_out, lane=idx, phase="pacing"))
                        if compare_outcomes(pac_out, global_best_out, scoring_mode=self.scoring_mode) < 0:
                            global_best_plan, global_best_out = pac_p, pac_out
                _emit(
                    "pacing",
                    0.50,
                    f"终结技延大锚点扫掠完成（{len(pacing_cands)} 组）",
                    global_best_out,
                )

            n_lanes = max(1, int(lanes))
            dedup_seeds: Dict[str, Tuple[RotationPlan, SearchOutcome]] = {}
            for cand in sorted(lane_winners, key=lambda c: c.outcome.sort_key(scoring_mode=self.scoring_mode)):
                ck = cand.plan.canonical_key()
                if ck not in dedup_seeds:
                    dedup_seeds[ck] = (cand.plan, cand.outcome)
            top_seeds = list(dedup_seeds.values())

            lanes_done = 0
            if self._active_pool is not None and not _cancelled():
                def _on_explore_round(r_cur: int, r_tot: int, cur_g_best: SearchOutcome) -> None:
                    frac = r_cur / max(1, r_tot)
                    _emit(
                        "explore",
                        0.50 + 0.24 * frac,
                        f"并行多路探索第 {r_cur}/{r_tot} 轮 ({n_lanes} 路 x {workers_used} 进程)",
                        cur_g_best,
                    )

                exp_cands, lanes_done = self._explore_lanes_parallel(
                    top_seeds,
                    n_lanes=n_lanes,
                    budget_per_lane=explore_budget_per_lane,
                    base_seed=base_seed,
                    max_action_idx=max_action_idx,
                    max_ult_idx=max_ult_idx,
                    global_best=global_best_out,
                    cancel_check=_cancelled,
                    round_callback=_on_explore_round,
                )
                for lc in exp_cands:
                    lane_winners.append(lc)
                    if compare_outcomes(lc.outcome, global_best_out, scoring_mode=self.scoring_mode) < 0:
                        global_best_plan, global_best_out = lc.plan, lc.outcome
            else:
                for lane_idx in range(n_lanes):
                    if _cancelled():
                        break
                    s_plan, s_out = top_seeds[lane_idx % len(top_seeds)]
                    l_plan, l_out = self._explore_lane(
                        lane_idx,
                        start_plan=s_plan,
                        start_outcome=s_out,
                        budget=explore_budget_per_lane,
                        seed=base_seed,
                        max_action_idx=max_action_idx,
                        max_ult_idx=max_ult_idx,
                        global_best=global_best_out,
                        cancel_check=_cancelled,
                    )
                    lanes_done += 1
                    lane_winners.append(SearchCandidate(plan=l_plan, outcome=l_out, lane=lane_idx, phase="explore"))
                    if compare_outcomes(l_out, global_best_out, scoring_mode=self.scoring_mode) < 0:
                        global_best_plan, global_best_out = l_plan, l_out
                    _emit(
                        "explore",
                        0.50 + 0.24 * (lanes_done / n_lanes),
                        f"多路探索 {lanes_done}/{n_lanes} 路完成",
                        global_best_out,
                    )

            # 去重后取 Top-K 独立精炼
            dedup: Dict[str, SearchCandidate] = {}
            for cand in sorted(lane_winners, key=lambda c: c.outcome.sort_key(scoring_mode=self.scoring_mode)):
                k = cand.plan.canonical_key()
                if k not in dedup:
                    dedup[k] = cand

            refined: List[SearchCandidate] = []
            top_cands = list(dedup.values())[: max(1, int(refine_top_k))]
            for r_idx, cand in enumerate(top_cands):
                if _cancelled():
                    break
                r_replay = (
                    best_replay
                    if (
                        best_replay is not None
                        and cand.plan.canonical_key() == global_best_plan.canonical_key()
                        and r_idx == 0
                    )
                    else None
                )
                r_plan, r_out = self.refine_plan(
                    cand.plan,
                    current_outcome=cand.outcome,
                    max_evals=refine_budget,
                    max_action_idx=max_action_idx,
                    max_ult_idx=max_ult_idx,
                    replay=r_replay,
                    cancel_check=_cancelled,
                )
                refined.append(SearchCandidate(plan=r_plan, outcome=r_out, lane=cand.lane, phase="refine"))
                if compare_outcomes(r_out, global_best_out, scoring_mode=self.scoring_mode) < 0:
                    global_best_plan, global_best_out = r_plan, r_out
                _emit(
                    "refine",
                    0.74 + 0.16 * ((r_idx + 1) / max(1, len(top_cands))),
                    f"局部精炼 Top-{r_idx + 1}/{len(top_cands)} 完成",
                    global_best_out,
                )

            if simplify and not _cancelled():
                simp_plan, simp_out, reasons = self.simplify_plan(global_best_plan, target_outcome=global_best_out)
                _emit("simplify", 0.96, f"极简裁剪完成（保留 {len(reasons)} 条核心原因）", simp_out)
            else:
                simp_plan, simp_out, reasons = global_best_plan, global_best_out, ()

            all_top = sorted(
                refined + list(dedup.values()),
                key=lambda c: c.outcome.sort_key(scoring_mode=self.scoring_mode),
            )
            seen_top: set[str] = set()
            unique_top: List[SearchCandidate] = []
            for c in all_top:
                ck = c.plan.canonical_key()
                if ck not in seen_top:
                    seen_top.add(ck)
                    unique_top.append(c)
                if len(unique_top) >= 5:
                    break

            elapsed_s = round(time.perf_counter() - t0, 3)
            _emit("done", 1.0, "搜轴完成", simp_out)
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
                lanes_completed=lanes_done,
                top_candidates=tuple(unique_top),
                workers_used=workers_used,
                elapsed_s=elapsed_s,
                challenge_mode=self.challenge_mode,
                scoring_mode=self.scoring_mode,
            )
