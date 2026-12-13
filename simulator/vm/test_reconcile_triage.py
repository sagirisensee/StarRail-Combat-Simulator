# coding: utf-8
"""新日志分流器 (reconcile/triage.py) 单元测试。"""

from __future__ import annotations

import json
import unittest

from simulator.vm.reconcile.models import (
    ActionDiffEntry,
    EnemyHitMismatch,
    ReconcileReport,
    TurnDiffEntry,
)
from simulator.vm.reconcile.triage import (
    CATEGORY_ALIGNED,
    CATEGORY_ENGINE_ERROR,
    CATEGORY_GRANT,
    CATEGORY_NUMERIC,
    CATEGORY_RECORDING,
    CATEGORY_RNG,
    CATEGORY_TIMING,
    CATEGORY_UNIMPLEMENTED,
    classify_exception,
    classify_report,
    find_first_divergence,
)


def _report(
    *,
    turn_matched: int = 10,
    turn_total: int = 10,
    ult_matched: int = 2,
    ult_total: int = 2,
    sp_granted: int = 0,
    memoria_granted: float = 0.0,
    presence_grants: int = 0,
    forced_or_failed: int = 0,
    forced_spirit_details: tuple = (),
    golden_total_damage: float = 1000.0,
    sim_total_damage: float = 1000.0,
    total_err: float = 0.0,
    max_turn_err: float = 0.0,
    turn_diffs: list | None = None,
    action_diffs: list | None = None,
    enemy_hit_mismatches: list | None = None,
    ult_energy_granted: float = 0.0,
) -> ReconcileReport:
    return ReconcileReport(
        meta=None,  # type: ignore[arg-type]
        stage_mode="test",
        plugin_mode="data_driven",
        turn_matched=turn_matched,
        turn_total=turn_total,
        ult_matched=ult_matched,
        ult_total=ult_total,
        sp_granted=sp_granted,
        memoria_granted=memoria_granted,
        presence_grants=presence_grants,
        forced_or_failed=forced_or_failed,
        golden_total_damage=golden_total_damage,
        sim_total_damage=sim_total_damage,
        total_err=total_err,
        max_turn_err=max_turn_err,
        turn_diffs=list(turn_diffs or []),
        action_diffs=list(action_diffs or []),
        enemy_hit_mismatches=list(enemy_hit_mismatches or []),
        ult_energy_granted=ult_energy_granted,
        forced_spirit_details=list(forced_spirit_details),
    )


def _action(
    av: float,
    gt: float,
    sim: float,
    *,
    gt_hits: int = 1,
    sim_hits: int = 1,
    abilities: tuple = (),
    err: float | None = None,
) -> ActionDiffEntry:
    if err is None:
        err = abs(sim - gt) / gt if gt > 0 else (1.0 if sim > 0 else 0.0)
    return ActionDiffEntry(
        av=av,
        gt_action_id=1,
        sim_action_id=1,
        gt_total=gt,
        sim_total=sim,
        err=err,
        gt_hits=gt_hits,
        sim_hits=sim_hits,
        abilities=list(abilities),
        breakdown={},
    )


def _turn(av: float, gt: float, sim: float, *, err: float | None = None) -> TurnDiffEntry:
    if err is None:
        err = abs(sim - gt) / gt if gt > 0 else (1.0 if sim > 0 else 0.0)
    return TurnDiffEntry(
        av=av,
        gt_total=gt,
        sim_total=sim,
        err=err,
        attackers=["A"],
        breakdown={"A:Single": (gt, sim)},
    )


class TestFirstDivergence(unittest.TestCase):
    def test_returns_earliest_av(self) -> None:
        rep = _report(
            turn_diffs=[_turn(20.0, 100.0, 50.0), _turn(10.0, 100.0, 10.0)],
            action_diffs=[_action(20.0, 100.0, 50.0)],
        )
        first = find_first_divergence(rep, threshold=1e-6)
        assert first is not None
        self.assertEqual(first.av, 10.0)
        self.assertEqual(first.kind, "turn")

    def test_hit_mismatch_wins_same_av(self) -> None:
        rep = _report(
            turn_diffs=[_turn(12.5, 1000.0, 900.0)],
            enemy_hit_mismatches=[
                EnemyHitMismatch(av=12.5, enemy_name="怪", log_hits=("A", "B", "C"), sim_hits=("A",))
            ],
        )
        first = find_first_divergence(rep, threshold=1e-6)
        assert first is not None
        self.assertEqual(first.kind, "enemy_hit_mismatch")

    def test_none_when_within_threshold(self) -> None:
        rep = _report(turn_diffs=[_turn(10.0, 1000.0, 1000.0)])
        self.assertIsNone(find_first_divergence(rep, threshold=1e-6))


