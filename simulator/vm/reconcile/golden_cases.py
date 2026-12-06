# coding: utf-8
"""全量 11 组 / 26 份 V2 实机对账黄金用例共享注册表。

由全部 `simulator/vm/test_vm_*_alignment.py` 单元测试与 `scripts/regression_matrix.py`
共同导入，确保限额、配装覆盖与通过判定口径完全一致、消除漂移。
"""

from __future__ import annotations

import pathlib
import unittest
from dataclasses import dataclass
from typing import TYPE_CHECKING, Dict, List, Optional, Tuple

if TYPE_CHECKING:
    from simulator.vm.reconcile.models import ReconcileReport

LoadoutSpec = Tuple[int, int, int, int, Tuple[Tuple[int, int], ...]]
LoadoutsMap = Dict[int, Tuple[int, int, int, int, List[Tuple[int, int]]]]


def loadouts_spec_to_dict(spec: Optional[Tuple[LoadoutSpec, ...]]) -> Optional[LoadoutsMap]:
    if not spec:
        return None
    return {
        uid: (uid, eid, lc_id, lc_s, [(rid, cnt) for rid, cnt in relics])
        for uid, eid, lc_id, lc_s, relics in spec
    }


def format_loadouts_cli(spec: Optional[Tuple[LoadoutSpec, ...]]) -> str:
    """格式化为 scripts/diff_log_turn.py --loadouts 可直接接收的字符串。"""
    if not spec:
        return ""
    items: List[str] = []
    for uid, eid, lc_id, lc_s, relics in spec:
        relic_str = "+".join(f"{rid}x{cnt}" for rid, cnt in relics)
        items.append(f"{uid}:{eid}:{lc_id}:{lc_s}:{relic_str}")
    return ";".join(items)


@dataclass(frozen=True)
class GoldenCase:
    suite: str
    stage_id: int
    log_file: str
    turn_limit: float = 1e-6
    total_limit: Optional[float] = 1e-6
    dot_limit: Optional[float] = None
    require_dot_diffs: bool = False
    check_ult_energy: bool = True
    loadouts_spec: Optional[Tuple[LoadoutSpec, ...]] = None
    skill_levels_spec: Optional[Tuple[Tuple[int, Tuple[Tuple[str, int], ...]], ...]] = None
    disabled_traces_spec: Optional[Tuple[Tuple[int, Tuple[str, ...]], ...]] = None

    @property
    def log_tag(self) -> str:
        stem = pathlib.Path(self.log_file).stem
        return stem[7:] if stem.startswith("battle_") else stem

    @property
    def key(self) -> str:
        return f"{self.stage_id}/{self.log_tag}"

    @property
    def check_total(self) -> bool:
        return self.total_limit is not None

    @property
    def check_dot(self) -> bool:
        return self.dot_limit is not None

    @property
    def loadouts(self) -> Optional[LoadoutsMap]:
        return loadouts_spec_to_dict(self.loadouts_spec)

    @property
    def loadouts_cli(self) -> str:
        return format_loadouts_cli(self.loadouts_spec)

    @property
    def skill_levels_by_uid(self) -> Optional[Dict[int, Dict[str, int]]]:
        if not self.skill_levels_spec:
            return None
        return {int(uid): {str(k): int(v) for k, v in pairs} for uid, pairs in self.skill_levels_spec}

    @property
    def disabled_traces_by_uid(self) -> Optional[Dict[int, Tuple[str, ...]]]:
        if not self.disabled_traces_spec:
            return None
        return {int(uid): tuple(str(x) for x in keys) for uid, keys in self.disabled_traces_spec}


