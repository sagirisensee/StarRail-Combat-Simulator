# coding: utf-8
"""关卡玩法识别映射、评分模式定义与混沌波次轮次计算公共模块。"""
from __future__ import annotations

from typing import Dict, Optional, Tuple

CHALLENGE_MODE_LABELS: Dict[str, str] = {
    "MoC": "混沌回忆",
    "Peak": "异相仲裁",
    "AS": "末日幻影",
    "PF": "虚构叙事",
    "Other": "常规关卡",
}

VALID_SCORING_MODES: Tuple[str, ...] = (
    "moc_cycle",
    "anomaly_av",
    "as_av",
    "pf_score",
)

SCORING_MODE_LABELS: Dict[str, str] = {
    "moc_cycle": "混沌轮次优先",
    "anomaly_av": "全局 AV 竞速",
    "as_av": "末日极速 AV",
    "pf_score": "虚构总伤积分",
}

SCORING_MODE_DESCRIPTIONS: Dict[str, str] = {
    "moc_cycle": "换波重置轮次 AV：优先压低混沌累计轮次 (0T/1T) 与末波 AV，允许前波攒资源 / 波尾留大进下波爆发",
    "anomaly_av": "换波不重置 AV：优先压低全局轮次与总 AV，兼顾总伤与战技消耗",
    "as_av": "末日幻影纯 AV 竞速：总 AV 越低积分越高（不按 150/100 轮次阶梯截断）",
    "pf_score": "虚构叙事积分优先：优先清空波次；预算内未清空时优先更高清怪进度与总伤害",
}


def challenge_mode_label(challenge_mode: Optional[str]) -> str:
    """返回玩法模式中文展示名。"""
    key = str(challenge_mode or "Other").strip() or "Other"
    return CHALLENGE_MODE_LABELS.get(key, CHALLENGE_MODE_LABELS["Other"])


def scoring_mode_label(scoring_mode: Optional[str]) -> str:
    """返回评分模式中文展示名。"""
    key = str(scoring_mode or "anomaly_av").strip().lower()
    return SCORING_MODE_LABELS.get(key, SCORING_MODE_LABELS["anomaly_av"])


def default_scoring_mode_for_challenge(challenge_mode: Optional[str]) -> str:
    """根据官方玩法模式映射默认适用的自动搜轴评分模式。"""
    key = str(challenge_mode or "Other").strip()
    if key == "MoC":
        return "moc_cycle"
    if key == "AS":
        return "as_av"
    if key == "PF":
        return "pf_score"
    return "anomaly_av"


def resolve_scoring_mode(
    requested: Optional[str],
    challenge_mode: Optional[str] = None,
) -> str:
    """解析最终生效的评分模式；传入 `None` / `'auto'` / 非法值时自动按关卡玩法推断。"""
    raw = str(requested or "").strip().lower()
    if raw in VALID_SCORING_MODES:
        return raw
    return default_scoring_mode_for_challenge(challenge_mode)


def wave_cycle_from_elapsed(elapsed_av: float) -> int:
    """按单波内经过的行动值计算混沌轮次（首轮 <=150 AV 为 0T，后续每 +100 AV 记 +1T，右端点闭区间）。"""
    elapsed = max(0.0, float(elapsed_av))
    if elapsed <= 150.0 + 1e-9:
        return 0
    return 1 + int(max(0.0, elapsed - 150.0 - 1e-9) // 100.0)
