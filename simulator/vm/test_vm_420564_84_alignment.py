# coding: utf-8
"""关卡 420564 / 420574 / 420584（末日幻影）官方 ConfigAbility VM 纯自动机械提取对账测试。"""

import os
import unittest
from typing import Optional

import pytest

from simulator.db.character_db import CharacterDB
from simulator.vm.loader import GameDataLoader
from simulator.vm.reconcile.golden_cases import assert_golden_alignment, get_golden_case
from simulator.vm.reconcile.runner import reconcile_log

ROOT_DIR = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


class TestVMStage420564To84Alignment(unittest.TestCase):
    """验证末日幻影 420564 / 420574 / 420584 在官方 ConfigAbility VM + 纯 V2 日志单遍回放下的全量对齐与三方命中零错配。"""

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
    def test_vm_420584_20261124_090259(self) -> None:
        self._run_vm_case("420584_090259", "battle_20261124_090259.jsonl")

    @pytest.mark.slow
    def test_vm_420574_20261124_085908(self) -> None:
        self._run_vm_case("420574_085908", "battle_20261124_085908.jsonl")

    @pytest.mark.slow
    def test_vm_420564_20261124_085116(self) -> None:
        self._run_vm_case("420564_085116", "battle_20261124_085116.jsonl")


if __name__ == "__main__":
    unittest.main()