# 11 组对齐测试套件（覆盖 battle_logs/ 下全部 26 份 V2 实机日志）
GOLDEN_CASES: Tuple[GoldenCase, ...] = (
    # 1. 1052096 (周本・万色返空主 DoT)
    GoldenCase(
        "1052096",
        1052096,
        "battle_20261126_060855.jsonl",
        turn_limit=1e-6,
        total_limit=1e-6,
        dot_limit=1e-6,
        require_dot_diffs=True,
    ),
    # 2. 1052106 (周本・贪欢的神颅 DoT)
    GoldenCase(
        "1052106",
        1052106,
        "battle_20261203_014306.jsonl",
        turn_limit=1e-6,
        total_limit=1e-6,
        dot_limit=1e-6,
        require_dot_diffs=True,
    ),
    # 3. 30126121（仅逐动断言，不单独断言 total_err）
    GoldenCase("30126121", 30126121, "battle_20261122_023506.jsonl", total_limit=None),
    # 4. 30126122（仅逐动断言）
    GoldenCase("30126122", 30126122, "battle_20261114_155925.jsonl", total_limit=None),
    GoldenCase("30126122", 30126122, "battle_20261115_041608.jsonl", total_limit=None),
    # 5. 30126123（仅逐动断言）
    GoldenCase("30126123", 30126123, "battle_20261122_023749.jsonl", total_limit=None),
    GoldenCase("30126123", 30126123, "battle_20261122_193501.jsonl", total_limit=None),
    # 6. 30325041-43（仅逐动断言）
    GoldenCase("30325041_43", 30325041, "battle_20261122_232910.jsonl", total_limit=None),
    GoldenCase("30325041_43", 30325042, "battle_20261122_233304.jsonl", total_limit=None),
    GoldenCase("30325041_43", 30325043, "battle_20261122_233727.jsonl", total_limit=None),
    # 7. 30326041-43
    GoldenCase("30326041_43", 30326041, "battle_20261130_060208.jsonl"),
    GoldenCase("30326041_43", 30326042, "battle_20261203_030952.jsonl"),
    GoldenCase("30326041_43", 30326043, "battle_20261203_031656.jsonl"),
    # 8. 30510021
    GoldenCase("30510021", 30510021, "battle_20261025_131019.jsonl"),
    GoldenCase("30510021", 30510021, "battle_20261026_062503.jsonl"),
    GoldenCase("30510021", 30510021, "battle_20261101_171232.jsonl"),
    GoldenCase("30510021", 30510021, "battle_20261027_012050.jsonl"),
    # 9. 30511012
    GoldenCase(
        "30511012",
        30511012,
        "battle_20261128_033442.jsonl",
        turn_limit=1e-6,
        total_limit=1e-6,
        dot_limit=1e-6,
        require_dot_diffs=False,
    ),
    GoldenCase(
        "30511012",
        30511012,
        "battle_20261207_044913.jsonl",
        turn_limit=1e-6,
        total_limit=1e-6,
        dot_limit=1e-6,
        require_dot_diffs=True,
        skill_levels_spec=((1104, (("Skill01", 1), ("Skill02", 3))),),
        disabled_traces_spec=((1104, ("PointB3",)),),
    ),
    GoldenCase(
        "30511012",
        30511012,
        "battle_20261207_045350.jsonl",
        turn_limit=1e-6,
        total_limit=1e-6,
        dot_limit=1e-6,
        require_dot_diffs=False,
        skill_levels_spec=((1004, (("Skill01", 1), ("Skill02", 6), ("Skill03", 6), ("SkillP01", 5))),),
        disabled_traces_spec=((1004, ("PointB3",)),),
    ),
    GoldenCase(
        "30511012",
        30511012,
        "battle_20261207_045951.jsonl",
        turn_limit=1e-6,
        total_limit=1e-6,
        dot_limit=1e-6,
        require_dot_diffs=False,
        skill_levels_spec=((1223, (("Skill01", 1), ("Skill02", 2), ("Skill03", 2), ("SkillP01", 2))),),
        disabled_traces_spec=((1223, ("PointB1", "PointB2", "PointB3")),),
    ),
    # 10. 30511021
    GoldenCase(
        "30511021",
        30511021,
        "battle_20261128_031017.jsonl",
    ),
    GoldenCase("30511021", 30511021, "battle_20261128_032529.jsonl"),
    # 11. 420564-84
    GoldenCase("420564_84", 420564, "battle_20261124_085116.jsonl"),
    GoldenCase("420564_84", 420574, "battle_20261124_085908.jsonl"),
    GoldenCase("420564_84", 420584, "battle_20261124_090259.jsonl"),
)


def _index_cases(cases: Tuple[GoldenCase, ...]) -> Dict[str, GoldenCase]:
    """按日志文件建索引；重复登记必须立即失败，避免静默覆盖导致用例丢失。"""
    index: Dict[str, GoldenCase] = {}
    for case in cases:
        if case.log_file in index:
            raise RuntimeError(f"GOLDEN_CASES 存在重复 log_file: {case.log_file}")
        index[case.log_file] = case
    return index


GOLDEN_CASES_BY_LOG: Dict[str, GoldenCase] = _index_cases(GOLDEN_CASES)


def get_golden_case(log_file: str) -> GoldenCase:
    try:
        return GOLDEN_CASES_BY_LOG[log_file]
    except KeyError:
        raise KeyError(f"未登记的黄金用例日志: {log_file}") from None


