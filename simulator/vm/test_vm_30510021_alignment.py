# coding: utf-8
"""关卡 30510021（异象仲裁）官方 ConfigAbility VM 纯自动机械提取对账测试套件。"""

import os
import unittest
from typing import Optional

import pytest

from simulator.db.character_db import CharacterDB
from simulator.vm.loader import GameDataLoader
from simulator.vm.reconcile.golden_cases import assert_golden_alignment, get_golden_case
from simulator.vm.reconcile.runner import reconcile_log

ROOT_DIR = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


class TestVMStage30510021Alignment(unittest.TestCase):
    """验证关卡 30510021（异象仲裁）在官方 ConfigAbility VM + 纯 V2 日志单遍回放下的全量对齐（< 0.0001%）。"""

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
    def test_vm_log_20261025_131019_alignment(self) -> None:
        self._run_vm_case("20261025_131019", "battle_20261025_131019.jsonl")

    @pytest.mark.slow
    def test_vm_log_20261026_062503_alignment(self) -> None:
        self._run_vm_case("20261026_062503", "battle_20261026_062503.jsonl")

    @pytest.mark.slow
    def test_vm_log_20261101_171232_alignment(self) -> None:
        self._run_vm_case("20261101_171232", "battle_20261101_171232.jsonl")

    @pytest.mark.slow
    def test_vm_log_20261027_012050_elation_alignment(self) -> None:
        self._run_vm_case("20261027_012050", "battle_20261027_012050.jsonl")


if __name__ == "__main__":
    unittest.main()
