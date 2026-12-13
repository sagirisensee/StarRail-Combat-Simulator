# coding: utf-8
"""关卡 30326041-30326043（虚构叙事）官方 ConfigAbility VM 纯自动机械提取对账测试。"""

import os
import unittest
from typing import Optional

import pytest

from simulator.db.character_db import CharacterDB
from simulator.vm.loader import GameDataLoader
from simulator.vm.reconcile.golden_cases import assert_golden_alignment, get_golden_case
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
    def test_vm_30326041_20261130_060208(self) -> None:
        self._run_vm_case("30326041_060208", "battle_20261130_060208.jsonl")

    @pytest.mark.slow
    def test_vm_30326042_20261203_030952(self) -> None:
        self._run_vm_case("30326042_030952", "battle_20261203_030952.jsonl")

    @pytest.mark.slow
    def test_vm_30326043_20261203_031656(self) -> None:
        self._run_vm_case("30326043_031656", "battle_20261203_031656.jsonl")

    @pytest.mark.slow
    def test_vm_30326043_20261211_140857(self) -> None:
        self._run_vm_case("30326043_140857", "battle_20261211_140857.jsonl")


if __name__ == "__main__":
    unittest.main()