def check_golden_alignment(rep: "ReconcileReport", case: GoldenCase) -> Tuple[bool, List[str]]:
    """按 GoldenCase 限额与断言口径评估 ReconcileReport，返回 (passed, failure_reasons)。"""
    reasons: List[str] = []
    if rep.turn_matched != rep.turn_total:
        reasons.append(f"turn_matched {rep.turn_matched}/{rep.turn_total}")
    if rep.ult_matched != rep.ult_total:
        reasons.append(f"ult_matched {rep.ult_matched}/{rep.ult_total}")
    if rep.sp_granted != 0:
        reasons.append(f"sp_granted={rep.sp_granted}")
    # 与 assert_golden_alignment 保持完全一致：此处必须精确比较 0.0，
    # 否则矩阵可能放过 1e-10 级残值而单测 assertEqual 报错，造成口径漂移。
    if case.check_ult_energy and rep.ult_energy_granted != 0.0:
        reasons.append(f"ult_energy_granted={rep.ult_energy_granted}")
    if rep.memoria_granted != 0.0:
        reasons.append(f"memoria_granted={rep.memoria_granted}")
    if rep.presence_grants != 0:
        reasons.append(f"presence_grants={rep.presence_grants}")
    if rep.forced_or_failed != 0:
        reasons.append(f"forced_or_failed={rep.forced_or_failed}")
    if rep.enemy_hit_mismatches:
        reasons.append(f"enemy_hit_mismatches={len(rep.enemy_hit_mismatches)}")
    if case.total_limit is not None and rep.total_err >= case.total_limit:
        reasons.append(f"total_err={rep.total_err:.6%} >= {case.total_limit:.6%}")
    if rep.max_turn_err >= case.turn_limit:
        reasons.append(f"max_turn_err={rep.max_turn_err:.6%} >= {case.turn_limit:.6%}")
    if any(td.err >= case.turn_limit for td in rep.turn_diffs):
        if not any(r.startswith("max_turn_err=") for r in reasons):
            reasons.append(f"turn_diff >= {case.turn_limit:.6%}")
    if case.require_dot_diffs and not rep.dot_diffs:
        reasons.append("missing dot_diffs")
    if case.dot_limit is not None:
        max_dot_err = max((d.err for d in rep.dot_diffs), default=0.0)
        if max_dot_err >= case.dot_limit:
            reasons.append(f"max_dot_err={max_dot_err:.6%} >= {case.dot_limit:.6%}")
    return (not reasons), reasons


def assert_golden_alignment(
    tc: unittest.TestCase,
    rep: "ReconcileReport",
    case: GoldenCase,
    *,
    tag: str = "",
) -> None:
    """在 unittest 中按 GoldenCase 的精确口径执行全套断言。

    先复用 `check_golden_alignment` 作为唯一判定入口，保证矩阵与单测口径永远一致；
    随后再逐项 assert 以保留原有可读的 GT/SIM 差异信息。
    """
    prefix = tag or case.key
    passed, reasons = check_golden_alignment(rep, case)
    tc.assertTrue(passed, f"{prefix} 对账未通过: " + "; ".join(reasons))
    tc.assertEqual(rep.turn_matched, rep.turn_total)
    tc.assertEqual(rep.ult_matched, rep.ult_total)
    tc.assertEqual(rep.sp_granted, 0)
    if case.check_ult_energy:
        tc.assertEqual(rep.ult_energy_granted, 0.0)
    tc.assertEqual(rep.memoria_granted, 0.0)
    tc.assertEqual(rep.presence_grants, 0)
    tc.assertEqual(rep.forced_or_failed, 0)
    tc.assertEqual(
        rep.enemy_hit_mismatches,
        [],
        f"{prefix} 存在敌方三方命中审计错配: {rep.enemy_hit_mismatches}",
    )
    if case.total_limit is not None:
        tc.assertLess(
            rep.total_err,
            case.total_limit,
            f"{prefix} 全场总伤偏差过大: {rep.total_err:.6%} "
            f"(limit={case.total_limit:.4%}, GT={rep.golden_total_damage:.2f}, SIM={rep.sim_total_damage:.2f})",
        )
    tc.assertLess(
        rep.max_turn_err,
        case.turn_limit,
        f"{prefix} 最大单动误差过大: {rep.max_turn_err:.6%} (limit={case.turn_limit:.4%})",
    )
    for td in rep.turn_diffs:
        tc.assertLess(
            td.err,
            case.turn_limit,
            f"{prefix} AV={td.av:.2f} 单动偏差过大: {td.err:.6%} "
            f"(limit={case.turn_limit:.4%}, GT={td.gt_total:.2f}, SIM={td.sim_total:.2f})",
        )
    if case.require_dot_diffs:
        tc.assertTrue(rep.dot_diffs, f"{prefix} 应产出逐 AV DoT 对比摘要")
    if case.dot_limit is not None:
        for dd in rep.dot_diffs:
            tc.assertLess(
                dd.err,
                case.dot_limit,
                f"{prefix} AV={dd.av:.2f} DoT 偏差过大: {dd.err:.6%} "
                f"(limit={case.dot_limit:.4%}, GT={dd.gt_total:.2f}, SIM={dd.sim_total:.2f})",
            )
