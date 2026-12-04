# coding: utf-8
"""关卡 30326041-30326043（虚构叙事）官方 ConfigAbility VM 纯自动机械提取对账测试。"""

import os
import unittest
from typing import Optional

import pytest

from simulator.db.character_db import CharacterDB
from simulator.vm.loader import GameDataLoader
from simulator.vm.reconcile.runner import reconcile_log

ROOT_DIR = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


class TestVMStage30326041To43Alignment(unittest.TestCase):
    """验证虚构叙事 30326041-30326043 在官方 ConfigAbility VM + 纯 V2 日志单遍回放下的全量对齐与三方命中零错配。"""

    @classmethod
    def setUpClass(cls) -> None:
        cls.db = CharacterDB().load(os.path.join(ROOT_DIR, "data", "character_db_export.json"))
        cls.loader = GameDataLoader()

    def _run_vm_case(
        self,
        tag: str,
        filename: str,
        *,
        av_budget: Optional[float] = None,
        turn_limit: float = 1e-6,
    ) -> None:
        log_path = os.path.join(ROOT_DIR, "battle_logs", filename)
        rep = reconcile_log(
            log_path,
            db=self.db,
            loader=self.loader,
            force_data_driven=True,
            av_budget=av_budget,
            threshold=turn_limit,
        )

        self.assertEqual(rep.turn_matched, rep.turn_total)
        self.assertEqual(rep.ult_matched, rep.ult_total)
        self.assertEqual(rep.sp_granted, 0)
        self.assertEqual(rep.memoria_granted, 0.0)
        self.assertEqual(rep.presence_grants, 0)
        self.assertEqual(rep.forced_or_failed, 0)
        self.assertEqual(
            rep.enemy_hit_mismatches,
            [],
            f"{tag} 存在敌方三方命中审计错配: {rep.enemy_hit_mismatches}",
        )
        self.assertLess(
            rep.total_err,
            turn_limit,
            f"{tag} 全场总伤偏差过大: {rep.total_err:.6%} "
            f"(GT={rep.golden_total_damage:.2f}, SIM={rep.sim_total_damage:.2f})",
        )

        for td in rep.turn_diffs:
            self.assertLess(
                td.err,
                turn_limit,
                f"{tag} VM AV={td.av:.2f} 单动伤害偏差过大: {td.err:.6%} "
                f"(limit={turn_limit:.4%}, GT={td.gt_total:.2f}, SIM={td.sim_total:.2f})",
            )

    @pytest.mark.slow
    def test_vm_30326041_20261130_060208(self) -> None:
        self._run_vm_case("30326041_060208", "battle_20261130_060208.jsonl")

    @pytest.mark.slow
    def test_vm_30326042_20261203_030952(self) -> None:
        self._run_vm_case("30326042_030952", "battle_20261203_030952.jsonl", turn_limit=2e-5)

    @pytest.mark.slow
    def test_vm_30326043_20261203_031656(self) -> None:
        self._run_vm_case("30326043_031656", "battle_20261203_031656.jsonl")


if __name__ == "__main__":
    unittest.main()
