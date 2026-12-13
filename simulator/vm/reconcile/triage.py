# coding: utf-8
"""新日志对账分流器：把首个分歧自动归类为可行动的根因类别。

目标是让"新日志一次对齐率"变成可统计指标，而不是凭感觉：每份新录制的 V2 实机日志
只需跑一次分流，就能得到

- 首个分歧的 AV / 受击数 / 伤害比值；
- 根因类别（未实现节点 / 时序 / 随机真值 / 数值乘区 / 补发泄漏 / 录制数据缺失 / 引擎崩溃）；
- 对应类别的下一步排查动作。

分类只消费 :class:`ReconcileReport` 的既有字段，不引入任何单场日志特判。
"""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any, Dict, List, Optional, Sequence, Tuple

from .models import ReconcileReport

CATEGORY_ALIGNED = "aligned"
CATEGORY_UNIMPLEMENTED = "unimplemented_node"
CATEGORY_TIMING = "timing"
CATEGORY_RNG = "rng_truth"
CATEGORY_NUMERIC = "numeric_zone"
CATEGORY_GRANT = "grant_leak"
CATEGORY_RECORDING = "recording_data"
CATEGORY_ENGINE_ERROR = "engine_error"

CATEGORY_LABELS: Dict[str, str] = {
    CATEGORY_ALIGNED: "已对齐",
    CATEGORY_UNIMPLEMENTED: "未实现官方节点",
    CATEGORY_TIMING: "时序/受击错配",
    CATEGORY_RNG: "随机真值缺失",
    CATEGORY_NUMERIC: "数值乘区偏差",
    CATEGORY_GRANT: "补发泄漏（SP/能量/忆质）",
    CATEGORY_RECORDING: "录制数据不完整",
    CATEGORY_ENGINE_ERROR: "引擎异常",
}

# 常见乘区偏差签名（比值 R = GT / SIM，容差 0.5%）。
_NUMERIC_SIGNATURES: Tuple[Tuple[float, str, str], ...] = (
    (1.111111, "韧性减伤：GT 未破韧(×0.9) / SIM 已破韧(×1.0)，或反之", "broken"),
    (0.9, "韧性减伤：SIM 多算了一层 ×0.9", "broken"),
    (1.25, "抗性 20% 或单层 20% 大额减伤漏算", "res"),
    (0.8, "SIM 多算了一层 20% 减伤", "res"),
    (1.5, "SIM 少算了一层 33% 减伤 / 或倍率主副目标选反", "mult"),
    (0.5, "倍率错位（主副目标或 Hit 拆分翻倍）", "mult"),
    (2.0, "倍率错位（主副目标或 Hit 拆分减半）", "mult"),
    (3.0, "暴击乘区：SIM 未暴击而 GT 暴击(1+CD≈2倍) 或倍率翻倍", "crit"),
    (0.333333, "暴击乘区：SIM 暴击而 GT 未暴击", "crit"),
)

_KIND_ORDER = {"enemy_hit_mismatch": 0, "action": 1, "turn": 2}

_NEXT_STEPS: Dict[str, Tuple[str, ...]] = {
    CATEGORY_UNIMPLEMENTED: (
        "python scripts/inspect_ability.py <SymbolName> --full 查节点官方语义",
        "纯表现节点 → simulator/vm/loader.py 的 PRUNABLE_PRESENTATION_TYPES；"
        "机械语义 → simulator/vm/ops/ 按职责实现",
    ),
    CATEGORY_TIMING: (
        "python scripts/diff_log_turn.py <log> --av <AV> --av-budget <AV+1> --timeline --summary 看并排事件",
        "重点核对：敌方出招目标/次数、插队优先级、阵亡收口与切波栅栏的相对序",
    ),
    CATEGORY_RNG: (
        "查看 forced_spirit_details，确认是暴击、点名、召唤还是弹射真值缺失",
        "补齐 simulator/vm/reconcile/auto_rng.py 的对应 provider，或要求录制端补字段",
    ),
    CATEGORY_NUMERIC: (
        "按逐行 breakdown / ability_breakdown 取最大差值分项，先定 AttackData 乘区再改代码",
        "用 R 值对表（韧性 0.9 / 抗性 1.25 / 暴击 1+CD）证伪假说后再动手",
    ),
    CATEGORY_GRANT: (
        "核对 Local_SPAdd / 击杀回能 / 忆质补发路径是否被重复触发",
        "对照 diff_log_turn 的 reconcile_log 逐动汇总 ult_e / sp / mem 列",
    ),
    CATEGORY_RECORDING: (
        "V2 日志缺少最新版战前面板（OnSetBattleLineup.team_pre_battle 等），需用最新 Veritas 重录",
        "不要用拟合值补面板，直接判为不可对账",
    ),
    CATEGORY_ENGINE_ERROR: (
        "先看完整 traceback 定位崩溃点（strict=True fail-fast 是预期行为，禁止静默降级）",
        "修好后重跑分流，不要靠 try/except 把未知节点吞掉",
    ),
    CATEGORY_ALIGNED: ("纳入 golden_cases 并跑全量矩阵守住",),
}


