# coding: utf-8
"""关卡 30325041-30325043（虚构叙事三期）官方 ConfigAbility VM 纯自动机械提取对账测试。"""

import os
import unittest
from typing import Optional

import pytest

from simulator.db.character_db import CharacterDB
from simulator.vm.loader import GameDataLoader
from simulator.vm.reconcile.golden_cases import assert_golden_alignment, get_golden_case
from simulator.vm.reconcile.runner import reconcile_log

ROOT_DIR = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


class TestVMStage30325041To43Alignment(unittest.TestCase):
    """验证虚构叙事 30325041/30325042/30325043 在官方 ConfigAbility VM + 纯 V2 日志单遍回放下的全量对齐与三方命中零错配。"""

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
    ) -> None:
        case = get_golden_case(filename)
        log_path = os.path.join(ROOT_DIR, "battle_logs", filename)
        rep = reconcile_log(
            log_path,
            db=self.db,
            loader=self.loader,
            loadouts=case.loadouts,
            force_data_driven=True,
            av_budget=av_budget,
        )
        assert_golden_alignment(self, rep, case, tag=tag)

    @pytest.mark.slow
    def test_vm_30325041_20261122_232910(self) -> None:
        self._run_vm_case("30325041_232910", "battle_20261122_232910.jsonl")

    @pytest.mark.slow
    def test_vm_30325042_20261122_233304(self) -> None:
        self._run_vm_case("30325042_233304", "battle_20261122_233304.jsonl")

    @pytest.mark.slow
    def test_vm_30325043_20261122_233727(self) -> None:
        self._run_vm_case("30325043_233727", "battle_20261122_233727.jsonl")


if __name__ == "__main__":
    unittest.main()
