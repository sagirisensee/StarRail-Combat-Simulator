# coding: utf-8
"""关卡 30511012（异相仲裁·王棋）纯数据驱动 VM 实机对账回归测试。"""

from __future__ import annotations

import os
import unittest

import pytest

from simulator.db.character_db import CharacterDB
from simulator.vm.loader import GameDataLoader
from simulator.vm.reconcile.golden_cases import assert_golden_alignment, get_golden_case
from simulator.vm.reconcile.runner import reconcile_log

ROOT_DIR = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


class TestVMStage30511012Alignment(unittest.TestCase):
    """验证关卡 30511012（大丽花 / 忘归人 / 流萤 / 灵砂）在纯数据驱动 VM 下的实机一致性。

    注：该日志中大丽花（1.755960 -> 1.756000）与流萤部分回合（5.447950 -> 5.448000）
    存在实机底层 <= 5e-5 的 BE 0.001 边界贴齐尾差，导致总伤误差约 0.000401%、
    单动最大误差约 0.001387%；其余全部回合、行动轴、DoT 与受击序列均精确对齐。
    """

    @classmethod
    def setUpClass(cls) -> None:
        cls.db = CharacterDB().load(os.path.join(ROOT_DIR, "data", "character_db_export.json"))
        cls.loader = GameDataLoader()

    def _run_alignment(self, log_filename: str) -> None:
        case = get_golden_case(log_filename)
        log_path = os.path.join(ROOT_DIR, "battle_logs", log_filename)
        if not os.path.exists(log_path):
            self.skipTest(f"未找到实机日志文件: {log_path}")

        rep = reconcile_log(
            log_path,
            db=self.db,
            loader=self.loader,
            loadouts=case.loadouts,
            force_data_driven=True,
            skill_levels_by_uid=case.skill_levels_by_uid,
            disabled_traces_by_uid=case.disabled_traces_by_uid,
        )
        assert_golden_alignment(self, rep, case)

    @pytest.mark.slow
    def test_30511012_dahlia_fugue_firefly_lingsha(self) -> None:
        self._run_alignment("battle_20261128_033442.jsonl")

    @pytest.mark.slow
    def test_30511012_fuxuan_yunli_gepard(self) -> None:
        self._run_alignment("battle_20261207_044913.jsonl")

    @pytest.mark.slow
    def test_30511012_silwolf_welt_danhengpt(self) -> None:
        self._run_alignment("battle_20261207_045350.jsonl")

    @pytest.mark.slow
    def test_30511012_moze_castorice_hyacine_sunday(self) -> None:
        self._run_alignment("battle_20261207_045951.jsonl")


if __name__ == "__main__":
    unittest.main()