@dataclass(frozen=True)
class DivergencePoint:
    """首个分歧点的现场快照。"""

    av: float
    kind: str
    gt_hits: int = 0
    sim_hits: int = 0
    abilities: Tuple[str, ...] = ()
    gt: float = 0.0
    sim: float = 0.0
    ratio: float = 1.0
    breakdown: Dict[str, Tuple[float, float]] = field(default_factory=dict)


@dataclass
class TriageResult:
    """分流结论。"""

    category: str
    confidence: str
    summary: str
    first: Optional[DivergencePoint] = None
    evidence: List[str] = field(default_factory=list)
    next_steps: Tuple[str, ...] = ()
    signature_hint: str = ""
    log_path: str = ""
    report: Optional[ReconcileReport] = field(default=None, repr=False)

    @property
    def label(self) -> str:
        return CATEGORY_LABELS.get(self.category, self.category)

    @property
    def aligned(self) -> bool:
        return self.category == CATEGORY_ALIGNED

    def to_dict(self) -> Dict[str, Any]:
        first = self.first
        return {
            "log_path": self.log_path,
            "category": self.category,
            "label": self.label,
            "confidence": self.confidence,
            "summary": self.summary,
            "signature_hint": self.signature_hint,
            "first_divergence": (
                None
                if first is None
                else {
                    "av": first.av,
                    "kind": first.kind,
                    "gt": first.gt,
                    "sim": first.sim,
                    "ratio": first.ratio,
                    "gt_hits": first.gt_hits,
                    "sim_hits": first.sim_hits,
                    "abilities": list(first.abilities),
                }
            ),
            "evidence": list(self.evidence),
            "next_steps": list(self.next_steps),
        }


def _ratio(gt: float, sim: float) -> float:
    if sim <= 0.0:
        return float("inf") if gt > 0.0 else 1.0
    return gt / sim


def _fmt_ratio(ratio: float) -> str:
    if ratio == float("inf"):
        return "inf(SIM=0)"
    return f"{ratio:.6f}"


def _match_signature(ratio: float) -> Tuple[str, str]:
    """返回 (乘区提示, 偏差摘要)；未命中签名时提示为空串。"""
    if ratio == float("inf") or ratio <= 0.0:
        return "", ""
    for sig, hint, zone in _NUMERIC_SIGNATURES:
        if abs(ratio - sig) <= 0.005 * sig:
            return hint, zone
    return "", ""


def _top_breakdown(
    breakdown: Dict[str, Tuple[float, float]],
    *,
    limit: int = 3,
) -> List[str]:
    rows = sorted(
        breakdown.items(),
        key=lambda kv: abs(float(kv[1][1]) - float(kv[1][0])),
        reverse=True,
    )
    out: List[str] = []
    for name, (gt, sim) in rows[:limit]:
        if abs(sim - gt) <= 0.0:
            continue
        out.append(f"{name}: GT={gt:.2f} SIM={sim:.2f} R={_fmt_ratio(_ratio(gt, sim))}")
    return out


def find_first_divergence(
    rep: ReconcileReport,
    *,
    threshold: float = 1e-6,
) -> Optional[DivergencePoint]:
    """按 AV 升序取最早分歧点；同 AV 内受击错配优先于伤害分项。"""
    cands: List[DivergencePoint] = []
    for m in rep.enemy_hit_mismatches:
        cands.append(
            DivergencePoint(
                av=float(m.av),
                kind="enemy_hit_mismatch",
                gt_hits=len(m.log_hits),
                sim_hits=len(m.sim_hits),
                abilities=tuple(x for x in (m.skill_key,) if x),
            )
        )
    for a in rep.action_diffs:
        if a.err >= threshold or a.gt_hits != a.sim_hits:
            cands.append(
                DivergencePoint(
                    av=float(a.av),
                    kind="action",
                    gt_hits=int(a.gt_hits),
                    sim_hits=int(a.sim_hits),
                    abilities=tuple(a.abilities),
                    gt=float(a.gt_total),
                    sim=float(a.sim_total),
                    ratio=_ratio(float(a.gt_total), float(a.sim_total)),
                    breakdown=dict(a.breakdown),
                )
            )
    for t in rep.turn_diffs:
        if t.err >= threshold:
            cands.append(
                DivergencePoint(
                    av=float(t.av),
                    kind="turn",
                    abilities=tuple(t.attackers),
                    gt=float(t.gt_total),
                    sim=float(t.sim_total),
                    ratio=_ratio(float(t.gt_total), float(t.sim_total)),
                    breakdown=dict(t.breakdown),
                )
            )
    if not cands:
        return None
    return min(cands, key=lambda p: (p.av, _KIND_ORDER.get(p.kind, 9)))