class TestClassifyReport(unittest.TestCase):
    def test_aligned(self) -> None:
        result = classify_report(_report(), threshold=1e-6)
        self.assertEqual(result.category, CATEGORY_ALIGNED)
        self.assertEqual(result.confidence, "high")
        self.assertTrue(result.aligned)

    def test_action_count_mismatch_is_timing(self) -> None:
        result = classify_report(_report(turn_matched=9, turn_total=10), threshold=1e-6)
        self.assertEqual(result.category, CATEGORY_TIMING)
        self.assertEqual(result.confidence, "high")

    def test_ult_count_mismatch_is_timing(self) -> None:
        result = classify_report(_report(ult_matched=1, ult_total=2), threshold=1e-6)
        self.assertEqual(result.category, CATEGORY_TIMING)

    def test_enemy_hit_mismatch_is_timing_even_with_numeric_delta(self) -> None:
        rep = _report(
            total_err=0.111111,
            turn_diffs=[_turn(12.5, 1000.0, 900.0)],
            action_diffs=[_action(12.5, 1000.0, 900.0)],
            enemy_hit_mismatches=[
                EnemyHitMismatch(
                    av=12.5,
                    enemy_name="全自动魔仙棒",
                    log_hits=("A", "B", "C"),
                    sim_hits=("A", "B"),
                    skill_key="Monster_W3_TV_03_Skill02_Phase01",
                )
            ],
        )
        result = classify_report(rep, threshold=1e-6)
        self.assertEqual(result.category, CATEGORY_TIMING)
        assert result.first is not None
        self.assertEqual(result.first.gt_hits, 3)
        self.assertEqual(result.first.sim_hits, 2)

    def test_action_hit_count_mismatch_is_timing(self) -> None:
        rep = _report(
            action_diffs=[_action(30.0, 600.0, 500.0, gt_hits=4, sim_hits=6)],
            turn_diffs=[_turn(30.0, 600.0, 500.0)],
        )
        result = classify_report(rep, threshold=1e-6)
        self.assertEqual(result.category, CATEGORY_TIMING)
        self.assertIn("Hit 数不一致", result.summary)

    def test_broken_multiplier_signature(self) -> None:
        # GT/SIM = 0.9 -> 韧性减伤多算一层
        rep = _report(action_diffs=[_action(15.0, 900.0, 1000.0)], turn_diffs=[_turn(15.0, 900.0, 1000.0)])
        result = classify_report(rep, threshold=1e-6)
        self.assertEqual(result.category, CATEGORY_NUMERIC)
        self.assertEqual(result.confidence, "high")
        self.assertIn("韧性", result.signature_hint)

    def test_resistance_signature(self) -> None:
        # GT/SIM = 1.25 -> 20% 抗性/减伤漏算
        rep = _report(action_diffs=[_action(15.0, 1250.0, 1000.0)])
        result = classify_report(rep, threshold=1e-6)
        self.assertEqual(result.category, CATEGORY_NUMERIC)
        self.assertEqual(result.confidence, "high")
        self.assertIn("抗性", result.signature_hint)

    def test_unknown_numeric_delta(self) -> None:
        rep = _report(action_diffs=[_action(15.0, 1063.8, 1000.0)])
        result = classify_report(rep, threshold=1e-6)
        self.assertEqual(result.category, CATEGORY_NUMERIC)
        self.assertEqual(result.confidence, "medium")
        self.assertEqual(result.signature_hint, "")

    def test_forced_rng_takes_precedence_over_numeric(self) -> None:
        rep = _report(
            forced_or_failed=2,
            forced_spirit_details=("[forced] av=9.00 sid=1 name=A fired_av=9.00",),
            action_diffs=[_action(9.0, 1300.0, 1000.0)],
        )
        result = classify_report(rep, threshold=1e-6)
        self.assertEqual(result.category, CATEGORY_RNG)
        self.assertEqual(result.confidence, "medium")

    def test_grant_leak(self) -> None:
        result = classify_report(_report(sp_granted=1), threshold=1e-6)
        self.assertEqual(result.category, CATEGORY_GRANT)
        self.assertIn("sp_granted=1", result.summary)

    def test_memoria_grant_leak(self) -> None:
        result = classify_report(_report(memoria_granted=0.5), threshold=1e-6)
        self.assertEqual(result.category, CATEGORY_GRANT)

    def test_to_dict_is_json_serializable(self) -> None:
        result = classify_report(
            _report(action_diffs=[_action(15.0, 1250.0, 1000.0)]),
            threshold=1e-6,
            log_path="battle_logs/x.jsonl",
        )
        payload = json.dumps(result.to_dict(), ensure_ascii=False)
        parsed = json.loads(payload)
        self.assertEqual(parsed["category"], CATEGORY_NUMERIC)
        self.assertEqual(parsed["first_divergence"]["av"], 15.0)


class TestClassifyException(unittest.TestCase):
    def test_unimplemented_node(self) -> None:
        result = classify_exception(NotImplementedError("未实现的 Task 类型: RPG.GameCore.LockStance"))
        self.assertEqual(result.category, CATEGORY_UNIMPLEMENTED)

    def test_recording_data(self) -> None:
        result = classify_exception(ValueError("V2 日志缺少 pre_battle 面板，拒绝静默降级"))
        self.assertEqual(result.category, CATEGORY_RECORDING)

    def test_engine_error(self) -> None:
        result = classify_exception(RuntimeError("boom"))
        self.assertEqual(result.category, CATEGORY_ENGINE_ERROR)


if __name__ == "__main__":
    unittest.main()
