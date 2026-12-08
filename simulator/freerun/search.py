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
import itertools
import pickle
import random
import time
from typing import Any, Callable, Dict, Iterator, List, Mapping, Optional, Sequence, Set, Tuple

from simulator.db.character_db import CharacterDB
from simulator.freerun.plan import (
    MemberPlan,
    PlanController,
    PlanLock,
    RotationPlan,
    UltAnchor,
    _aim_to_target_spec,
    normalize_plan_for_search,
    rotation_to_cycle,
    strip_overrides,
)
from simulator.freerun.policy import UltWindow, _norm_key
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
    "EEA",
    "skill-every-2",
    "basic-every-2",
    "skill-every-3",
    "basic-every-3",
    "basic",
)

_ROTATION_SP_WEIGHTS: Dict[str, float] = {
    "basic": 1.0,
    "skill-every-3": 1.0 / 3.0,
    "basic-every-3": 1.0 / 3.0,
    "skill-every-2": 0.0,
    "basic-every-2": 0.0,
    "EEA": -1.0 / 3.0,
    "skill": -1.0,
}

_AIM_CANDIDATES: Tuple[str, ...] = ("boss", "center", "adds", "unbroken", "highest_hp", "lowest_hp")
_ENEMY_ACTION_TARGET_STRATEGIES: Tuple[str, ...] = ("center", "adds", "unbroken", "boss", "highest_hp", "lowest_hp")