def _grant_leaks(rep: ReconcileReport) -> List[str]:
    leaks: List[str] = []
    if rep.sp_granted:
        leaks.append(f"sp_granted={rep.sp_granted}")
    if abs(float(rep.ult_energy_granted or 0.0)) > 0.0:
        leaks.append(f"ult_energy_granted={float(rep.ult_energy_granted):.2f}")
    if abs(float(rep.memoria_granted or 0.0)) > 0.0:
        leaks.append(f"memoria_granted={float(rep.memoria_granted):.3f}")
    if rep.presence_grants:
        leaks.append(f"presence_grants={rep.presence_grants}")
    return leaks


def classify_report(
    rep: ReconcileReport,
    *,
    threshold: float = 1e-6,
    log_path: str = "",
) -> TriageResult:
    """把一次对账报告归类为单一根因类别。"""
    first = find_first_divergence(rep, threshold=threshold)
    leaks = _grant_leaks(rep)
    action_counts_ok = rep.turn_matched == rep.turn_total and rep.ult_matched == rep.ult_total
    evidence: List[str] = [
        f"turn={rep.turn_matched}/{rep.turn_total} ult={rep.ult_matched}/{rep.ult_total} "
        f"forced={rep.forced_or_failed}",
        f"total_err={rep.total_err:.6%} max_turn_err={rep.max_turn_err:.6%}",
    ]
    if first is not None:
        where = f"首个分歧: AV={first.av:.2f} kind={first.kind}"
        if first.gt or first.sim:
            where += f" GT={first.gt:.2f} SIM={first.sim:.2f} R={_fmt_ratio(first.ratio)}"
        if first.gt_hits or first.sim_hits:
            where += f" hits={first.gt_hits}/{first.sim_hits}"
        if first.abilities:
            where += f" ab={list(first.abilities)}"
        evidence.append(where)
        evidence.extend(f"  breakdown[{row}]" for row in _top_breakdown(first.breakdown))

    if not action_counts_ok:
        return TriageResult(
            category=CATEGORY_TIMING,
            confidence="high",
            summary=(
                f"动作序列长度与实机不一致（turn {rep.turn_matched}/{rep.turn_total}，"
                f"ult {rep.ult_matched}/{rep.ult_total}），先修时序再谈伤害"
            ),
            first=first,
            evidence=evidence,
            next_steps=_NEXT_STEPS[CATEGORY_TIMING],
            log_path=log_path,
            report=rep,
        )

    if leaks:
        return TriageResult(
            category=CATEGORY_GRANT,
            confidence="high",
            summary="对账通过了伤害但补发台账有泄漏：" + ", ".join(leaks),
            first=first,
            evidence=evidence + [f"grants: {', '.join(leaks)}"],
            next_steps=_NEXT_STEPS[CATEGORY_GRANT],
            log_path=log_path,
            report=rep,
        )

    if first is None:
        return TriageResult(
            category=CATEGORY_ALIGNED,
            confidence="high",
            summary="全部逐动与总量均在阈值内，可直接登记黄金用例",
            evidence=evidence,
            next_steps=_NEXT_STEPS[CATEGORY_ALIGNED],
            log_path=log_path,
            report=rep,
        )

    if first.kind == "enemy_hit_mismatch":
        return TriageResult(
            category=CATEGORY_TIMING,
            confidence="high",
            summary=(
                f"敌方出招受击集合对不上（AV={first.av:.2f} log={first.gt_hits}人 "
                f"sim={first.sim_hits}人，skill={list(first.abilities) or '未知'}）"
            ),
            first=first,
            evidence=evidence,
            next_steps=_NEXT_STEPS[CATEGORY_TIMING],
            log_path=log_path,
            report=rep,
        )

    if first.kind == "action" and first.gt_hits != first.sim_hits:
        return TriageResult(
            category=CATEGORY_TIMING,
            confidence="high",
            summary=(
                f"同一动作 Hit 数不一致（AV={first.av:.2f} GT={first.gt_hits} "
                f"SIM={first.sim_hits}），属于行为/拆段时序问题"
            ),
            first=first,
            evidence=evidence,
            next_steps=_NEXT_STEPS[CATEGORY_TIMING],
            log_path=log_path,
            report=rep,
        )

    if rep.forced_or_failed > 0:
        details = list(rep.forced_spirit_details[:3])
        return TriageResult(
            category=CATEGORY_RNG,
            confidence="medium",
            summary=(
                f"存在 {rep.forced_or_failed} 条被强制/失败的随机真值记录，"
                "伤害差异不可归因于乘区，先补随机真值"
            ),
            first=first,
            evidence=evidence + [f"forced: {d}" for d in details],
            next_steps=_NEXT_STEPS[CATEGORY_RNG],
            log_path=log_path,
            report=rep,
        )

    hint, zone = _match_signature(first.ratio)
    if hint:
        return TriageResult(
            category=CATEGORY_NUMERIC,
            confidence="high",
            summary=f"命中乘区签名（zone={zone}，R={_fmt_ratio(first.ratio)}）：{hint}",
            first=first,
            evidence=evidence,
            next_steps=_NEXT_STEPS[CATEGORY_NUMERIC],
            signature_hint=hint,
            log_path=log_path,
            report=rep,
        )

    return TriageResult(
        category=CATEGORY_NUMERIC,
        confidence="medium",
        summary=(
            f"Hit 数一致但伤害不等（AV={first.av:.2f}，R={_fmt_ratio(first.ratio)}），"
            "属乘区/倍率偏差，按 breakdown 最大差值分项定位"
        ),
        first=first,
        evidence=evidence,
        next_steps=_NEXT_STEPS[CATEGORY_NUMERIC],
        log_path=log_path,
        report=rep,
    )


