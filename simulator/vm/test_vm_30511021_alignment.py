# coding: utf-8
"""关卡 30511021（异相仲裁·将星）纯数据驱动 VM 实机对账回归测试。"""

from __future__ import annotations

import os
import unittest

import pytest

from simulator.db.character_db import CharacterDB
from simulator.vm.loader import GameDataLoader
from simulator.vm.reconcile.golden_cases import assert_golden_alignment, get_golden_case
from simulator.vm.reconcile.runner import reconcile_log

ROOT_DIR = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


class TestVMStage30511021Alignment(unittest.TestCase):
    """验证关卡 30511021（星神★阿哈 / 火花 / 银狼LV.999 / 真珠）在纯数据驱动 VM 下的实机一致性。"""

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
        )
        assert_golden_alignment(self, rep, case)

    @pytest.mark.slow
    def test_30511021_nihilux_sparxie_sw999_pearl(self) -> None:
        self._run_alignment("battle_20261128_031017.jsonl")

    @pytest.mark.slow
    def test_30511021_dahlia_fugue_firefly_lingsha(self) -> None:
        self._run_alignment("battle_20261128_032529.jsonl")


if __name__ == "__main__":
    unittest.main()