def _classify_timeline_action(atype: str) -> Optional[str]:
    """将 ActionRecord.action_type 归类为 'ult' / 'skill' / 'basic' / None（兼容中英文与降级标记）。"""
    raw = str(atype or "").strip()
    if not raw:
        return None
    low = raw.lower()
    if raw.startswith("Ultimate") or "终结技" in raw:
        return "ult"
    if (
        "followup" in low
        or "follow-up" in low
        or "insert" in low
        or "servant" in low
        or "counter" in low
        or "elation" in low
        or "aha" in low
        or "talent" in low
        or "technique" in low
        or "忆灵" in raw
        or "追击" in raw
        or "追加" in raw
        or "反击" in raw
        or "秘技" in raw
        or "天赋" in raw
        or "欢愉" in raw
    ):
        return None
    if raw in ("Skill", "BPSkill", "战技", "强化战技") or raw.startswith(("Skill ", "BPSkill ", "战技", "强化战技")):
        return "skill"
    if raw in ("BasicAttack", "Basic", "Normal", "普攻", "强化普攻") or raw.startswith(
        ("BasicAttack", "Basic ", "Normal ", "普攻", "强化普攻")
    ):
        return "basic"
    return None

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
    early_stop_max_downed: Optional[int] = None,
) -> "SearchOutcome":
    """Worker 进程内单次极速排轴评估入口。"""
    ctx = _SEARCH_WORKER_CTX
    run_cfg = ctx["base_config"].with_overrides(
        score_only=True,
        early_stop_av=early_stop_av,
        early_stop_moc_cycles=early_stop_moc_cycles,
        early_stop_final_wave_av=early_stop_final_wave_av,
        early_stop_max_downed=early_stop_max_downed,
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

_ULT_WINDOW_LABELS: Dict[str, str] = {
    UltWindow.BATTLE_START.value: "开战",
    UltWindow.WAVE_START.value: "开波",
    UltWindow.TURN_BEGIN.value: "回合初",
    UltWindow.AFTER_ACTION.value: "行动后",
    UltWindow.AFTER_ULTIMATE.value: "终结技后",
    UltWindow.AFTER_FOLLOWUP.value: "追击后",
    UltWindow.AFTER_INSERT.value: "插队后",
    UltWindow.SUB_ACTION_END.value: "多动间隙",
    UltWindow.PRE_TURN_END.value: "回合末前",
    UltWindow.TURN_END.value: "回合末后",
}


def _format_ult_anchor(anchor: UltAnchor) -> str:
    """将 `UltAnchor` 格式化为清晰的可读中文标签（用于原因说明与 Diff 展示）。"""
    if anchor.hold_never:
        return "留大不放"
    win_lbl = _ULT_WINDOW_LABELS.get(str(anchor.window).lower(), str(anchor.window))
    parts: List[str] = []
    if anchor.wave is not None:
        parts.append(f"Wave {anchor.wave}")
    if anchor.actor is not None:
        actor_str = "Boss" if str(anchor.actor).lower() == "boss" else str(anchor.actor)
        if anchor.action is not None:
            act_lbl = "终结技" if str(anchor.window).lower() == UltWindow.AFTER_ULTIMATE.value else "行动"
            parts.append(f"{actor_str} {act_lbl}#{anchor.action}")
        else:
            parts.append(actor_str)
    elif anchor.action is not None:
        parts.append(f"行动#{anchor.action}")
    parts.append(win_lbl)
    return " ".join(parts)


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
    ult_energy_overflow: float = 0.0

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
            ult_energy_overflow=float(getattr(result, "ult_energy_overflow", 0.0) or 0.0),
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
            round(self.ult_energy_overflow, 2),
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
    if abs(a.ult_energy_overflow - b.ult_energy_overflow) > 1.0:
        return -1 if a.ult_energy_overflow < b.ult_energy_overflow else 1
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
    if degraded.ult_energy_overflow - best.ult_energy_overflow > 1.0:
        return f"移除后终结技溢能增加 (+{degraded.ult_energy_overflow - best.ult_energy_overflow:.1f})"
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
            str,
            Tuple[SearchOutcome, Optional[Tuple[Optional[float], Optional[int], Optional[float], Optional[int]]]],
        ] = {}
        self._replay_cache: Dict[str, BattleResult] = {}
        self._insensitive_ally_target_members: Set[str] = set()
        self.evaluations: int = 0
        self.cache_hits: int = 0
        self.early_stops: int = 0
        self._active_pool: Optional[ProcessPoolExecutor] = None
        self._active_workers: int = 1
        self._pool_cancel_requested: bool = False

    def _normalize(self, plan: RotationPlan) -> RotationPlan:
        """在真实 VM 模式下规范化等效冗余覆写；合成 evaluator 单测保持原结构以便断言。"""
        if self._custom_evaluator is not None:
            return plan
        return normalize_plan_for_search(plan)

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
    def _norm_bound(
        bound: Tuple[Any, ...],
    ) -> Tuple[Optional[float], Optional[int], Optional[float], Optional[int]]:
        if len(bound) == 3:
            return bound[0], bound[1], bound[2], None
        return bound[0], bound[1], bound[2], bound[3]

    @classmethod
    def _is_bound_tighter_or_equal(
        cls,
        req: Tuple[Any, ...],
        cached: Tuple[Any, ...],
    ) -> bool:
        req_av, req_moc, req_w_av, req_down = cls._norm_bound(req)
        c_av, c_moc, c_w_av, c_down = cls._norm_bound(cached)
        has_any = False
        if c_av is not None:
            has_any = True
            if req_av is None or float(req_av) > float(c_av) + 1e-6:
                return False
        if c_moc is not None:
            has_any = True
            if req_moc is None:
                return False
            if int(req_moc) > int(c_moc):
                return False
            if int(req_moc) == int(c_moc) and c_w_av is not None:
                if req_w_av is None or float(req_w_av) > float(c_w_av) + 1e-6:
                    return False
        if c_down is not None:
            has_any = True
            if req_down is None or int(req_down) > int(c_down):
                return False
        return has_any

    def _cache_lookup(
        self,
        key: str,
        early_stop_av: Optional[float],
        early_stop_moc_cycles: Optional[int] = None,
        early_stop_final_wave_av: Optional[float] = None,
        *,
        early_stop_max_downed: Optional[int] = None,
    ) -> Optional[SearchOutcome]:
        entry = self._eval_cache.get(key)
        if entry is None:
            return None
        cached_out, cached_bound = entry
        if not cached_out.early_stopped:
            return cached_out
        if cached_bound is None:
            return None
        req_bound = (early_stop_av, early_stop_moc_cycles, early_stop_final_wave_av, early_stop_max_downed)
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
        *,
        early_stop_max_downed: Optional[int] = None,
    ) -> None:
        entry = self._eval_cache.get(key)
        if outcome.early_stopped:
            eff_bound: Tuple[Optional[float], Optional[int], Optional[float], Optional[int]] = (
                float(early_stop_av)
                if early_stop_av is not None
                else (
                    float(outcome.final_av)
                    if (early_stop_moc_cycles is None and early_stop_max_downed is None)
                    else None
                ),
                int(early_stop_moc_cycles) if early_stop_moc_cycles is not None else None,
                float(early_stop_final_wave_av) if early_stop_final_wave_av is not None else None,
                int(early_stop_max_downed) if early_stop_max_downed is not None else None,
            )
            if entry is None:
                self._eval_cache[key] = (outcome, eff_bound)
            elif entry[0].early_stopped and (
                entry[1] is None or self._is_bound_tighter_or_equal(entry[1], eff_bound)
            ):
                self._eval_cache[key] = (outcome, eff_bound)
        else:
            self._eval_cache[key] = (outcome, None)

    def _resolve_bounds(
        self,
        *,
        early_stop_av: Optional[float] = None,
        early_stop_moc_cycles: Optional[int] = None,
        early_stop_final_wave_av: Optional[float] = None,
        early_stop_max_downed: Optional[int] = None,
        tighten_from: Optional[SearchOutcome] = None,
    ) -> Tuple[Optional[float], Optional[int], Optional[float], Optional[int]]:
        if tighten_from is not None:
            es_av, es_moc, es_w_av = self._dynamic_stop_bounds(tighten_from)
            es_down = self._dynamic_max_downed_bound(tighten_from)
        else:
            es_av, es_moc, es_w_av, es_down = (
                early_stop_av,
                early_stop_moc_cycles,
                early_stop_final_wave_av,
                early_stop_max_downed,
            )
        if early_stop_av is not None:
            es_av = float(early_stop_av) if es_av is None else min(float(es_av), float(early_stop_av))
        if early_stop_moc_cycles is not None:
            if es_moc is None or int(early_stop_moc_cycles) < int(es_moc):
                es_moc = int(early_stop_moc_cycles)
                es_w_av = early_stop_final_wave_av
            elif int(early_stop_moc_cycles) == int(es_moc) and early_stop_final_wave_av is not None:
                es_w_av = (
                    float(early_stop_final_wave_av)
                    if es_w_av is None
                    else min(float(es_w_av), float(early_stop_final_wave_av))
                )
        if early_stop_max_downed is not None:
            es_down = int(early_stop_max_downed) if es_down is None else min(int(es_down), int(early_stop_max_downed))
        return es_av, es_moc, es_w_av, es_down

    def evaluate(
        self,
        plan: RotationPlan,
        *,
        early_stop_av: Optional[float] = None,
        early_stop_moc_cycles: Optional[int] = None,
        early_stop_final_wave_av: Optional[float] = None,
        early_stop_max_downed: Optional[int] = None,
    ) -> SearchOutcome:
        """评估单个 `RotationPlan`，带等效规范化 `canonical_key()` 记忆化缓存与模式感知早停。"""
        eff_plan = self._normalize(plan)
        key = eff_plan.canonical_key()
        cached = self._cache_lookup(
            key,
            early_stop_av,
            early_stop_moc_cycles=early_stop_moc_cycles,
            early_stop_final_wave_av=early_stop_final_wave_av,
            early_stop_max_downed=early_stop_max_downed,
        )
        if cached is not None:
            self.cache_hits += 1
            return cached

        self.evaluations += 1
        if self._custom_evaluator is not None:
            outcome = self._custom_evaluator(eff_plan, early_stop_av)
        else:
            self._ensure_assets()
            run_cfg = self.base_config.with_overrides(
                score_only=True,
                early_stop_av=early_stop_av,
                early_stop_moc_cycles=early_stop_moc_cycles,
                early_stop_final_wave_av=early_stop_final_wave_av,
                early_stop_max_downed=early_stop_max_downed,
            )
            res = run_battle(
                run_cfg,
                roster=self._roster,
                db=self._db,
                loader=self._loader,
                stage_factory=self._stage_factory,
                controller=PlanController(eff_plan),
            )
            outcome = SearchOutcome.from_result(
                res,
                override_count=eff_plan.override_count(),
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
            early_stop_max_downed=early_stop_max_downed,
        )
        return outcome

    def evaluate_batch(
        self,
        plans: Sequence[RotationPlan],
        *,
        early_stop_av: Optional[float] = None,
        early_stop_moc_cycles: Optional[int] = None,
        early_stop_final_wave_av: Optional[float] = None,
        early_stop_max_downed: Optional[int] = None,
        tighten_from: Optional[SearchOutcome] = None,
        cancel_check: Optional[Callable[[], bool]] = None,
    ) -> List[Tuple[RotationPlan, SearchOutcome]]:
        """批量并行评估一批候选排轴（命中缓存自动去重，多进程时采用动态抢占与实时上界收紧）。"""
        if not plans:
            return []

        norm_plans = [self._normalize(p) for p in plans]
        keys = [np.canonical_key() for np in norm_plans]
        results_by_key: Dict[str, SearchOutcome] = {}
        misses: List[Tuple[str, RotationPlan]] = []
        seen_miss: set[str] = set()

        live_best = tighten_from
        init_av, init_moc, init_w_av, init_down = self._resolve_bounds(
            early_stop_av=early_stop_av,
            early_stop_moc_cycles=early_stop_moc_cycles,
            early_stop_final_wave_av=early_stop_final_wave_av,
            early_stop_max_downed=early_stop_max_downed,
            tighten_from=live_best,
        )

        for np, key in zip(norm_plans, keys):
            if key in results_by_key:
                self.cache_hits += 1
                continue
            cached = self._cache_lookup(
                key,
                init_av,
                early_stop_moc_cycles=init_moc,
                early_stop_final_wave_av=init_w_av,
                early_stop_max_downed=init_down,
            )
            if cached is not None:
                self.cache_hits += 1
                results_by_key[key] = cached
                continue
            if key in seen_miss:
                self.cache_hits += 1
                continue
            seen_miss.add(key)
            misses.append((key, np))

        if len(misses) == 1 or self._active_pool is None:
            for key, np in misses:
                if cancel_check is not None and cancel_check():
                    self._pool_cancel_requested = True
                    break
                cur_av, cur_moc, cur_w_av, cur_down = self._resolve_bounds(
                    early_stop_av=early_stop_av,
                    early_stop_moc_cycles=early_stop_moc_cycles,
                    early_stop_final_wave_av=early_stop_final_wave_av,
                    early_stop_max_downed=early_stop_max_downed,
                    tighten_from=live_best,
                )
                out = self.evaluate(
                    np,
                    early_stop_av=cur_av,
                    early_stop_moc_cycles=cur_moc,
                    early_stop_final_wave_av=cur_w_av,
                    early_stop_max_downed=cur_down,
                )
                results_by_key[key] = out
                if (
                    live_best is not None
                    and not out.early_stopped
                    and compare_outcomes(out, live_best, scoring_mode=self.scoring_mode) < 0
                ):
                    live_best = out
        elif misses:
            max_in_flight = max(1, int(self._active_workers))
            miss_iter = iter(misses)
            pending_map: Dict[Any, Tuple[str, Tuple[Optional[float], Optional[int], Optional[float], Optional[int]]]] = {}

            def _refill_queue() -> None:
                while len(pending_map) < max_in_flight:
                    if cancel_check is not None and cancel_check():
                        self._pool_cancel_requested = True
                        break
                    try:
                        nxt_key, nxt_plan = next(miss_iter)
                    except StopIteration:
                        break
                    b_av, b_moc, b_w_av, b_down = self._resolve_bounds(
                        early_stop_av=early_stop_av,
                        early_stop_moc_cycles=early_stop_moc_cycles,
                        early_stop_final_wave_av=early_stop_final_wave_av,
                        early_stop_max_downed=early_stop_max_downed,
                        tighten_from=live_best,
                    )
                    cached = self._cache_lookup(
                        nxt_key,
                        b_av,
                        early_stop_moc_cycles=b_moc,
                        early_stop_final_wave_av=b_w_av,
                        early_stop_max_downed=b_down,
                    )
                    if cached is not None:
                        self.cache_hits += 1
                        results_by_key[nxt_key] = cached
                        continue
                    fut = self._active_pool.submit(  # type: ignore[union-attr]
                        _eval_plan_in_worker,
                        nxt_plan,
                        b_av,
                        b_moc,
                        b_w_av,
                        self.scoring_mode,
                        b_down,
                    )
                    pending_map[fut] = (nxt_key, (b_av, b_moc, b_w_av, b_down))

            _refill_queue()
            while pending_map:
                if cancel_check is not None and cancel_check():
                    self._pool_cancel_requested = True
                    for rem in list(pending_map.keys()):
                        rem.cancel()
                    pending_map.clear()
                    break
                done, _ = wait(pending_map.keys(), timeout=0.1, return_when=FIRST_COMPLETED)
                for fut in done:
                    key, sub_bounds = pending_map.pop(fut)
                    out = fut.result()
                    self.evaluations += 1
                    if out.early_stopped:
                        self.early_stops += 1
                    self._cache_store(
                        key,
                        out,
                        sub_bounds[0],
                        early_stop_moc_cycles=sub_bounds[1],
                        early_stop_final_wave_av=sub_bounds[2],
                        early_stop_max_downed=sub_bounds[3],
                    )
                    results_by_key[key] = out
                    if (
                        live_best is not None
                        and not out.early_stopped
                        and compare_outcomes(out, live_best, scoring_mode=self.scoring_mode) < 0
                    ):
                        live_best = out
                if self._pool_cancel_requested:
                    break
                _refill_queue()

        return [(p, results_by_key[k]) for p, k in zip(plans, keys) if k in results_by_key]

    def _run_full_replay(self, plan: RotationPlan) -> Optional[BattleResult]:
        """运行（或从缓存读取）单次完整时间线回放（`score_only=False`）。"""
        if self._custom_evaluator is not None:
            return None
        eff_plan = self._normalize(plan)
        key = eff_plan.canonical_key()
        cached_res = self._replay_cache.get(key)
        if cached_res is not None:
            return cached_res
        self._ensure_assets()
        run_cfg = self.base_config.with_overrides(score_only=False, early_stop_av=None)
        res = run_battle(
            run_cfg,
            roster=self._roster,
            db=self._db,
            loader=self._loader,
            stage_factory=self._stage_factory,
            controller=PlanController(eff_plan),
        )
        self._replay_cache[key] = res
        if self._cache_lookup(key, None) is None:
            self.evaluations += 1
        out = SearchOutcome.from_result(
            res,
            override_count=eff_plan.override_count(),
            scoring_mode=self.scoring_mode,
        )
        self._cache_store(key, out, None)
        return res

    def _get_replay(self, plan: RotationPlan) -> Optional[BattleResult]:
        """获取 `plan` 对应的最新完整回放（命中 `_replay_cache` 时零开销）。"""
        return self._run_full_replay(plan)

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

    def _dynamic_max_downed_bound(self, best: Optional[SearchOutcome]) -> Optional[int]:
        """返回无损阵亡人数早停上界（仅当已知最优方案成功通关时启用）。"""
        if best is None or not best.cleared:
            return None
        return int(best.downed_count)

    def _dynamic_av_bound(self, best: Optional[SearchOutcome], av_margin: float = 0.05) -> Optional[float]:
        return self._dynamic_stop_bounds(best, av_margin=av_margin)[0]

    def _mutate_plan(
        self,
        plan: RotationPlan,
        rng: random.Random,
        *,
        max_action_idx: int,
        max_ult_idx: int,
        obs_turns: Optional[Mapping[str, int]] = None,
        obs_ults: Optional[Mapping[str, int]] = None,
        ally_target_members: Optional[Sequence[str]] = None,
    ) -> RotationPlan:
        if not plan.members:
            return plan
        lock = plan.lock
        team_names = [m.member for m in plan.members]
        ally_tgt_set = {
            m for m in (ally_target_members or ()) if m not in self._insensitive_ally_target_members
        }
        op = rng.choice(
            ("action", "action", "rotation", "ult_delay", "ult_delay", "target", "target", "aim", "ult_order")
        )

        if op == "ult_order":
            if len(plan.members) >= 2:
                names = list(plan.ult_order) if plan.ult_order else list(team_names)
                if len(names) >= 2:
                    i, j = rng.sample(range(len(names)), 2)
                    names[i], names[j] = names[j], names[i]
                    return self._normalize(replace(plan, ult_order=tuple(names)))
            op = "action"

        if op == "aim":
            aim_choices = [a for a in _AIM_CANDIDATES if a != plan.aim]
            return self._normalize(replace(plan, aim=rng.choice(aim_choices or list(_AIM_CANDIDATES))))

        m_idx = rng.randrange(len(plan.members))
        mp = plan.members[m_idx]
        m_act_cap = int(max_action_idx)
        if obs_turns is not None and mp.member in obs_turns and int(obs_turns[mp.member]) > 0:
            m_act_cap = min(m_act_cap, int(obs_turns[mp.member]))
        m_ult_cap = int(max_ult_idx)
        if obs_ults is not None and mp.member in obs_ults:
            m_ult_cap = min(m_ult_cap, int(obs_ults[mp.member]))

        if op == "target":
            start_idx = (lock.locked_actions(mp.member) if lock is not None else 0) + 1
            is_ally_support = (mp.default_target is not None and mp.default_target in team_names) or (
                mp.member in ally_tgt_set
            )
            if is_ally_support and (lock is None or lock.locked_actions(mp.member) == 0) and rng.random() < 0.35:
                other_allies = [nm for nm in team_names if nm != mp.member and nm != mp.default_target]
                if other_allies:
                    return self._normalize(plan.with_member(m_idx, replace(mp, default_target=rng.choice(other_allies))))
            if start_idx <= m_act_cap:
                act_idx = rng.randint(start_idx, m_act_cap)
                new_tgts = dict(mp.targets)
                cur = new_tgts.get(act_idx)
                if cur is not None and rng.random() < 0.35:
                    new_tgts.pop(act_idx, None)
                    return self._normalize(plan.with_member(m_idx, replace(mp, targets=new_tgts)))
                if is_ally_support:
                    pool = [nm for nm in team_names if nm != mp.member and nm != cur]
                else:
                    pool = [
                        cand
                        for cand in (*_ENEMY_ACTION_TARGET_STRATEGIES, "slot:0", "slot:1", "slot:2")
                        if cand != cur
                    ]
                if pool:
                    new_tgts[act_idx] = rng.choice(pool)
                    return self._normalize(plan.with_member(m_idx, replace(mp, targets=new_tgts)))
            op = "action"

        if op == "rotation":
            if lock is not None and lock.locked_actions(mp.member) > 0:
                op = "action"
            else:
                choices = [r for r in _COORDINATE_ROTATIONS if r != mp.rotation]
                clean_acts = {
                    k: v
                    for k, v in mp.actions.items()
                    if _is_action_locked(lock, mp.member, k)
                }
                new_mp = replace(mp, rotation=rng.choice(choices), actions=clean_acts)
                return self._normalize(plan.with_member(m_idx, new_mp))

        if op == "action":
            start_idx = (lock.locked_actions(mp.member) if lock is not None else 0) + 1
            if start_idx <= m_act_cap:
                act_idx = rng.randint(start_idx, m_act_cap)
                new_actions = dict(mp.actions)
                cur = new_actions.get(act_idx)
                if cur is None:
                    new_actions[act_idx] = rng.choice(("skill", "basic"))
                elif rng.random() < 0.35:
                    new_actions.pop(act_idx, None)
                else:
                    new_actions[act_idx] = "basic" if cur == "skill" else "skill"
                return self._normalize(plan.with_member(m_idx, replace(mp, actions=new_actions)))

        start_u = (lock.locked_ults(mp.member) if lock is not None else 0) + 1
        if start_u <= m_ult_cap:
            ult_idx = rng.randint(start_u, m_ult_cap)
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
            return self._normalize(plan.with_member(m_idx, replace(mp, ult_delays=new_delays)))

        return plan

    def _analyze_replay_context(
        self,
        plan: RotationPlan,
        replay: Optional[BattleResult],
    ) -> Dict[str, Any]:
        """提取回放中的真实回合/大招观测、伤害占比、溢能归因、友方增益目标、波次与事件时序信号。"""
        lock = plan.lock
        team_names = {mp.member for mp in plan.members}
        norm_to_member = {_norm_key(mp.member): mp.member for mp in plan.members}
        member_idx_map = {mp.member: idx for idx, mp in enumerate(plan.members)}
        unlocked_members = [
            m.member for m in plan.members if lock is None or lock.locked_actions(m.member) == 0
        ]

        def _canon_member(name: str) -> str:
            if name in team_names:
                return name
            return norm_to_member.get(_norm_key(name), name)

        obs_turns: Dict[str, int] = {}
        obs_ults: Dict[str, int] = {}
        damage_share: Dict[str, float] = {}
        ally_target_set: Set[str] = {
            mp.member
            for mp in plan.members
            if mp.default_target is not None and mp.default_target in team_names
        }
        wave_count = 1
        wave_end_av: Dict[int, float] = {}
        has_multi_enemy = False
        turn_events: List[Tuple[int, str, int, str, float, int, str, int, float, str, int]] = []
        ult_events: List[Tuple[int, str, int, float, int, str, int, float, str, int]] = []
        ult_overflow_targets: Dict[Tuple[str, int], List[Tuple[str, float]]] = {}
        timeline_events: List[Dict[str, Any]] = []

        if replay is not None:
            for cap_name in getattr(replay, "ally_target_capable_members", ()) or ():
                c_mem = _canon_member(str(cap_name))
                if c_mem in team_names:
                    ally_target_set.add(c_mem)

            for caster_n, u_idx, tgt_n, ovf_val in getattr(replay, "ult_overflow_targets", ()) or ():
                c_mem = _canon_member(str(caster_n))
                t_mem = _canon_member(str(tgt_n))
                ult_overflow_targets.setdefault((c_mem, int(u_idx)), []).append((t_mem, float(ovf_val)))

            tot_dmg = float(replay.total_damage) if replay.total_damage > 0.0 else 0.0
            for mp in plan.members:
                damage_share[mp.member] = (
                    float(replay.damage_by_owner.get(mp.member, 0.0)) / tot_dmg if tot_dmg > 0.0 else 0.0
                )
                obs_ults[mp.member] = int(replay.ult_counts.get(mp.member, 0))
            wave_count = max(1, int(getattr(replay, "final_wave", 1) or 1))

            if replay.timeline:
                turn_cnt: Dict[str, int] = {}
                ult_cnt: Dict[str, int] = {}
                prev_wave: Optional[int] = None
                prev_cycle: Optional[int] = None
                prev_enemy_cnt = 0

                for rec in replay.timeline:
                    cur_wave = int(getattr(rec, "wave", 1) or 1)
                    cur_cycle = int(getattr(rec, "cycle", 0) or 0)
                    wave_count = max(wave_count, cur_wave)
                    rec_av = float(getattr(rec, "av", 0.0) or 0.0)
                    if cur_wave not in wave_end_av or rec_av > wave_end_av[cur_wave]:
                        wave_end_av[cur_wave] = rec_av
                    is_cycle_boundary = prev_cycle is not None and cur_cycle > prev_cycle

                    st_after = rec.state_after if isinstance(getattr(rec, "state_after", None), dict) else None
                    cur_enemies_cnt = len(st_after.get("enemies") or ()) if st_after is not None else 0
                    eff_enemy_cnt = max(prev_enemy_cnt if prev_wave == cur_wave else 0, cur_enemies_cnt)
                    if cur_enemies_cnt >= 2 or eff_enemy_cnt >= 2:
                        has_multi_enemy = True

                    is_en_rec = bool(getattr(rec, "is_enemy", False))
                    raw_actor = str(getattr(rec, "actor_name", "") or "")
                    actor = _canon_member(raw_actor) if not is_en_rec else raw_actor
                    cls_kind: Optional[str] = None
                    act_idx_num: Optional[int] = None
                    dmg_val = float(getattr(rec, "damage", 0.0) or 0.0)
                    seq_val = int(getattr(rec, "seq", 0) or 0)

                    if not is_en_rec and actor in member_idx_map:
                        m_idx = member_idx_map[actor]
                        cls_kind = _classify_timeline_action(str(getattr(rec, "action_type", "") or ""))
                        scope = str(getattr(rec, "target_scope", "") or "")
                        tgts = tuple(getattr(rec, "targets", ()) or ())
                        cur_primary = str(tgts[0]) if tgts else ""

                        if cls_kind == "ult":
                            u_i = ult_cnt.get(actor, 0) + 1
                            ult_cnt[actor] = u_i
                            act_idx_num = u_i
                            if scope == "single_ally":
                                ally_target_set.add(actor)
                            ult_events.append(
                                (m_idx, actor, u_i, rec_av, cur_wave, scope, eff_enemy_cnt, dmg_val, cur_primary, seq_val)
                            )
                        elif cls_kind in ("skill", "basic"):
                            t_i = turn_cnt.get(actor, 0) + 1
                            turn_cnt[actor] = t_i
                            act_idx_num = t_i
                            if scope == "single_ally":
                                ally_target_set.add(actor)
                            turn_events.append(
                                (m_idx, actor, t_i, cls_kind, rec_av, cur_wave, scope, eff_enemy_cnt, dmg_val, cur_primary, seq_val)
                            )

                    timeline_events.append(
                        {
                            "seq": seq_val,
                            "av": rec_av,
                            "wave": cur_wave,
                            "cycle": cur_cycle,
                            "actor": actor,
                            "is_enemy": is_en_rec,
                            "cls_kind": cls_kind,
                            "idx": act_idx_num,
                            "damage": dmg_val,
                            "triggered_break": bool(getattr(rec, "triggered_break", False)),
                            "triggered_kill": bool(getattr(rec, "triggered_kill", False)),
                            "triggered_phase": bool(getattr(rec, "triggered_phase", False)),
                            "is_cycle_boundary": is_cycle_boundary,
                        }
                    )

                    prev_wave = cur_wave
                    prev_cycle = cur_cycle
                    if st_after is not None:
                        prev_enemy_cnt = cur_enemies_cnt

                for mp in plan.members:
                    matched_t = int(turn_cnt.get(mp.member, 0))
                    if matched_t > 0:
                        obs_turns[mp.member] = matched_t
                    else:
                        est_t = int(replay.action_counts.get(mp.member, 0)) - int(replay.ult_counts.get(mp.member, 0))
                        if est_t > 0:
                            obs_turns[mp.member] = est_t
                    obs_ults[mp.member] = max(int(ult_cnt.get(mp.member, 0)), int(obs_ults.get(mp.member, 0)))
            else:
                for mp in plan.members:
                    est_t = int(replay.action_counts.get(mp.member, 0)) - int(replay.ult_counts.get(mp.member, 0))
                    if est_t > 0:
                        obs_turns[mp.member] = est_t

        ally_target_members = [mp.member for mp in plan.members if mp.member in ally_target_set]
        return {
            "unlocked_members": unlocked_members,
            "obs_turns": obs_turns,
            "obs_ults": obs_ults,
            "damage_share": damage_share,
            "wave_count": wave_count,
            "wave_end_av": wave_end_av,
            "ally_target_members": ally_target_members,
            "has_multi_enemy": has_multi_enemy,
            "turn_events": turn_events,
            "ult_events": ult_events,
            "ult_overflow_targets": ult_overflow_targets,
            "timeline_events": timeline_events,
        }

    def _probe_active_dimensions(
        self,
        plan: RotationPlan,
        replay: Optional[BattleResult],
    ) -> Dict[str, Any]:
        """探测未锁定成员、各成员实际行动/大招数、伤害占比与波次数量。"""
        ctx = self._analyze_replay_context(plan, replay)
        turns_by_member = dict(replay.action_counts) if replay is not None else {}
        ults_by_member = dict(replay.ult_counts) if replay is not None else {}
        return {
            "unlocked_members": ctx["unlocked_members"],
            "turns_by_member": turns_by_member,
            "ults_by_member": ults_by_member,
            "damage_share": ctx["damage_share"],
            "wave_count": ctx["wave_count"],
        }

    @staticmethod
    def _strip_unlocked(
        plan: RotationPlan,
        *,
        strip_actions: bool = False,
        strip_targets: bool = False,
        strip_ult_targets: bool = False,
        strip_delays: bool = False,
        strip_ult_order: bool = False,
    ) -> RotationPlan:
        """剥离未锁定条目（严格保留 `PlanLock` 前缀锁内的全部行动与大招设置）。"""
        lock = plan.lock
        new_members: List[MemberPlan] = []
        changed = False
        for mp in plan.members:
            acts = mp.actions
            tgts = mp.targets
            utgts = mp.ult_targets
            udels = mp.ult_delays
            m_chg = False
            if strip_actions and acts:
                filtered = {k: v for k, v in acts.items() if _is_action_locked(lock, mp.member, k)}
                if filtered != dict(acts):
                    acts = filtered
                    m_chg = True
            if strip_targets and tgts:
                filtered = {k: v for k, v in tgts.items() if _is_action_locked(lock, mp.member, k)}
                if filtered != dict(tgts):
                    tgts = filtered
                    m_chg = True
            if strip_ult_targets and utgts:
                filtered = {k: v for k, v in utgts.items() if _is_ult_locked(lock, mp.member, k)}
                if filtered != dict(utgts):
                    utgts = filtered
                    m_chg = True
            if strip_delays and udels:
                filtered = {k: v for k, v in udels.items() if _is_ult_locked(lock, mp.member, k)}
                if filtered != dict(udels):
                    udels = filtered
                    m_chg = True
            if m_chg:
                changed = True
                new_members.append(
                    replace(
                        mp,
                        actions=acts,
                        targets=tgts,
                        ult_targets=utgts,
                        ult_delays=udels,
                    )
                )
            else:
                new_members.append(mp)

        new_uo = None if strip_ult_order else plan.ult_order
        if new_uo != plan.ult_order:
            changed = True
        return replace(plan, members=tuple(new_members), ult_order=new_uo) if changed else plan

    def _build_macro_seed_portfolio(
        self,
        base_plan: RotationPlan,
        replay: Optional[BattleResult],
        *,
        max_seeds: int = 12,
    ) -> List[RotationPlan]:
        """构建跨体系通用的无历史残余净盘宏种子集（严格遵守 `PlanLock`）。"""
        if max_seeds <= 0 or not base_plan.members:
            return []

        lock = base_plan.lock
        ctx = self._analyze_replay_context(base_plan, replay)
        dmg_share: Dict[str, float] = ctx["damage_share"]
        obs_turns: Dict[str, int] = ctx["obs_turns"]

        unlocked_idx = [
            idx
            for idx, mp in enumerate(base_plan.members)
            if lock is None or lock.locked_actions(mp.member) == 0
        ]
        ranked_unlocked = sorted(
            unlocked_idx,
            key=lambda idx: (
                -float(dmg_share.get(base_plan.members[idx].member, 0.0)),
                -int(obs_turns.get(base_plan.members[idx].member, 0)),
                idx,
            ),
        )
        unlocked_set = set(unlocked_idx)

        delay_free = self._strip_unlocked(base_plan, strip_delays=True, strip_ult_order=True)
        clean_base = self._strip_unlocked(
            base_plan,
            strip_actions=True,
            strip_targets=True,
            strip_ult_targets=True,
            strip_delays=True,
            strip_ult_order=True,
        )

        def _with_rots(rot_map: Mapping[int, str], *, aim_override: Optional[str] = None) -> RotationPlan:
            cur = clean_base if aim_override is None else replace(clean_base, aim=aim_override)
            for idx, rot in rot_map.items():
                if idx in unlocked_set:
                    mp = cur.members[idx]
                    cur = cur.with_member(idx, replace(mp, rotation=rot))
            return cur

        raw_seeds: List[RotationPlan] = [delay_free, clean_base]
        if unlocked_idx:
            raw_seeds.append(_with_rots({idx: "skill" for idx in unlocked_idx}))
            raw_seeds.append(_with_rots({idx: "skill-every-2" for idx in unlocked_idx}))

            if len(ranked_unlocked) >= 2:
                r0 = ranked_unlocked[0]
                rest_0 = ranked_unlocked[1:]
                r0_e_rest_ea = _with_rots({r0: "skill", **{idx: "skill-every-2" for idx in rest_0}})
                raw_seeds.append(r0_e_rest_ea)
                raw_seeds.append(_with_rots({r0: "skill", **{idx: "skill-every-3" for idx in rest_0}}))
                r1 = ranked_unlocked[1]
                rest_01 = ranked_unlocked[2:]
                if rest_01:
                    raw_seeds.append(_with_rots({r0: "skill", r1: "skill", **{idx: "skill-every-2" for idx in rest_01}}))
                    raw_seeds.append(_with_rots({r0: "skill", r1: "skill", **{idx: "basic" for idx in rest_01}}))
                    raw_seeds.append(_with_rots({r0: "skill", r1: "skill-every-2", **{idx: "basic" for idx in rest_01}}))
                    raw_seeds.append(_with_rots({r0: "skill", r1: "EEA", **{idx: "skill-every-3" for idx in rest_01}}))
                else:
                    raw_seeds.append(_with_rots({r0: "skill", r1: "skill-every-2"}))
                raw_seeds.append(_with_rots({r0: "EEA", **{idx: "skill-every-2" for idx in rest_0}}))
                if ctx["has_multi_enemy"] and clean_base.aim != "center":
                    raw_seeds.append(_with_rots({}, aim_override="center"))
                    raw_seeds.append(replace(r0_e_rest_ea, aim="center"))
            elif ctx["has_multi_enemy"] and clean_base.aim != "center":
                raw_seeds.append(_with_rots({}, aim_override="center"))

        seen = {self._normalize(base_plan).canonical_key()}
        out: List[RotationPlan] = []
        for s in raw_seeds:
            ns = self._normalize(s)
            ck = ns.canonical_key()
            if ck in seen:
                continue
            seen.add(ck)
            out.append(ns)
            if len(out) >= int(max_seeds):
                break
        return out

    @staticmethod
    def _basin_key(plan: RotationPlan) -> Tuple[Any, ...]:
        return (
            plan.aim,
            tuple((mp.member, mp.rotation, mp.default_target) for mp in plan.members),
        )

    def _select_diverse_beam(
        self,
        candidates: Sequence[Tuple[RotationPlan, SearchOutcome]],
        *,
        width: int,
    ) -> List[Tuple[RotationPlan, SearchOutcome]]:
        """选出兼顾不同 `(aim, rotation, default_target)` 盆地的多样化 Top-B 种子。"""
        if width <= 0 or not candidates:
            return []
        ordered = sorted(candidates, key=lambda kv: kv[1].sort_key(scoring_mode=self.scoring_mode))
        dedup_items: List[Tuple[str, RotationPlan, SearchOutcome]] = []
        seen_ck: Set[str] = set()
        for p, out in ordered:
            np = self._normalize(p)
            ck = np.canonical_key()
            if ck not in seen_ck:
                seen_ck.add(ck)
                dedup_items.append((ck, np, out))

        chosen: List[Tuple[RotationPlan, SearchOutcome]] = []
        chosen_ck: Set[str] = set()
        seen_basins: Set[Tuple[Any, ...]] = set()
        for ck, p, out in dedup_items:
            bk = self._basin_key(p)
            if bk not in seen_basins:
                seen_basins.add(bk)
                chosen_ck.add(ck)
                chosen.append((p, out))
                if len(chosen) >= int(width):
                    return chosen

        for ck, p, out in dedup_items:
            if ck not in chosen_ck:
                chosen_ck.add(ck)
                chosen.append((p, out))
                if len(chosen) >= int(width):
                    break
        return chosen

    def _coordinate_descent_single(
        self,
        plan: RotationPlan,
        current_out: SearchOutcome,
        *,
        budget: int,
        replay: Optional[BattleResult] = None,
        global_best: Optional[SearchOutcome] = None,
        cancel_check: Optional[Callable[[], bool]] = None,
    ) -> Tuple[RotationPlan, SearchOutcome, Dict[str, List[Tuple[str, SearchOutcome]]], List[SearchCandidate]]:
        """单维度结构化坐标扫掠：对未锁定成员轮询基础循环（清理未锁稀疏覆写）、目标、`aim` 与 `ult_order`。"""
        if budget <= 0 or not plan.members:
            return plan, current_out, {}, []

        lock = plan.lock
        r_ctx = self._analyze_replay_context(plan, replay)
        dmg_share: Dict[str, float] = r_ctx["damage_share"]
        ally_tgt_members = {
            m
            for m in r_ctx["ally_target_members"]
            if m not in self._insensitive_ally_target_members
            or ((mp_ref := plan.get_member(m)) is not None and mp_ref.default_target is not None)
        }
        team_names = [m.member for m in plan.members]

        def _locked_actions_only(mp: MemberPlan) -> Dict[int, str]:
            return {
                k: v
                for k, v in mp.actions.items()
                if _is_action_locked(lock, mp.member, k)
            }

        rot_buckets: List[List[Tuple[RotationPlan, Optional[Tuple[str, str, str]]]]] = []
        for m_idx, mp in enumerate(plan.members):
            if lock is not None and lock.locked_actions(mp.member) > 0:
                continue
            clean_acts = _locked_actions_only(mp)
            bucket: List[Tuple[RotationPlan, Optional[Tuple[str, str, str]]]] = []
            if len(clean_acts) < len(mp.actions):
                bucket.append(
                    (plan.with_member(m_idx, replace(mp, actions=clean_acts)), ("rotation", mp.member, mp.rotation or ""))
                )
            for rot in _COORDINATE_ROTATIONS:
                if rot != mp.rotation or len(clean_acts) < len(mp.actions):
                    bucket.append(
                        (
                            plan.with_member(m_idx, replace(mp, rotation=rot, actions=clean_acts)),
                            ("rotation", mp.member, rot),
                        )
                    )
            if bucket:
                rot_buckets.append(bucket)

        candidates: List[Tuple[RotationPlan, Optional[Tuple[str, str, str]]]] = []
        stripped_delays = self._strip_unlocked(plan, strip_delays=True, strip_ult_order=True)
        if stripped_delays.canonical_key() != plan.canonical_key():
            candidates.append((stripped_delays, None))
        stripped_all = self._strip_unlocked(
            plan,
            strip_actions=True,
            strip_targets=True,
            strip_ult_targets=True,
            strip_delays=True,
            strip_ult_order=True,
        )
        if stripped_all.canonical_key() != plan.canonical_key():
            candidates.append((stripped_all, None))

        max_len = max((len(b) for b in rot_buckets), default=0)
        for i in range(max_len):
            for b in rot_buckets:
                if i < len(b):
                    candidates.append(b[i])

        # 加入多维敌方集火切换、友方辅助默认目标切换（兼顾敏感度剪枝探测）与大招顺序探索
        for aim_cand in _AIM_CANDIDATES:
            if aim_cand != plan.aim:
                candidates.append((replace(plan, aim=aim_cand), None))

        ally_by_dmg = sorted(
            team_names,
            key=lambda nm: (-float(dmg_share.get(nm, 0.0)), team_names.index(nm)),
        )
        for m_idx, mp in enumerate(plan.members):
            if mp.member in self._insensitive_ally_target_members and mp.default_target is None:
                continue
            if (mp.member in ally_tgt_members) or (mp.default_target is not None and mp.default_target in team_names):
                if lock is None or lock.locked_actions(mp.member) == 0:
                    for ally_name in ally_by_dmg:
                        if ally_name != mp.member and ally_name != mp.default_target:
                            candidates.append(
                                (
                                    plan.with_member(m_idx, replace(mp, default_target=ally_name)),
                                    ("default_target", mp.member, ally_name),
                                )
                            )

        if len(team_names) >= 2:
            uo_seen: Set[Optional[Tuple[str, ...]]] = {plan.ult_order}

            def _add_uo(uo: Optional[Tuple[str, ...]]) -> None:
                if uo not in uo_seen:
                    uo_seen.add(uo)
                    candidates.append((replace(plan, ult_order=uo), None))

            _add_uo(None)
            if dmg_share:
                _add_uo(tuple(sorted(team_names, key=lambda nm: (float(dmg_share.get(nm, 0.0)), team_names.index(nm)))))
                _add_uo(tuple(sorted(team_names, key=lambda nm: (-float(dmg_share.get(nm, 0.0)), team_names.index(nm)))))
            if len(team_names) <= 3:
                for perm in itertools.permutations(team_names):
                    _add_uo(tuple(perm))
            else:
                for nm in team_names:
                    _add_uo(tuple([nm] + [x for x in team_names if x != nm]))
                base_order = list(plan.ult_order) if plan.ult_order else list(team_names)
                for i in range(len(base_order) - 1):
                    swapped = list(base_order)
                    swapped[i], swapped[i + 1] = swapped[i + 1], swapped[i]
                    _add_uo(tuple(swapped))

        seen_keys = {self._normalize(plan).canonical_key()}
        batch_plans: List[RotationPlan] = []
        meta_by_key: Dict[str, Optional[Tuple[str, str, str]]] = {}
        for raw_p, meta in candidates:
            cand_p = self._normalize(raw_p)
            ck = cand_p.canonical_key()
            if ck in seen_keys:
                continue
            seen_keys.add(ck)
            batch_plans.append(cand_p)
            meta_by_key[ck] = meta
            if len(batch_plans) >= int(budget):
                break

        ref_best = (
            global_best
            if (global_best is not None and compare_outcomes(global_best, current_out, scoring_mode=self.scoring_mode) < 0)
            else current_out
        )
        eval_pairs = self.evaluate_batch(
            batch_plans,
            tighten_from=ref_best,
            cancel_check=cancel_check,
        )

        def _outcome_sig(out: SearchOutcome) -> Tuple[Any, ...]:
            return (
                bool(out.cleared),
                int(out.downed_count),
                int(out.final_cycle),
                round(float(out.final_av), 2),
                round(float(out.total_damage), 1),
                int(out.hits_taken),
                int(out.support_skills),
            )

        ranked_member_rotations: Dict[str, List[Tuple[str, SearchOutcome]]] = {
            mp.member: ([(mp.rotation, current_out)] if mp.rotation else [])
            for mp in plan.members
            if lock is None or lock.locked_actions(mp.member) == 0
        }
        dt_probes: Dict[str, List[SearchOutcome]] = {}
        best_plan, best_out = plan, current_out
        recorded: List[SearchCandidate] = []
        for idx, (cand_p, cand_out) in enumerate(eval_pairs):
            recorded.append(SearchCandidate(plan=cand_p, outcome=cand_out, lane=idx, phase="coordinate"))
            meta = meta_by_key.get(cand_p.canonical_key())
            if meta is not None:
                kind_m, m_name, val_m = meta
                if kind_m == "rotation" and val_m:
                    ranked_member_rotations.setdefault(m_name, []).append((val_m, cand_out))
                elif kind_m == "default_target":
                    dt_probes.setdefault(m_name, []).append(cand_out)
            if compare_outcomes(cand_out, best_out, scoring_mode=self.scoring_mode) < 0:
                best_plan, best_out = cand_p, cand_out

        base_sig = _outcome_sig(current_out)
        for m_name, probe_outs in dt_probes.items():
            if any(o.early_stopped or _outcome_sig(o) != base_sig for o in probe_outs):
                self._insensitive_ally_target_members.discard(m_name)
            elif len(probe_outs) >= 2:
                self._insensitive_ally_target_members.add(m_name)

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
            ranked = [r for r, _ in ranked_member_rotations.get(mp.member, ()) if r and r != mp.rotation]
            for r in _COORDINATE_ROTATIONS:
                if r != mp.rotation and r not in ranked:
                    ranked.append(r)
            top_rots[mp.member] = ranked[:5]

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
        seen_keys = {self._normalize(plan).canonical_key()}
        batch_plans: List[RotationPlan] = []
        for _, idx_a, idx_b, rot_a, rot_b in scored_pairs:
            mp_a = plan.members[idx_a]
            mp_b = plan.members[idx_b]
            acts_a = {k: v for k, v in mp_a.actions.items() if _is_action_locked(lock, mp_a.member, k)}
            acts_b = {k: v for k, v in mp_b.actions.items() if _is_action_locked(lock, mp_b.member, k)}
            p1 = plan.with_member(idx_a, replace(mp_a, rotation=rot_a, actions=acts_a))
            p2 = self._normalize(p1.with_member(idx_b, replace(mp_b, rotation=rot_b, actions=acts_b)))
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
        eval_pairs = self.evaluate_batch(
            batch_plans,
            tighten_from=ref_best,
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
        """基于能量溢出归因与事件优先级时间线构造全波次延大锚点候选（遵守 PlanLock）。"""
        if not plan.members or max_ult_idx < 1:
            return []
        lock = plan.lock
        r_ctx = self._analyze_replay_context(plan, replay)
        wave_count = r_ctx["wave_count"] if replay is not None else 2
        wave_end_av: Dict[int, float] = r_ctx["wave_end_av"]
        obs_ults: Dict[str, int] = r_ctx["obs_ults"]
        dmg_by_owner = getattr(replay, "damage_by_owner", {}) or {} if replay is not None else {}

        ult_av_map: Dict[Tuple[str, int], Tuple[float, int, int]] = {
            (actor, u_i): (u_av, u_w, u_seq)
            for _, actor, u_i, u_av, u_w, _, _, _, _, u_seq in r_ctx["ult_events"]
        }
        ult_overflow_targets: Dict[Tuple[str, int], List[Tuple[str, float]]] = r_ctx["ult_overflow_targets"]
        timeline_events: List[Dict[str, Any]] = r_ctx["timeline_events"]

        # 全模式、全波次转换 w -> w+1：合成「波尾单人/多人联合留大进下一波」候选（Wave 2 优先以兼容混沌测试）
        joint_wave_hold_cands: List[RotationPlan] = []
        if replay is not None and wave_count >= 2:
            for src_wave in range(1, wave_count):
                nxt_wave = src_wave + 1
                w_end_av = float(wave_end_av.get(src_wave, 0.0))
                late_threshold = max(0.0, w_end_av - 70.0) if w_end_av > 0.0 else 0.0
                late_w_ults: List[Tuple[int, str, int, float]] = []
                fallback_w_ults: List[Tuple[int, str, int, float]] = []
                for m_idx, mp in enumerate(plan.members):
                    start_u = (lock.locked_ults(mp.member) if lock is not None else 0) + 1
                    w_casts = [
                        (u_i, u_av)
                        for (actor_name, u_i), (u_av, u_w, _) in ult_av_map.items()
                        if actor_name == mp.member and u_w == src_wave and start_u <= u_i <= int(max_ult_idx)
                    ]
                    if not w_casts:
                        continue
                    last_u_i, last_u_av = max(w_casts, key=lambda kv: (kv[1], kv[0]))
                    fallback_w_ults.append((m_idx, mp.member, last_u_i, last_u_av))
                    if last_u_av >= late_threshold:
                        late_w_ults.append((m_idx, mp.member, last_u_i, last_u_av))

                hold_pool = late_w_ults if len(late_w_ults) >= 2 else fallback_w_ults
                hold_pool_sorted = sorted(
                    hold_pool,
                    key=lambda item: (-float(dmg_by_owner.get(item[1], 0.0)), -item[3], item[0]),
                )
                if len(hold_pool_sorted) >= 2:
                    all_hold = plan
                    for m_idx, _, u_i, _ in hold_pool_sorted:
                        cur_mp = all_hold.members[m_idx]
                        new_d = dict(cur_mp.ult_delays)
                        new_d[u_i] = UltAnchor(window=UltWindow.WAVE_START.value, wave=nxt_wave)
                        all_hold = all_hold.with_member(m_idx, replace(cur_mp, ult_delays=new_d))
                    joint_wave_hold_cands.append(all_hold)

                    for a_pos in range(len(hold_pool_sorted)):
                        for b_pos in range(a_pos + 1, len(hold_pool_sorted)):
                            m_a, name_a, u_a, _ = hold_pool_sorted[a_pos]
                            m_b, name_b, u_b, _ = hold_pool_sorted[b_pos]
                            p_pair = plan
                            mp_a = p_pair.members[m_a]
                            d_a = dict(mp_a.ult_delays)
                            d_a[u_a] = UltAnchor(window=UltWindow.WAVE_START.value, wave=nxt_wave)
                            p_pair = p_pair.with_member(m_a, replace(mp_a, ult_delays=d_a))
                            mp_b = p_pair.members[m_b]
                            d_b = dict(mp_b.ult_delays)
                            d_b[u_b] = UltAnchor(window=UltWindow.WAVE_START.value, wave=nxt_wave)
                            p_pair = p_pair.with_member(m_b, replace(mp_b, ult_delays=d_b))
                            joint_wave_hold_cands.append(p_pair)

                            p_combo = plan
                            mp_b2 = p_combo.members[m_b]
                            db2 = dict(mp_b2.ult_delays)
                            db2[u_b] = UltAnchor(window=UltWindow.WAVE_START.value, wave=nxt_wave)
                            p_combo = p_combo.with_member(m_b, replace(mp_b2, ult_delays=db2))
                            mp_a2 = p_combo.members[m_a]
                            da2 = dict(mp_a2.ult_delays)
                            da2[u_a] = UltAnchor(window=UltWindow.AFTER_ULTIMATE.value, actor=name_b, wave=nxt_wave)
                            p_combo = p_combo.with_member(m_a, replace(mp_a2, ult_delays=da2))
                            joint_wave_hold_cands.append(p_combo)

        buckets: List[List[RotationPlan]] = []
        for m_idx, mp in enumerate(plan.members):
            obs_u = obs_ults.get(mp.member, max_ult_idx) if replay is not None else max_ult_idx
            cap_u = min(max(1, int(obs_u)), int(max_ult_idx))
            start_u = (lock.locked_ults(mp.member) if lock is not None else 0) + 1
            if start_u > cap_u:
                continue
            other_members = [m.member for m in plan.members if m.member != mp.member]
            m_cands: List[RotationPlan] = []

            unlocked_delays = [u for u in mp.ult_delays if not _is_ult_locked(lock, mp.member, u)]
            if len(unlocked_delays) >= 2:
                kept_d = {u: v for u, v in mp.ult_delays.items() if _is_ult_locked(lock, mp.member, u)}
                m_cands.append(plan.with_member(m_idx, replace(mp, ult_delays=kept_d)))

            for ult_idx in range(start_u, cap_u + 1):
                if ult_idx in mp.ult_delays:
                    cleared_d = dict(mp.ult_delays)
                    cleared_d.pop(ult_idx, None)
                    m_cands.append(plan.with_member(m_idx, replace(mp, ult_delays=cleared_d)))

                anchors: List[UltAnchor] = []
                u_info = ult_av_map.get((mp.member, ult_idx))

                if replay is not None and u_info is not None:
                    u_av, u_wave, u_seq = u_info
                    scored_anchors: List[Tuple[int, float, int, UltAnchor]] = []
                    order_counter = 0

                    def _push_scored(tier: int, av_dist: float, anch_obj: UltAnchor) -> None:
                        nonlocal order_counter
                        order_counter += 1
                        scored_anchors.append((int(tier), round(float(av_dist), 4), order_counter, anch_obj))

                    sub_events = [
                        ev for ev in timeline_events if int(ev["seq"]) > int(u_seq) and float(ev["av"]) - u_av <= 180.0
                    ]

                    # Tier 0: 能量溢出引导延大（推迟到溢出队友释放终结技后）
                    for ovf_ally, _ in ult_overflow_targets.get((mp.member, ult_idx), ()):
                        nxt_ally_ult = next(
                            (
                                ev
                                for ev in sub_events
                                if not ev["is_enemy"] and ev["actor"] == ovf_ally and ev["cls_kind"] == "ult"
                            ),
                            None,
                        )
                        if nxt_ally_ult is not None:
                            _push_scored(
                                0,
                                max(0.0, float(nxt_ally_ult["av"]) - u_av),
                                UltAnchor(
                                    window=UltWindow.AFTER_ULTIMATE.value,
                                    actor=ovf_ally,
                                    action=nxt_ally_ult["idx"],
                                ),
                            )
                        else:
                            _push_scored(0, 1.0, UltAnchor(window=UltWindow.AFTER_ULTIMATE.value, actor=ovf_ally, action=None))
                            _push_scored(0, 2.0, UltAnchor(window=UltWindow.AFTER_ACTION.value, actor=ovf_ally, action=None))

                    # Tier 0: 切波窗口
                    if wave_count >= 2 and u_wave < wave_count:
                        w_dist = max(0.0, float(wave_end_av.get(u_wave, u_av)) - u_av)
                        _push_scored(0, w_dist, UltAnchor(window=UltWindow.WAVE_START.value, wave=u_wave + 1))

                    # Tier 0~3: 基于真实时间线关键事件打分排序
                    self_next_cnt = 0
                    for ev in sub_events:
                        av_d = max(0.0, float(ev["av"]) - u_av)
                        ev_actor = str(ev["actor"])
                        ev_cls = ev["cls_kind"]
                        ev_idx = ev["idx"]
                        ev_wave = int(ev["wave"])

                        if ev["triggered_break"] or ev["triggered_phase"]:
                            if not ev["is_enemy"] and ev_cls == "ult" and ev_actor != mp.member:
                                _push_scored(0, av_d, UltAnchor(window=UltWindow.AFTER_ULTIMATE.value, actor=ev_actor, action=ev_idx))
                            elif not ev["is_enemy"] and ev_cls in ("skill", "basic"):
                                _push_scored(0, av_d, UltAnchor(window=UltWindow.AFTER_ACTION.value, actor=ev_actor, action=ev_idx))
                            elif ev["is_enemy"]:
                                _push_scored(0, av_d, UltAnchor(window=UltWindow.AFTER_ACTION.value, actor="boss", action=None, wave=ev_wave))

                        if not ev["is_enemy"] and ev_actor != mp.member:
                            if ev_cls == "ult":
                                _push_scored(1, av_d, UltAnchor(window=UltWindow.AFTER_ULTIMATE.value, actor=ev_actor, action=ev_idx))
                            elif ev_cls == "skill" and float(ev["damage"]) <= 1e-6:
                                _push_scored(1, av_d, UltAnchor(window=UltWindow.AFTER_ACTION.value, actor=ev_actor, action=ev_idx))

                        if ev["triggered_kill"] or ev["is_cycle_boundary"]:
                            if not ev["is_enemy"] and ev_cls == "ult" and ev_actor != mp.member:
                                _push_scored(2, av_d, UltAnchor(window=UltWindow.AFTER_ULTIMATE.value, actor=ev_actor, action=ev_idx))
                            elif not ev["is_enemy"] and ev_cls in ("skill", "basic"):
                                _push_scored(2, av_d, UltAnchor(window=UltWindow.AFTER_ACTION.value, actor=ev_actor, action=ev_idx))

                        if not ev["is_enemy"] and ev_actor == mp.member and ev_cls in ("skill", "basic") and self_next_cnt < 1:
                            self_next_cnt += 1
                            _push_scored(2, av_d, UltAnchor(window=UltWindow.PRE_TURN_END.value, actor=mp.member, action=ev_idx))
                            _push_scored(2, av_d + 0.1, UltAnchor(window=UltWindow.TURN_END.value, actor=mp.member, action=ev_idx))

                        if av_d <= 120.0 and not ev["is_enemy"] and ev_actor != mp.member and ev_cls in ("skill", "basic"):
                            _push_scored(3, av_d, UltAnchor(window=UltWindow.TURN_BEGIN.value, actor=ev_actor, action=ev_idx))
                            _push_scored(3, av_d + 0.05, UltAnchor(window=UltWindow.AFTER_ACTION.value, actor=ev_actor, action=ev_idx))

                    if wave_count >= 2 and u_wave < wave_count:
                        w_dist = max(0.0, float(wave_end_av.get(u_wave, u_av)) - u_av) + 1.0
                        _push_scored(3, w_dist, UltAnchor(window=UltWindow.AFTER_ACTION.value, wave=u_wave + 1))

                    # Boss 锚点必须显式保持 action=None（敌方不累计数人回合计数）
                    _push_scored(3, 50.0, UltAnchor(window=UltWindow.AFTER_ACTION.value, actor="boss", action=None))
                    if ult_idx == cap_u:
                        _push_scored(3, 999.0, UltAnchor(hold_never=True))

                    scored_anchors.sort(key=lambda item: (item[0], item[1], item[2]))
                    seen_anch: Set[Tuple[Tuple[str, Any], ...]] = set()
                    cur_anch = mp.ult_delays.get(ult_idx)
                    if cur_anch is not None:
                        seen_anch.add(tuple(sorted(cur_anch.to_canonical_dict().items())))
                    for _, _, _, anch_obj in scored_anchors:
                        akey = tuple(sorted(anch_obj.to_canonical_dict().items()))
                        if akey in seen_anch:
                            continue
                        seen_anch.add(akey)
                        anchors.append(anch_obj)
                        if len(anchors) >= 6:
                            break
                else:
                    if wave_count >= 2:
                        anchors.append(UltAnchor(window=UltWindow.WAVE_START.value, wave=2))
                        anchors.append(UltAnchor(window=UltWindow.AFTER_ACTION.value, wave=2))
                    if other_members:
                        anchors.append(
                            UltAnchor(window=UltWindow.AFTER_ACTION.value, actor=other_members[0], action=max(1, ult_idx))
                        )
                    if ult_idx == cap_u:
                        anchors.append(UltAnchor(hold_never=True))
                    anchors.append(UltAnchor(window=UltWindow.AFTER_ACTION.value, actor="boss", action=None))

                for anch in anchors:
                    new_d = dict(mp.ult_delays)
                    new_d[ult_idx] = anch
                    m_cands.append(plan.with_member(m_idx, replace(mp, ult_delays=new_d)))
            if m_cands:
                buckets.append(m_cands)

        out: List[RotationPlan] = []
        seen = {self._normalize(plan).canonical_key()}
        for jcand in joint_wave_hold_cands:
            nc = self._normalize(jcand)
            ck = nc.canonical_key()
            if ck not in seen:
                seen.add(ck)
                out.append(nc)
        max_len = max((len(b) for b in buckets), default=0)
        for i in range(max_len):
            for b in buckets:
                if i < len(b):
                    cand = self._normalize(b[i])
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
        """提取 SP 守恒的成对换点候选（A 第 tA 动 E->A 且 B 第 tB 动 A->E；兼顾跨波前攒后发）。"""
        if max_pairs <= 0 or len(plan.members) < 2 or max_action_idx < 1:
            return []
        lock = plan.lock
        member_idx_map = {mp.member: idx for idx, mp in enumerate(plan.members)}
        skill_turns: List[Tuple[str, int, float, int]] = []
        basic_turns: List[Tuple[str, int, float, int]] = []

        r_ctx = self._analyze_replay_context(plan, replay)
        if replay is not None and r_ctx["turn_events"]:
            for _, actor, t_i, tok, av, wave, _, _, _, _, _ in r_ctx["turn_events"]:
                if t_i > max_action_idx or _is_action_locked(lock, actor, t_i):
                    continue
                if tok == "skill":
                    skill_turns.append((actor, t_i, float(av), int(wave)))
                else:
                    basic_turns.append((actor, t_i, float(av), int(wave)))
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

        cross_wave_pairs: List[Tuple[Tuple[int, float, float, int, int], str, int, str, int]] = []
        if replay is not None and (self.scoring_mode == "moc_cycle" or r_ctx["wave_count"] >= 2):
            for m_a, t_a, av_a, w_a in skill_turns:
                for m_b, t_b, av_b, w_b in basic_turns:
                    if w_b > w_a and not (m_a == m_b and t_a == t_b):
                        cross_wave_pairs.append(((-w_b + w_a, -av_a, av_b, t_a, t_b), m_a, t_a, m_b, t_b))
            cross_wave_pairs.sort(key=lambda item: item[0])

        seen = {self._normalize(plan).canonical_key()}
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

    def _extract_target_candidates(
        self,
        plan: RotationPlan,
        replay: Optional[BattleResult],
        *,
        max_action_idx: int,
        max_ult_idx: int,
        max_candidates: int = 40,
    ) -> List[RotationPlan]:
        """构造全局/队友/分波次批量/逐动敌方与单体的多维换靶候选（遵守 PlanLock 且忽略 AoE/纯自身动作）。"""
        if max_candidates <= 0 or not plan.members:
            return []

        lock = plan.lock
        team_names = [mp.member for mp in plan.members]
        r_ctx = self._analyze_replay_context(plan, replay)
        dmg_share: Dict[str, float] = r_ctx["damage_share"]
        ally_tgt_members = {
            m
            for m in r_ctx["ally_target_members"]
            if m not in self._insensitive_ally_target_members
            or ((mp_ref := plan.get_member(m)) is not None and mp_ref.default_target is not None)
        }

        # 1. 全局集火与全员单保类 default_target 候选（按伤害占比降序排列队友）
        global_cands: List[RotationPlan] = [
            replace(plan, aim=aim_cand) for aim_cand in _AIM_CANDIDATES if aim_cand != plan.aim
        ]
        ally_by_dmg = sorted(
            team_names,
            key=lambda nm: (-float(dmg_share.get(nm, 0.0)), team_names.index(nm)),
        )
        support_default_cands: List[RotationPlan] = []
        for m_idx, mp in enumerate(plan.members):
            if (mp.member in ally_tgt_members) or (mp.default_target is not None and mp.default_target in team_names):
                if lock is None or lock.locked_actions(mp.member) == 0:
                    for ally_name in ally_by_dmg:
                        if ally_name != mp.member and ally_name != mp.default_target:
                            support_default_cands.append(
                                plan.with_member(m_idx, replace(mp, default_target=ally_name))
                            )

        # 2. 基于回放上下文构造波次批量、逐动单保与逐动敌方换靶候选
        ally_action_buckets: Dict[Tuple[int, str], List[RotationPlan]] = {}
        enemy_slot_records: List[Tuple[float, int, int, str, int, int, int, str]] = []
        wave_enemy_turns: Dict[int, List[Tuple[int, int, float]]] = {}

        for m_idx, actor, u_i, _, cur_wave, scope, eff_enemy_cnt, dmg_val, cur_primary, seq_val in r_ctx["ult_events"]:
            mp = plan.members[m_idx]
            if u_i <= max_ult_idx and not _is_ult_locked(lock, actor, u_i):
                if scope == "single_ally" and (actor in ally_tgt_members):
                    cur_set = mp.ult_targets.get(u_i) or cur_primary
                    bucket = ally_action_buckets.setdefault((cur_wave, actor), [])
                    for ally_name in ally_by_dmg:
                        if ally_name != actor and ally_name != cur_set:
                            new_ut = dict(mp.ult_targets)
                            new_ut[u_i] = ally_name
                            bucket.append(plan.with_member(m_idx, replace(mp, ult_targets=new_ut)))
                elif scope in ("single_enemy", "blast") and eff_enemy_cnt >= 2:
                    enemy_slot_records.append(
                        (dmg_val, cur_wave, m_idx, "ult", u_i, eff_enemy_cnt, seq_val, cur_primary)
                    )

        for m_idx, actor, t_i, _, _, cur_wave, scope, eff_enemy_cnt, dmg_val, cur_primary, seq_val in r_ctx["turn_events"]:
            mp = plan.members[m_idx]
            if t_i <= max_action_idx and not _is_action_locked(lock, actor, t_i):
                if scope == "single_ally" and (actor in ally_tgt_members):
                    cur_set = mp.targets.get(t_i) or cur_primary
                    bucket = ally_action_buckets.setdefault((cur_wave, actor), [])
                    for ally_name in ally_by_dmg:
                        if ally_name != actor and ally_name != cur_set:
                            new_t = dict(mp.targets)
                            new_t[t_i] = ally_name
                            bucket.append(plan.with_member(m_idx, replace(mp, targets=new_t)))
                elif scope in ("single_enemy", "blast") and eff_enemy_cnt >= 2:
                    enemy_slot_records.append(
                        (dmg_val, cur_wave, m_idx, "action", t_i, eff_enemy_cnt, seq_val, cur_primary)
                    )
                    wave_enemy_turns.setdefault(cur_wave, []).append((m_idx, t_i, dmg_val))

        # 分波次批量目标策略（一次将第 w 波的全部多怪动次切为 center / adds / unbroken / boss 等）
        wave_batch_cands: List[RotationPlan] = []
        for cur_wave in sorted(wave_enemy_turns.keys()):
            items = wave_enemy_turns[cur_wave]
            if len(items) < 2:
                continue
            by_m_dmg: Dict[int, Tuple[float, List[int]]] = {}
            for m_idx, t_i, d_v in items:
                prev_d, prev_ts = by_m_dmg.get(m_idx, (0.0, []))
                prev_ts.append(t_i)
                by_m_dmg[m_idx] = (prev_d + d_v, prev_ts)
            top_m_idx = max(by_m_dmg.keys(), key=lambda idx: (by_m_dmg[idx][0], -idx))

            for strat in _ENEMY_ACTION_TARGET_STRATEGIES:
                if strat == plan.aim:
                    continue
                p_wave = plan
                for m_idx, t_i, _ in items:
                    cur_mp = p_wave.members[m_idx]
                    nt = dict(cur_mp.targets)
                    nt[t_i] = strat
                    p_wave = p_wave.with_member(m_idx, replace(cur_mp, targets=nt))
                wave_batch_cands.append(p_wave)

                top_ts = by_m_dmg[top_m_idx][1]
                if len(top_ts) >= 2 and len(by_m_dmg) >= 2:
                    cur_mp = plan.members[top_m_idx]
                    nt = dict(cur_mp.targets)
                    for t_i in top_ts:
                        nt[t_i] = strat
                    wave_batch_cands.append(plan.with_member(top_m_idx, replace(cur_mp, targets=nt)))

        # 按 (wave, member) 分组并优先高伤害动次，跨波次与角色均衡交错出候选
        by_wm: Dict[Tuple[int, int], List[Tuple[float, int, int, str, int, int, int, str]]] = {}
        for item in enemy_slot_records:
            by_wm.setdefault((item[1], item[2]), []).append(item)
        for lst in by_wm.values():
            lst.sort(key=lambda x: (-x[0], x[6]))

        wm_keys = sorted(by_wm.keys())
        interleaved_slots: List[Tuple[float, int, int, str, int, int, int, str]] = []
        max_wm = max((len(v) for v in by_wm.values()), default=0)
        for rank_i in range(max_wm):
            for wk in wm_keys:
                if rank_i < len(by_wm[wk]):
                    interleaved_slots.append(by_wm[wk][rank_i])

        enemy_action_buckets: List[List[RotationPlan]] = []
        for _, _, m_idx, kind, idx_num, eff_enemy_cnt, _, _ in interleaved_slots:
            mp = plan.members[m_idx]
            cur_map = mp.ult_targets if kind == "ult" else mp.targets
            cur_val = cur_map.get(idx_num)
            slot_specs = [f"slot:{s_i}" for s_i in range(min(int(eff_enemy_cnt), 5))]
            cand_specs: List[str] = []
            for spec in (*_ENEMY_ACTION_TARGET_STRATEGIES, *slot_specs):
                if spec != cur_val and spec not in cand_specs:
                    cand_specs.append(spec)
            bucket_plans: List[RotationPlan] = []
            for spec in cand_specs:
                if kind == "ult":
                    new_ut = dict(mp.ult_targets)
                    new_ut[idx_num] = spec
                    bucket_plans.append(plan.with_member(m_idx, replace(mp, ult_targets=new_ut)))
                else:
                    new_t = dict(mp.targets)
                    new_t[idx_num] = spec
                    bucket_plans.append(plan.with_member(m_idx, replace(mp, targets=new_t)))
            if bucket_plans:
                enemy_action_buckets.append(bucket_plans)

        ally_flat: List[RotationPlan] = []
        ally_bucket_list = [ally_action_buckets[k] for k in sorted(ally_action_buckets.keys())]
        max_al = max((len(b) for b in ally_bucket_list), default=0)
        for i in range(max_al):
            for b in ally_bucket_list:
                if i < len(b):
                    ally_flat.append(b[i])

        enemy_flat: List[RotationPlan] = []
        max_en = max((len(b) for b in enemy_action_buckets), default=0)
        for i in range(max_en):
            for b in enemy_action_buckets:
                if i < len(b):
                    enemy_flat.append(b[i])

        ordered_pool: List[RotationPlan] = [*global_cands, *support_default_cands, *wave_batch_cands]
        ei = 0
        ai = 0
        while ei < len(enemy_flat) or ai < len(ally_flat):
            for _ in range(3):
                if ei < len(enemy_flat):
                    ordered_pool.append(enemy_flat[ei])
                    ei += 1
            if ai < len(ally_flat):
                ordered_pool.append(ally_flat[ai])
                ai += 1

        seen = {self._normalize(plan).canonical_key()}
        out: List[RotationPlan] = []
        for raw_cand in ordered_pool:
            cand = self._normalize(raw_cand)
            ck = cand.canonical_key()
            if ck in seen:
                continue
            seen.add(ck)
            out.append(cand)
            if len(out) >= int(max_candidates):
                break
        return out

    def _sweep_action_flips_and_guided_pairs(
        self,
        plan: RotationPlan,
        current_out: SearchOutcome,
        replay: Optional[BattleResult],
        *,
        max_action_idx: int,
        budget: int,
        cancel_check: Optional[Callable[[], bool]] = None,
    ) -> Tuple[RotationPlan, SearchOutcome, List[SearchCandidate]]:
        """穷举真实观测到的全部未锁定单动翻转，并基于单动敏感度排序合成 SP 守恒双动互补换点。"""
        if budget <= 0 or not plan.members or max_action_idx < 1:
            return plan, current_out, []

        lock = plan.lock
        r_ctx = self._analyze_replay_context(plan, replay)
        turns_by_m: Dict[int, List[Tuple[int, str, float, int]]] = {}

        if replay is not None and r_ctx["turn_events"]:
            for m_idx, actor, t_i, tok, av, wave, _, _, _, _, _ in r_ctx["turn_events"]:
                if t_i > int(max_action_idx) or _is_action_locked(lock, actor, t_i):
                    continue
                turns_by_m.setdefault(m_idx, []).append((t_i, tok, float(av), int(wave)))
        else:
            for m_idx, mp in enumerate(plan.members):
                cycle = rotation_to_cycle(mp.rotation, fallback="EAA")
                start_t = (lock.locked_actions(mp.member) if lock is not None else 0) + 1
                for t_i in range(start_t, int(max_action_idx) + 1):
                    tok = mp.actions.get(t_i)
                    if tok is None:
                        tok = "skill" if cycle[(t_i - 1) % len(cycle)] == "E" else "basic"
                    turns_by_m.setdefault(m_idx, []).append((t_i, tok, float(t_i) * 100.0, 1))

        interleaved_turns: List[Tuple[int, int, str, float, int]] = []
        m_keys = sorted(turns_by_m.keys())
        max_t = max((len(v) for v in turns_by_m.values()), default=0)
        for pos in range(max_t):
            for m_idx in m_keys:
                lst = turns_by_m[m_idx]
                if pos < len(lst):
                    t_i, tok, av, wave = lst[pos]
                    interleaved_turns.append((m_idx, t_i, tok, av, wave))

        if not interleaved_turns:
            return plan, current_out, []

        total_one = len(interleaved_turns)
        budget_one = total_one if int(budget) >= total_one + 6 else max(4, int(int(budget) * 0.65))
        budget_one = min(int(budget), budget_one)

        base_norm = self._normalize(plan)
        seen = {base_norm.canonical_key()}
        one_flip_plans: List[RotationPlan] = []
        meta_by_key: Dict[str, Tuple[int, int, str, float, int]] = {}

        for m_idx, t_i, tok, av, wave in interleaved_turns:
            mp = plan.members[m_idx]
            new_tok = "basic" if tok == "skill" else "skill"
            acts = dict(mp.actions)
            acts[t_i] = new_tok
            cand = self._normalize(plan.with_member(m_idx, replace(mp, actions=acts)))
            ck = cand.canonical_key()
            if ck in seen:
                continue
            seen.add(ck)
            one_flip_plans.append(cand)
            meta_by_key[ck] = (m_idx, t_i, tok, av, wave)
            if len(one_flip_plans) >= budget_one:
                break

        best_plan, best_out = plan, current_out
        recorded: List[SearchCandidate] = []
        donors: List[Tuple[SearchOutcome, int, int, float, int]] = []
        recipients: List[Tuple[SearchOutcome, int, int, float, int]] = []

        if one_flip_plans and (cancel_check is None or not cancel_check()):
            eval_one = self.evaluate_batch(
                one_flip_plans,
                tighten_from=best_out,
                cancel_check=cancel_check,
            )
            for idx, (cand_p, cand_out) in enumerate(eval_one):
                recorded.append(SearchCandidate(plan=cand_p, outcome=cand_out, lane=idx, phase="action_sweep"))
                meta = meta_by_key.get(cand_p.canonical_key())
                if meta is not None:
                    m_idx, t_i, orig_tok, av, wave = meta
                    item = (cand_out, m_idx, t_i, av, wave)
                    if orig_tok == "skill":
                        donors.append(item)
                    else:
                        recipients.append(item)
                if compare_outcomes(cand_out, best_out, scoring_mode=self.scoring_mode) < 0:
                    best_plan, best_out = cand_p, cand_out

        # Pass B：交错评估「SP 守恒 2-flip（2:1 优先）」与「同人连发突破点 / 时序相邻 2-flip」
        rem_budget = max(0, int(budget) - len(one_flip_plans))
        if rem_budget > 0 and len(interleaved_turns) >= 2 and (cancel_check is None or not cancel_check()):
            sp_neutral_specs: List[Tuple[Tuple[int, int, str], Tuple[int, int, str]]] = []
            if donors and recipients:
                donors.sort(key=lambda x: x[0].sort_key(scoring_mode=self.scoring_mode))
                recipients.sort(key=lambda x: x[0].sort_key(scoring_mode=self.scoring_mode))
                top_d = donors[:6]
                top_r = recipients[:6]
                scored_2flips: List[Tuple[Tuple[int, float, int], int, int, int, int]] = []
                for rank_d, (_, m_d, t_d, av_d, w_d) in enumerate(top_d):
                    for rank_r, (_, m_r, t_r, av_r, w_r) in enumerate(top_r):
                        if m_d == m_r and t_d == t_r:
                            continue
                        causal_order = 0 if (w_d <= w_r and av_d <= av_r + 120.0) else 1
                        scored_2flips.append(((causal_order, round(abs(av_r - av_d), 2), rank_d + rank_r), m_d, t_d, m_r, t_r))
                scored_2flips.sort(key=lambda x: x[0])
                for _, m_d, t_d, m_r, t_r in scored_2flips:
                    sp_neutral_specs.append(((m_d, t_d, "basic"), (m_r, t_r, "skill")))

            basic_double_specs: List[Tuple[Tuple[int, int, str], Tuple[int, int, str]]] = []
            skill_double_specs: List[Tuple[Tuple[int, int, str], Tuple[int, int, str]]] = []
            for m_idx in m_keys:
                m_turns = turns_by_m.get(m_idx, ())
                for pos in range(len(m_turns) - 1):
                    t_a, tok_a, _, _ = m_turns[pos]
                    t_b, tok_b, _, _ = m_turns[pos + 1]
                    if tok_a == tok_b:
                        if tok_a == "basic":
                            basic_double_specs.append(((m_idx, t_a, "skill"), (m_idx, t_b, "skill")))
                        else:
                            skill_double_specs.append(((m_idx, t_a, "basic"), (m_idx, t_b, "basic")))

            chrono_turns = sorted(interleaved_turns, key=lambda x: (x[3], x[4], x[1], x[0]))
            chrono_adj_specs: List[Tuple[Tuple[int, int, str], Tuple[int, int, str]]] = []
            for pos in range(len(chrono_turns) - 1):
                m1, t1, tok1, _, _ = chrono_turns[pos]
                m2, t2, tok2, _, _ = chrono_turns[pos + 1]
                if not (m1 == m2 and t1 == t2):
                    nt1 = "basic" if tok1 == "skill" else "skill"
                    nt2 = "basic" if tok2 == "skill" else "skill"
                    chrono_adj_specs.append(((m1, t1, nt1), (m2, t2, nt2)))

            breakpoint_adj_specs: List[Tuple[Tuple[int, int, str], Tuple[int, int, str]]] = []
            b2_pools = [p_list for p_list in (basic_double_specs, skill_double_specs, chrono_adj_specs) if p_list]
            max_b2 = max((len(p_list) for p_list in b2_pools), default=0)
            for idx_b2 in range(max_b2):
                for p_list in b2_pools:
                    if idx_b2 < len(p_list):
                        breakpoint_adj_specs.append(p_list[idx_b2])

            combined_specs: List[Tuple[Tuple[int, int, str], Tuple[int, int, str]]] = []
            i_sp = 0
            i_bp = 0
            while i_sp < len(sp_neutral_specs) or i_bp < len(breakpoint_adj_specs):
                for _ in range(2):
                    if i_sp < len(sp_neutral_specs):
                        combined_specs.append(sp_neutral_specs[i_sp])
                        i_sp += 1
                if i_bp < len(breakpoint_adj_specs):
                    combined_specs.append(breakpoint_adj_specs[i_bp])
                    i_bp += 1

            two_flip_plans: List[RotationPlan] = []
            bases_for_2flip = [plan] if best_plan.canonical_key() == plan.canonical_key() else [plan, best_plan]
            for base_src in bases_for_2flip:
                for (m1, t1, nt1), (m2, t2, nt2) in combined_specs:
                    cur = base_src
                    if m1 == m2:
                        mp_same = cur.members[m1]
                        acts_same = dict(mp_same.actions)
                        acts_same[t1] = nt1
                        acts_same[t2] = nt2
                        cur = self._normalize(cur.with_member(m1, replace(mp_same, actions=acts_same)))
                    else:
                        mp1 = cur.members[m1]
                        acts1 = dict(mp1.actions)
                        acts1[t1] = nt1
                        cur = cur.with_member(m1, replace(mp1, actions=acts1))
                        mp2 = cur.members[m2]
                        acts2 = dict(mp2.actions)
                        acts2[t2] = nt2
                        cur = self._normalize(cur.with_member(m2, replace(mp2, actions=acts2)))
                    ck = cur.canonical_key()
                    if ck in seen:
                        continue
                    seen.add(ck)
                    two_flip_plans.append(cur)
                    if len(two_flip_plans) >= rem_budget:
                        break
                if len(two_flip_plans) >= rem_budget:
                    break

            if two_flip_plans:
                eval_two = self.evaluate_batch(
                    two_flip_plans,
                    tighten_from=best_out,
                    cancel_check=cancel_check,
                )
                for idx, (cand_p, cand_out) in enumerate(eval_two):
                    recorded.append(
                        SearchCandidate(plan=cand_p, outcome=cand_out, lane=len(one_flip_plans) + idx, phase="action_2flip")
                    )
                    if compare_outcomes(cand_out, best_out, scoring_mode=self.scoring_mode) < 0:
                        best_plan, best_out = cand_p, cand_out

        return best_plan, best_out, recorded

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
        obs_turns: Optional[Mapping[str, int]] = None,
        obs_ults: Optional[Mapping[str, int]] = None,
        ally_target_members: Optional[Sequence[str]] = None,
        cancel_check: Optional[Callable[[], bool]] = None,
        round_callback: Optional[Callable[[int, int, SearchOutcome], None]] = None,
    ) -> Tuple[List[SearchCandidate], int]:
        """多路同步并行随机/复合扰动探索：基于观测边界变异并在多路间动态收紧全局早停上界。"""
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
                    steps_n = 2 if rngs[l_idx].random() < 0.30 else 1
                    trial = anchor
                    for _s in range(steps_n):
                        trial = self._mutate_plan(
                            trial,
                            rngs[l_idx],
                            max_action_idx=max_action_idx,
                            max_ult_idx=max_ult_idx,
                            obs_turns=obs_turns,
                            obs_ults=obs_ults,
                            ally_target_members=ally_target_members,
                        )
                    if trial.canonical_key() != anchor.canonical_key():
                        cand = trial
                        break
                if cand is not None:
                    wave_cands.append((l_idx, cand))

            if wave_cands:
                eval_res = self.evaluate_batch(
                    [c for _, c in wave_cands],
                    tighten_from=g_best,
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
        obs_turns: Optional[Mapping[str, int]] = None,
        obs_ults: Optional[Mapping[str, int]] = None,
        ally_target_members: Optional[Sequence[str]] = None,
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
            steps_n = 2 if lane_rng.random() < 0.30 else 1
            cand_plan = anchor_plan
            for _s in range(steps_n):
                cand_plan = self._mutate_plan(
                    cand_plan,
                    lane_rng,
                    max_action_idx=max_action_idx,
                    max_ult_idx=max_ult_idx,
                    obs_turns=obs_turns,
                    obs_ults=obs_ults,
                    ally_target_members=ally_target_members,
                )
            if cand_plan.canonical_key() == anchor_plan.canonical_key():
                continue
            ref_best = (
                best_out
                if (global_best is None or compare_outcomes(best_out, global_best, scoring_mode=self.scoring_mode) < 0)
                else global_best
            )
            es_av, es_moc, es_w_av = self._dynamic_stop_bounds(ref_best)
            es_down = self._dynamic_max_downed_bound(ref_best)
            cand_out = self.evaluate(
                cand_plan,
                early_stop_av=es_av,
                early_stop_moc_cycles=es_moc,
                early_stop_final_wave_av=es_w_av,
                early_stop_max_downed=es_down,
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
        max_passes: int = 4,
        max_evals: int = 24,
        max_action_idx: int = 6,
        max_ult_idx: int = 3,
        replay: Optional[BattleResult] = None,
        cancel_check: Optional[Callable[[], bool]] = None,
    ) -> Tuple[RotationPlan, SearchOutcome]:
        """对单个候选轴做最新回放驱动的多轮局部坐标下降精炼（单动/目标/循环/延大/配对，跳过已命中缓存劣解）。"""
        best_plan = self._normalize(plan)
        best_out = current_outcome if current_outcome is not None else self.evaluate(best_plan)
        lock = best_plan.lock
        eval_used = 0
        active_replay = replay
        last_replay_key = best_plan.canonical_key() if active_replay is not None else ""

        def _interleave(buckets: Sequence[Sequence[RotationPlan]]) -> List[RotationPlan]:
            out: List[RotationPlan] = []
            max_len = max((len(b) for b in buckets), default=0)
            for idx in range(max_len):
                for b in buckets:
                    if idx < len(b):
                        out.append(b[idx])
            return out

        for pass_idx in range(max(1, int(max_passes))):
            improved = False
            cur_key = best_plan.canonical_key()
            if self._custom_evaluator is None and (active_replay is None or cur_key != last_replay_key):
                active_replay = self._get_replay(best_plan)
                last_replay_key = cur_key

            r_ctx = self._analyze_replay_context(best_plan, active_replay)
            obs_turns: Dict[str, int] = r_ctx["obs_turns"]
            obs_ults: Dict[str, int] = r_ctx["obs_ults"]

            # 1. 多维集火目标切换
            aim_neighbors: List[RotationPlan] = [
                replace(best_plan, aim=aim_cand)
                for aim_cand in _AIM_CANDIDATES
                if aim_cand != best_plan.aim
            ]

            # 2. 按成员与类别分别构建真实观测边界内的邻域并轮流交错
            act_by_m: List[List[RotationPlan]] = []
            rot_by_m: List[List[RotationPlan]] = []
            ult_by_m: List[List[RotationPlan]] = []

            for m_idx, mp in enumerate(best_plan.members):
                m_rot: List[RotationPlan] = []
                if lock is None or lock.locked_actions(mp.member) == 0:
                    clean_acts = {
                        k: v
                        for k, v in mp.actions.items()
                        if _is_action_locked(lock, mp.member, k)
                    }
                    for rot in _COORDINATE_ROTATIONS:
                        if rot != mp.rotation:
                            m_rot.append(best_plan.with_member(m_idx, replace(mp, rotation=rot, actions=clean_acts)))
                rot_by_m.append(m_rot)

                m_act: List[RotationPlan] = []
                cap_act = min(int(max_action_idx), int(obs_turns[mp.member])) if (mp.member in obs_turns and int(obs_turns[mp.member]) > 0) else int(max_action_idx)
                start_act = (lock.locked_actions(mp.member) if lock is not None else 0) + 1
                for act_idx in range(start_act, cap_act + 1):
                    cur_tok = mp.actions.get(act_idx)
                    if cur_tok is None and mp.rotation is not None and self._custom_evaluator is None:
                        cyc = rotation_to_cycle(mp.rotation, fallback="EAA")
                        cur_tok = "skill" if cyc[(act_idx - 1) % len(cyc)] == "E" else "basic"
                    for tok in ("skill", "basic"):
                        if tok != cur_tok:
                            new_acts = dict(mp.actions)
                            new_acts[act_idx] = tok
                            m_act.append(best_plan.with_member(m_idx, replace(mp, actions=new_acts)))
                act_by_m.append(m_act)

                m_ult: List[RotationPlan] = []
                cap_ult = min(int(max_ult_idx), max(1, int(obs_ults[mp.member]))) if (mp.member in obs_ults and int(obs_ults[mp.member]) > 0) else int(max_ult_idx)
                start_ult = (lock.locked_ults(mp.member) if lock is not None else 0) + 1
                for ult_idx in range(start_ult, cap_ult + 1):
                    if ult_idx in mp.ult_delays:
                        new_d = dict(mp.ult_delays)
                        new_d.pop(ult_idx, None)
                        m_ult.append(best_plan.with_member(m_idx, replace(mp, ult_delays=new_d)))
                    for win in (UltWindow.TURN_BEGIN.value, UltWindow.AFTER_ULTIMATE.value, UltWindow.PRE_TURN_END.value):
                        new_d = dict(mp.ult_delays)
                        new_d[ult_idx] = UltAnchor(window=win)
                        m_ult.append(best_plan.with_member(m_idx, replace(mp, ult_delays=new_d)))
                ult_by_m.append(m_ult)

            uo_neighbors: List[RotationPlan] = []
            if len(best_plan.members) >= 2:
                t_names = [m.member for m in best_plan.members]
                if best_plan.ult_order is not None:
                    uo_neighbors.append(replace(best_plan, ult_order=None))
                base_uo = list(best_plan.ult_order) if best_plan.ult_order else list(t_names)
                for i in range(len(base_uo) - 1):
                    swapped = list(base_uo)
                    swapped[i], swapped[i + 1] = swapped[i + 1], swapped[i]
                    uo_neighbors.append(replace(best_plan, ult_order=tuple(swapped)))

            pacing_neighbors = (
                self._extract_pacing_candidates(best_plan, active_replay, max_ult_idx=max_ult_idx)[: max(12, max_evals // 2)]
                if max_evals >= 10
                else []
            )
            target_neighbors = self._extract_target_candidates(
                best_plan,
                active_replay,
                max_action_idx=max_action_idx,
                max_ult_idx=max_ult_idx,
                max_candidates=max(12, max_evals // 2),
            )
            paired_flips = (
                self._extract_paired_action_flips(best_plan, active_replay, max_action_idx=max_action_idx, max_pairs=16)
                if max_evals >= 10
                else []
            )

            neighbors = aim_neighbors + _interleave(
                [
                    _interleave(act_by_m),
                    pacing_neighbors,
                    target_neighbors,
                    _interleave(rot_by_m),
                    paired_flips,
                    _interleave(ult_by_m),
                    uo_neighbors,
                ]
            )

            seen_keys = {best_plan.canonical_key()}
            unique_neighbors: List[RotationPlan] = []
            b_av, b_moc, b_w_av, b_down = self._resolve_bounds(tighten_from=best_out)
            cached_winner: Optional[Tuple[RotationPlan, SearchOutcome]] = None
            for raw_cand in neighbors:
                cand = self._normalize(raw_cand)
                ck = cand.canonical_key()
                if ck in seen_keys:
                    continue
                seen_keys.add(ck)
                if self._custom_evaluator is None:
                    cached = self._cache_lookup(
                        ck,
                        b_av,
                        early_stop_moc_cycles=b_moc,
                        early_stop_final_wave_av=b_w_av,
                        early_stop_max_downed=b_down,
                    )
                    if cached is not None:
                        self.cache_hits += 1
                        if (
                            not cached.early_stopped
                            and compare_outcomes(cached, best_out, scoring_mode=self.scoring_mode) < 0
                        ):
                            if cached_winner is None or compare_outcomes(cached, cached_winner[1], scoring_mode=self.scoring_mode) < 0:
                                cached_winner = (cand, cached)
                        continue
                unique_neighbors.append(cand)

            if cached_winner is not None:
                best_plan, best_out = cached_winner
                improved = True
                continue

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
                    res_pairs = self.evaluate_batch(
                        chunk,
                        tighten_from=best_out,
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
                    es_down = self._dynamic_max_downed_bound(best_out)
                    cand_out = self.evaluate(
                        cand,
                        early_stop_av=es_av,
                        early_stop_moc_cycles=es_moc,
                        early_stop_final_wave_av=es_w_av,
                        early_stop_max_downed=es_down,
                    )
                    if compare_outcomes(cand_out, best_out, scoring_mode=self.scoring_mode) < 0:
                        best_plan, best_out = cand, cand_out
                        improved = True
                        break

            if not improved or eval_used >= max_evals:
                break

        return best_plan, best_out

    def _prune_unapplied_if_safe(
        self,
        plan: RotationPlan,
        out: SearchOutcome,
        replay: Optional[BattleResult],
    ) -> Tuple[RotationPlan, SearchOutcome]:
        """若完整回放检测到未实际触发/已失效的未锁定覆写，尝试一步剥离并确认战果不退化。"""
        if self._custom_evaluator is not None or replay is None:
            return plan, out
        unapplied = getattr(replay, "unapplied_overrides", ()) or ()
        if not unapplied:
            return plan, out
        cleaned = self._normalize(strip_overrides(plan, unapplied))
        if cleaned.canonical_key() == self._normalize(plan).canonical_key():
            return plan, out
        cleaned_out = self.evaluate(cleaned)
        if compare_outcomes(cleaned_out, out, scoring_mode=self.scoring_mode) <= 0:
            return cleaned, cleaned_out
        return plan, out

    def _try_compress_member_rotation(
        self,
        plan: RotationPlan,
        anchor_out: SearchOutcome,
        m_idx: int,
        fallback_rot: Optional[str],
        *,
        av_tolerance: float = 0.05,
    ) -> Optional[Tuple[RotationPlan, SearchOutcome, int, str]]:
        """当整套循环无法直接删去时，尝试将仅差异 2~6 动的 `rotation` 压缩为单回合稀疏覆写。"""
        lock = plan.lock
        mp = plan.members[m_idx]
        if mp.rotation is None or mp.rotation == fallback_rot:
            return None
        if lock is not None and lock.locked_actions(mp.member) > 0:
            return None
        rep = (
            self._replay_cache.get(self._normalize(plan).canonical_key())
            if self._custom_evaluator is not None
            else self._get_replay(plan)
        )
        if rep is None:
            return None
        r_ctx = self._analyze_replay_context(plan, rep)
        fb_cyc = rotation_to_cycle(fallback_rot, fallback="EAA")
        diff_turns: List[Tuple[int, str]] = []
        for _, actor, t_i, tok, _, _, _, _, _, _, _ in r_ctx["turn_events"]:
            if actor != mp.member or _is_action_locked(lock, mp.member, t_i):
                continue
            fb_tok = "skill" if fb_cyc[(t_i - 1) % len(fb_cyc)] == "E" else "basic"
            if tok != fb_tok:
                diff_turns.append((t_i, tok))
        if not (2 <= len(diff_turns) <= 6):
            return None
        diff_sorted = sorted(diff_turns, key=lambda x: (0 if x[1] == "basic" else 1, x[0]))[:3]
        base_acts = dict(mp.actions)
        cur_count = plan.override_count()
        for t_i, tok in diff_sorted:
            new_acts = dict(base_acts)
            new_acts[t_i] = tok
            cand = self._normalize(
                plan.with_member(m_idx, replace(mp, rotation=fallback_rot, actions=new_acts))
            )
            if cand.override_count() > cur_count:
                continue
            cand_out = self.evaluate(cand)
            if compare_outcomes(cand_out, anchor_out, av_epsilon=av_tolerance, scoring_mode=self.scoring_mode) <= 0:
                return cand, cand_out, int(t_i), str(tok)
        return None

    def simplify_plan(
        self,
        plan: RotationPlan,
        *,
        target_outcome: Optional[SearchOutcome] = None,
        av_tolerance: float = 0.05,
    ) -> Tuple[RotationPlan, SearchOutcome, Tuple[BasicReason, ...]]:
        """贪心极简裁剪：先剥离因果未生效覆写，再并行预筛/逐项删减并压缩冗余循环（遵守 PlanLock）。"""
        cur_plan = plan
        anchor_out = target_outcome if target_outcome is not None else self.evaluate(plan)
        cur_out = anchor_out
        lock = plan.lock
        reasons: List[BasicReason] = []

        rep0 = (
            self._replay_cache.get(self._normalize(cur_plan).canonical_key())
            if self._custom_evaluator is not None
            else self._get_replay(cur_plan)
        )
        if rep0 is not None and getattr(rep0, "unapplied_overrides", ()):
            cleaned0 = self._normalize(strip_overrides(cur_plan, rep0.unapplied_overrides))
            if cleaned0.canonical_key() != cur_plan.canonical_key():
                cleaned_out0 = self.evaluate(cleaned0)
                if compare_outcomes(cleaned_out0, anchor_out, av_epsilon=av_tolerance, scoring_mode=self.scoring_mode) <= 0:
                    cur_plan, cur_out = cleaned0, cleaned_out0
                    if compare_outcomes(cleaned_out0, anchor_out, av_epsilon=0.0, scoring_mode=self.scoring_mode) < 0:
                        anchor_out = cleaned_out0

        def _compress_surviving_rotations(
            p_in: RotationPlan,
            o_in: SearchOutcome,
            anchor_ref: SearchOutcome,
            reasons_in: Sequence[BasicReason],
        ) -> Tuple[RotationPlan, SearchOutcome, Tuple[BasicReason, ...]]:
            p_cur, o_cur = p_in, o_in
            a_ref = anchor_ref
            r_list = list(reasons_in)
            for m_idx in range(len(p_cur.members)):
                mp_c = p_cur.members[m_idx]
                base_mp_c = self.base_plan.get_member(mp_c.member)
                fb_rot = base_mp_c.rotation if base_mp_c is not None else None
                comp = self._try_compress_member_rotation(p_cur, a_ref, m_idx, fb_rot, av_tolerance=av_tolerance)
                if comp is None:
                    continue
                cand_p, cand_o, comp_t, comp_tok = comp
                p_cur, o_cur = cand_p, cand_o
                if compare_outcomes(cand_o, a_ref, av_epsilon=0.0, scoring_mode=self.scoring_mode) < 0:
                    a_ref = cand_o
                r_list = [r for r in r_list if not (r.member == mp_c.member and r.category == "rotation")]
                mp_new = p_cur.members[m_idx]
                acts_drop = dict(mp_new.actions)
                acts_drop.pop(comp_t, None)
                cand_drop = self._normalize(p_cur.with_member(m_idx, replace(mp_new, actions=acts_drop)))
                drop_out = self.evaluate(cand_drop)
                if compare_outcomes(drop_out, a_ref, av_epsilon=av_tolerance, scoring_mode=self.scoring_mode) <= 0:
                    p_cur, o_cur = cand_drop, drop_out
                    if compare_outcomes(drop_out, a_ref, av_epsilon=0.0, scoring_mode=self.scoring_mode) < 0:
                        a_ref = drop_out
                else:
                    r_list.append(
                        BasicReason(
                            member=mp_c.member,
                            category="action",
                            key=f"action#{comp_t}",
                            value=comp_tok,
                            reason=_explain_regression(a_ref, drop_out, scoring_mode=self.scoring_mode),
                        )
                    )
            return p_cur, o_cur, tuple(r_list)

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
                    val_str = _format_ult_anchor(anch)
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
                if lock is None or lock.locked_actions(mp.member) == 0:
                    base_mp = self.base_plan.get_member(mp.member)
                    fallback_dt = base_mp.default_target if base_mp is not None else None
                    if mp.default_target != fallback_dt:
                        drop_specs.append(
                            (mp.member, "target", "default_target", str(mp.default_target or ""), m_idx, ("default_target", fallback_dt), cur_plan.with_member(m_idx, replace(mp, default_target=fallback_dt)))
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
                            return _compress_surviving_rotations(cur_plan, cur_out, anchor_out, fast_reasons)
                        if len(droppable_items) == 1:
                            return _compress_surviving_rotations(
                                droppable_items[0][6], single_ok_out or cur_out, anchor_out, fast_reasons
                            )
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
                                elif op_kind == "default_target":
                                    combined = combined.with_member(m_idx_opt, replace(cur_mp, default_target=op_arg))
                        comb_out = self.evaluate(combined)
                        if compare_outcomes(comb_out, anchor_out, av_epsilon=av_tolerance, scoring_mode=self.scoring_mode) <= 0:
                            return _compress_surviving_rotations(combined, comb_out, anchor_out, fast_reasons)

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
                    val_str = _format_ult_anchor(anchor)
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
                    if ok:
                        mp = cur_plan.members[m_idx]
                    else:
                        comp = self._try_compress_member_rotation(
                            cur_plan, anchor_out, m_idx, fallback_rot, av_tolerance=av_tolerance
                        )
                        if comp is not None:
                            cand_p, cand_o, comp_t, comp_tok = comp
                            cur_plan, cur_out = cand_p, cand_o
                            if compare_outcomes(cand_o, anchor_out, av_epsilon=0.0, scoring_mode=self.scoring_mode) < 0:
                                anchor_out = cand_o
                            mp = cur_plan.members[m_idx]
                            acts_drop = dict(mp.actions)
                            acts_drop.pop(comp_t, None)
                            drop_ok, drop_out = _try_drop(
                                self._normalize(cur_plan.with_member(m_idx, replace(mp, actions=acts_drop)))
                            )
                            if drop_ok:
                                mp = cur_plan.members[m_idx]
                            else:
                                reasons.append(
                                    BasicReason(
                                        member=mp.member,
                                        category="action",
                                        key=f"action#{comp_t}",
                                        value=comp_tok,
                                        reason=_explain_regression(anchor_out, drop_out, scoring_mode=self.scoring_mode),
                                    )
                                )
                        else:
                            reasons.append(
                                BasicReason(
                                    member=mp.member,
                                    category="rotation",
                                    key="rotation",
                                    value=old_rot,
                                    reason=_explain_regression(anchor_out, cand_out, scoring_mode=self.scoring_mode),
                                )
                            )

            if lock is None or lock.locked_actions(mp.member) == 0:
                base_mp = self.base_plan.get_member(mp.member)
                fallback_dt = base_mp.default_target if base_mp is not None else None
                if mp.default_target != fallback_dt:
                    old_dt = str(mp.default_target or "")
                    ok, cand_out = _try_drop(cur_plan.with_member(m_idx, replace(mp, default_target=fallback_dt)))
                    if not ok:
                        reasons.append(
                            BasicReason(
                                member=mp.member,
                                category="target",
                                key="default_target",
                                value=old_dt,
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
        target_budget: Optional[int] = None,
        initial_replay: Optional[BattleResult] = None,
        action_sweep_budget: Optional[int] = None,
    ) -> RotationSearchResult:
        """执行「基线回放 -> 多起点净盘种子 -> 迭代宏坐标 <-> 双人配点 -> 全波次延大 -> 多粒度换靶 -> 全观察单动+双动敏感度穷举 -> 多盆地探索 -> 最新回放精炼 -> 极简裁剪」全流程。"""
        t0 = time.perf_counter()
        self._insensitive_ally_target_members.clear()
        eff_single = (
            int(single_budget)
            if single_budget is not None
            else (0 if int(refine_budget) <= 4 else min(32, max(12, int(refine_budget))))
        )
        eff_pair = (
            int(pair_budget)
            if pair_budget is not None
            else (0 if int(refine_budget) <= 4 else min(48, max(16, int(refine_budget))))
        )
        eff_pacing = (
            int(pacing_budget)
            if pacing_budget is not None
            else (0 if int(refine_budget) <= 4 else min(32, max(12, int(refine_budget))))
        )
        eff_target = (
            int(target_budget)
            if target_budget is not None
            else (0 if int(refine_budget) <= 4 else min(40, max(16, int(refine_budget))))
        )
        eff_action_sweep = (
            int(action_sweep_budget)
            if action_sweep_budget is not None
            else (
                0
                if (int(refine_budget) <= 4 or self._custom_evaluator is not None)
                else min(56, max(24, int(refine_budget) * 2))
            )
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
            norm_base = self._normalize(self.base_plan)
            if initial_replay is not None and self._custom_evaluator is None:
                baseline_replay = initial_replay
                base_norm_key = norm_base.canonical_key()
                self._replay_cache[base_norm_key] = initial_replay
                self._cache_store(
                    base_norm_key,
                    SearchOutcome.from_result(
                        initial_replay,
                        override_count=norm_base.override_count(),
                        scoring_mode=self.scoring_mode,
                    ),
                    None,
                )
            elif self._custom_evaluator is None and (
                eff_single > 0 or eff_pair > 0 or eff_pacing > 0 or eff_target > 0 or eff_action_sweep > 0
            ):
                baseline_replay = self._run_full_replay(self.base_plan)

            if baseline_replay is not None:
                baseline_out = SearchOutcome.from_result(
                    baseline_replay,
                    override_count=self.base_plan.override_count(),
                    scoring_mode=self.scoring_mode,
                )
                norm_base_out = SearchOutcome.from_result(
                    baseline_replay,
                    override_count=norm_base.override_count(),
                    scoring_mode=self.scoring_mode,
                )
            else:
                baseline_out = self.evaluate(self.base_plan)
                norm_base_out = baseline_out

            self._probe_active_dimensions(self.base_plan, baseline_replay)
            best_replay: Optional[BattleResult] = baseline_replay
            global_best_plan = norm_base if compare_outcomes(norm_base_out, baseline_out, scoring_mode=self.scoring_mode) < 0 else self.base_plan
            global_best_out = norm_base_out if compare_outcomes(norm_base_out, baseline_out, scoring_mode=self.scoring_mode) < 0 else baseline_out
            _emit(
                "baseline",
                0.06,
                f"基线评估完成 ({challenge_mode_label(self.challenge_mode)}·{scoring_mode_label(self.scoring_mode)}): {baseline_out.final_cycle}T / {baseline_out.final_av:.2f} AV",
                global_best_out,
            )

            lane_winners: List[SearchCandidate] = [
                SearchCandidate(plan=self.base_plan, outcome=baseline_out, lane=0, phase="baseline")
            ]
            if norm_base.canonical_key() != self.base_plan.canonical_key():
                lane_winners.append(SearchCandidate(plan=norm_base, outcome=norm_base_out, lane=0, phase="baseline"))

            # 1) 多起点净盘宏种子组合 + 外部种子并行验证
            portfolio_seeds: List[RotationPlan] = []
            if self._custom_evaluator is None and (eff_single > 0 or eff_pair > 0):
                portfolio_seeds = self._build_macro_seed_portfolio(
                    self.base_plan,
                    baseline_replay,
                    max_seeds=min(14, max(6, eff_single)),
                )
            combined_seeds: List[RotationPlan] = []
            seen_seed_keys = {norm_base.canonical_key(), self.base_plan.canonical_key()}
            for sp in (*portfolio_seeds, *(extra_seed_plans or ())):
                nsp = self._normalize(sp)
                ck = nsp.canonical_key()
                if ck not in seen_seed_keys:
                    seen_seed_keys.add(ck)
                    combined_seeds.append(nsp)

            if combined_seeds and not _cancelled():
                seed_evals = self.evaluate_batch(
                    combined_seeds,
                    tighten_from=global_best_out,
                    cancel_check=_cancelled,
                )
                for s_idx, (seed_plan, s_out) in enumerate(seed_evals):
                    lane_winners.append(SearchCandidate(plan=seed_plan, outcome=s_out, lane=s_idx, phase="seed"))
                    if compare_outcomes(s_out, global_best_out, scoring_mode=self.scoring_mode) < 0:
                        global_best_plan, global_best_out = seed_plan, s_out
                _emit(
                    "seed",
                    0.14,
                    f"已完成 {len(seed_evals)} 套多起点净盘与候选方案并行筛查",
                    global_best_out,
                )

            # 2) 多样化盆地迭代：单维坐标扫掠 <-> SP 互补双人配点
            ranked_member_rotations: Dict[str, List[Tuple[str, SearchOutcome]]] = {}
            if eff_single > 0 and not _cancelled():
                beam_seeds = self._select_diverse_beam(
                    [(c.plan, c.outcome) for c in lane_winners],
                    width=(2 if eff_single >= 16 else 1),
                )
                primary_plan, primary_out = beam_seeds[0] if beam_seeds else (global_best_plan, global_best_out)
                primary_replay = self._get_replay(primary_plan) if self._custom_evaluator is None else best_replay
                c_plan, c_out, ranked_member_rotations, c_cands = self._coordinate_descent_single(
                    primary_plan,
                    primary_out,
                    budget=eff_single,
                    replay=primary_replay,
                    global_best=global_best_out,
                    cancel_check=_cancelled,
                )
                lane_winners.extend(c_cands)
                if compare_outcomes(c_out, global_best_out, scoring_mode=self.scoring_mode) < 0:
                    global_best_plan, global_best_out = c_plan, c_out

                if compare_outcomes(c_out, primary_out, scoring_mode=self.scoring_mode) < 0 and eff_single >= 12 and not _cancelled():
                    if any(m1.rotation != m2.rotation for m1, m2 in zip(c_plan.members, primary_plan.members)) or c_plan.aim != primary_plan.aim:
                        self._insensitive_ally_target_members.clear()
                    c_replay2 = self._get_replay(c_plan) if self._custom_evaluator is None else best_replay
                    c_plan2, c_out2, r_ranks2, c_cands2 = self._coordinate_descent_single(
                        c_plan,
                        c_out,
                        budget=max(6, eff_single // 2),
                        replay=c_replay2,
                        global_best=global_best_out,
                        cancel_check=_cancelled,
                    )
                    lane_winners.extend(c_cands2)
                    c_cands.extend(c_cands2)
                    for m_n, r_lst in r_ranks2.items():
                        if r_lst:
                            ranked_member_rotations[m_n] = r_lst
                    if compare_outcomes(c_out2, global_best_out, scoring_mode=self.scoring_mode) < 0:
                        global_best_plan, global_best_out = c_plan2, c_out2

                if len(beam_seeds) >= 2 and eff_single >= 16 and not _cancelled():
                    sec_plan, sec_out = beam_seeds[1]
                    sec_plan2, sec_out2, sec_ranks, sec_cands = self._coordinate_descent_single(
                        sec_plan,
                        sec_out,
                        budget=max(6, eff_single // 2),
                        replay=(self._get_replay(sec_plan) if self._custom_evaluator is None else None),
                        global_best=global_best_out,
                        cancel_check=_cancelled,
                    )
                    lane_winners.extend(sec_cands)
                    if compare_outcomes(sec_out2, global_best_out, scoring_mode=self.scoring_mode) < 0:
                        global_best_plan, global_best_out = sec_plan2, sec_out2
                        ranked_member_rotations = sec_ranks

                _emit(
                    "coordinate",
                    0.26,
                    f"多盆地单维循环坐标扫掠完成（评测 {len(c_cands)} 组）",
                    global_best_out,
                )

            if eff_pair > 0 and not _cancelled():
                pre_pair_best = global_best_out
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
                    self._insensitive_ally_target_members.clear()
                    global_best_plan, global_best_out = p_plan, p_out
                    if eff_single >= 16 and compare_outcomes(global_best_out, pre_pair_best, scoring_mode=self.scoring_mode) < 0 and not _cancelled():
                        best_replay = self._get_replay(global_best_plan)
                        c2_plan, c2_out, _, c2_cands = self._coordinate_descent_single(
                            global_best_plan,
                            global_best_out,
                            budget=max(6, eff_single // 2),
                            replay=best_replay,
                            global_best=global_best_out,
                            cancel_check=_cancelled,
                        )
                        lane_winners.extend(c2_cands)
                        if compare_outcomes(c2_out, global_best_out, scoring_mode=self.scoring_mode) < 0:
                            global_best_plan, global_best_out = c2_plan, c2_out
                _emit(
                    "pairs",
                    0.36,
                    f"双人联合配点搜索完成（评测 {len(p_cands)} 组 SP 互补组合）",
                    global_best_out,
                )

            # 3) 全波次事件驱动终结技延大搜索（改善时追加一轮叠大微调）
            if eff_pacing > 0 and not _cancelled():
                best_replay = self._get_replay(global_best_plan)
                pacing_cands = self._extract_pacing_candidates(
                    global_best_plan,
                    best_replay,
                    max_ult_idx=max_ult_idx,
                )[:eff_pacing]
                total_pac_evals = 0
                if pacing_cands:
                    pre_pac_best = global_best_out
                    pac_evals = self.evaluate_batch(
                        pacing_cands,
                        tighten_from=global_best_out,
                        cancel_check=_cancelled,
                    )
                    total_pac_evals += len(pac_evals)
                    for idx, (pac_p, pac_out) in enumerate(pac_evals):
                        lane_winners.append(SearchCandidate(plan=pac_p, outcome=pac_out, lane=idx, phase="pacing"))
                        if compare_outcomes(pac_out, global_best_out, scoring_mode=self.scoring_mode) < 0:
                            global_best_plan, global_best_out = pac_p, pac_out

                    if (
                        eff_pacing >= 16
                        and compare_outcomes(global_best_out, pre_pac_best, scoring_mode=self.scoring_mode) < 0
                        and not _cancelled()
                    ):
                        best_replay = self._get_replay(global_best_plan)
                        pacing_cands2 = self._extract_pacing_candidates(
                            global_best_plan,
                            best_replay,
                            max_ult_idx=max_ult_idx,
                        )[: max(6, eff_pacing // 2)]
                        if pacing_cands2:
                            pac_evals2 = self.evaluate_batch(
                                pacing_cands2,
                                tighten_from=global_best_out,
                                cancel_check=_cancelled,
                            )
                            total_pac_evals += len(pac_evals2)
                            for idx, (pac_p, pac_out) in enumerate(pac_evals2):
                                lane_winners.append(SearchCandidate(plan=pac_p, outcome=pac_out, lane=idx, phase="pacing"))
                                if compare_outcomes(pac_out, global_best_out, scoring_mode=self.scoring_mode) < 0:
                                    global_best_plan, global_best_out = pac_p, pac_out

                _emit(
                    "pacing",
                    0.46,
                    f"全波次终结技延大锚点扫掠完成（{total_pac_evals} 组）",
                    global_best_out,
                )

            # 4) 全局/分波次批量/逐动敌方与友方换靶搜索
            if eff_target > 0 and not _cancelled():
                best_replay = self._get_replay(global_best_plan)
                pruned_p, pruned_o = self._prune_unapplied_if_safe(global_best_plan, global_best_out, best_replay)
                if pruned_p.canonical_key() != global_best_plan.canonical_key():
                    global_best_plan, global_best_out = pruned_p, pruned_o
                    best_replay = self._get_replay(global_best_plan)
                target_cands = self._extract_target_candidates(
                    global_best_plan,
                    best_replay,
                    max_action_idx=max_action_idx,
                    max_ult_idx=max_ult_idx,
                    max_candidates=eff_target,
                )
                if target_cands:
                    tgt_evals = self.evaluate_batch(
                        target_cands,
                        tighten_from=global_best_out,
                        cancel_check=_cancelled,
                    )
                    for idx, (tgt_p, tgt_out) in enumerate(tgt_evals):
                        lane_winners.append(SearchCandidate(plan=tgt_p, outcome=tgt_out, lane=idx, phase="targets"))
                        if compare_outcomes(tgt_out, global_best_out, scoring_mode=self.scoring_mode) < 0:
                            global_best_plan, global_best_out = tgt_p, tgt_out
                _emit(
                    "targets",
                    0.56,
                    f"多粒度目标选择搜索完成（评测 {len(target_cands)} 组全局/波次/逐动换靶）",
                    global_best_out,
                )

            # 5) 全观测未锁单动穷举翻转 + 敏感度引导 SP 守恒 2-flip
            if eff_action_sweep > 0 and self._custom_evaluator is None and not _cancelled():
                best_replay = self._get_replay(global_best_plan)
                pruned_p, pruned_o = self._prune_unapplied_if_safe(global_best_plan, global_best_out, best_replay)
                if pruned_p.canonical_key() != global_best_plan.canonical_key():
                    global_best_plan, global_best_out = pruned_p, pruned_o
                    best_replay = self._get_replay(global_best_plan)
                sw_plan, sw_out, sw_cands = self._sweep_action_flips_and_guided_pairs(
                    global_best_plan,
                    global_best_out,
                    best_replay,
                    max_action_idx=max_action_idx,
                    budget=eff_action_sweep,
                    cancel_check=_cancelled,
                )
                lane_winners.extend(sw_cands)
                if compare_outcomes(sw_out, global_best_out, scoring_mode=self.scoring_mode) < 0:
                    global_best_plan, global_best_out = sw_plan, sw_out
                _emit(
                    "action_sweep",
                    0.66,
                    f"单动穷举翻转与敏感度 2-flip 完成（评测 {len(sw_cands)} 组）",
                    global_best_out,
                )

            # 6) 真实观测界内多盆地复合扰动探索
            n_lanes = max(1, int(lanes))
            top_seeds = self._select_diverse_beam([(c.plan, c.outcome) for c in lane_winners], width=n_lanes)
            if self._custom_evaluator is None:
                best_replay = self._get_replay(global_best_plan)
                pruned_p, pruned_o = self._prune_unapplied_if_safe(global_best_plan, global_best_out, best_replay)
                if pruned_p.canonical_key() != global_best_plan.canonical_key():
                    global_best_plan, global_best_out = pruned_p, pruned_o
                    best_replay = self._get_replay(global_best_plan)
                    lane_winners.append(SearchCandidate(plan=global_best_plan, outcome=global_best_out, lane=0, phase="prune"))
                    top_seeds = self._select_diverse_beam([(c.plan, c.outcome) for c in lane_winners], width=n_lanes)
            exp_ctx = self._analyze_replay_context(global_best_plan, best_replay)
            obs_turns_map = exp_ctx["obs_turns"] or None
            obs_ults_map = exp_ctx["obs_ults"] or None
            ally_tgt_list = exp_ctx["ally_target_members"]

            lanes_done = 0
            if self._active_pool is not None and not _cancelled():
                def _on_explore_round(r_cur: int, r_tot: int, cur_g_best: SearchOutcome) -> None:
                    frac = r_cur / max(1, r_tot)
                    _emit(
                        "explore",
                        0.66 + 0.14 * frac,
                        f"并行多盆地复合探索第 {r_cur}/{r_tot} 轮 ({n_lanes} 路 x {workers_used} 进程)",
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
                    obs_turns=obs_turns_map,
                    obs_ults=obs_ults_map,
                    ally_target_members=ally_tgt_list,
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
                        obs_turns=obs_turns_map,
                        obs_ults=obs_ults_map,
                        ally_target_members=ally_tgt_list,
                        cancel_check=_cancelled,
                    )
                    lanes_done += 1
                    lane_winners.append(SearchCandidate(plan=l_plan, outcome=l_out, lane=lane_idx, phase="explore"))
                    if compare_outcomes(l_out, global_best_out, scoring_mode=self.scoring_mode) < 0:
                        global_best_plan, global_best_out = l_plan, l_out
                    _emit(
                        "explore",
                        0.66 + 0.14 * (lanes_done / n_lanes),
                        f"多盆地探索 {lanes_done}/{n_lanes} 路完成",
                        global_best_out,
                    )

            # 7) 多盆地 Top-K 最新回放多轮局部精炼（修复旧版 stale replay 盲区）
            dedup: Dict[str, SearchCandidate] = {}
            for cand in sorted(lane_winners, key=lambda c: c.outcome.sort_key(scoring_mode=self.scoring_mode)):
                k = self._normalize(cand.plan).canonical_key()
                if k not in dedup:
                    dedup[k] = cand

            top_beam_pairs = self._select_diverse_beam(
                [(c.plan, c.outcome) for c in dedup.values()],
                width=max(1, int(refine_top_k)),
            )
            top_cands: List[SearchCandidate] = []
            for p_sel, _ in top_beam_pairs:
                ck = self._normalize(p_sel).canonical_key()
                if ck in dedup:
                    top_cands.append(dedup[ck])

            refined: List[SearchCandidate] = []
            refine_passes = 4 if int(refine_budget) > 8 else 2
            for r_idx, cand in enumerate(top_cands):
                if _cancelled():
                    break
                r_replay = self._get_replay(cand.plan) if self._custom_evaluator is None else None
                r_plan, r_out = self.refine_plan(
                    cand.plan,
                    current_outcome=cand.outcome,
                    max_passes=refine_passes,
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
                    0.80 + 0.14 * ((r_idx + 1) / max(1, len(top_cands))),
                    f"局部精炼 Top-{r_idx + 1}/{len(top_cands)} 完成",
                    global_best_out,
                )

            if simplify and not _cancelled():
                target_for_simplify = self._normalize(global_best_plan)
                simp_plan, simp_out, reasons = self.simplify_plan(
                    target_for_simplify,
                    target_outcome=global_best_out,
                )
                _emit("simplify", 0.96, f"极简裁剪完成（保留 {len(reasons)} 条核心原因）", simp_out)
            else:
                if self._custom_evaluator is None and global_best_plan.override_count() > 0:
                    fin_rep = self._get_replay(global_best_plan)
                    global_best_plan, global_best_out = self._prune_unapplied_if_safe(
                        global_best_plan, global_best_out, fin_rep
                    )
                simp_plan, simp_out, reasons = self._normalize(global_best_plan), global_best_out, ()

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