def classify_exception(exc: BaseException, *, log_path: str = "") -> TriageResult:
    """把运行期异常归类（未实现节点 / 录制数据缺失 / 引擎崩溃）。"""
    msg = str(exc)
    if isinstance(exc, NotImplementedError):
        return TriageResult(
            category=CATEGORY_UNIMPLEMENTED,
            confidence="high",
            summary=f"strict=True 触发未实现节点：{msg[:300]}",
            evidence=[f"{type(exc).__name__}: {msg[:600]}"],
            next_steps=_NEXT_STEPS[CATEGORY_UNIMPLEMENTED],
            log_path=log_path,
        )
    lowered = msg.lower()
    if isinstance(exc, ValueError) and any(
        key in lowered for key in ("pre_battle", "schema_version", "战前", "v2")
    ):
        return TriageResult(
            category=CATEGORY_RECORDING,
            confidence="high",
            summary=f"日志不满足最新 V2 契约：{msg[:300]}",
            evidence=[f"{type(exc).__name__}: {msg[:600]}"],
            next_steps=_NEXT_STEPS[CATEGORY_RECORDING],
            log_path=log_path,
        )
    return TriageResult(
        category=CATEGORY_ENGINE_ERROR,
        confidence="high",
        summary=f"引擎运行期异常：{type(exc).__name__}: {msg[:300]}",
        evidence=[f"{type(exc).__name__}: {msg[:600]}"],
        next_steps=_NEXT_STEPS[CATEGORY_ENGINE_ERROR],
        log_path=log_path,
    )


def triage_log(
    log_path: str,
    *,
    threshold: float = 1e-6,
    av_budget: Optional[float] = None,
    extra_maze_buff_ids: Sequence[int] = (),
    team_override: Optional[Sequence[str]] = None,
    db: Optional[Any] = None,
    loader: Optional[Any] = None,
) -> TriageResult:
    """跑一场 V2 日志对账并归类；异常同样转成分类结论而不是抛出。"""
    from .runner import reconcile_log

    try:
        rep = reconcile_log(
            log_path,
            db=db,
            loader=loader,
            team_override=team_override,
            force_data_driven=True,
            av_budget=av_budget,
            threshold=threshold,
            extra_maze_buff_ids=extra_maze_buff_ids,
        )
    except KeyboardInterrupt:
        raise
    except BaseException as exc:  # noqa: BLE001 - 分流器需要把所有异常都变成结论
        return classify_exception(exc, log_path=log_path)
    return classify_report(rep, threshold=threshold, log_path=log_path)
