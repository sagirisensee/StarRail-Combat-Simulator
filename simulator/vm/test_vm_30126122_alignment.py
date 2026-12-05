# coding: utf-8
"""关卡 30126122 官方 ConfigAbility VM 纯自动机械提取对账测试套件。"""

import os
import unittest
from typing import Optional

import pytest

from simulator.db.character_db import CharacterDB
from simulator.vm.loader import GameDataLoader
from simulator.vm.reconcile.golden_cases import assert_golden_alignment, get_golden_case
from simulator.vm.reconcile.runner import reconcile_log

ROOT_DIR = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

# 11 月实机录屏中知更鸟•晴歌佩戴光锥「爱如此刻永恒」(23052) 对应档案
class TestVMStage30126122Alignment(unittest.TestCase):
    """验证关卡 30126122 在官方 ConfigAbility VM + 纯机械日志提取（零手抄插件）下的轨迹、总伤与逐动对齐。"""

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
        max_tl_av: Optional[float] = None,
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
            max_tl_av=max_tl_av,
        )
        assert_golden_alignment(self, rep, case, tag=tag)

    @pytest.mark.slow
    def test_vm_20261114_155925(self) -> None:
        self._run_vm_case("155925", "battle_20261114_155925.jsonl")

    @pytest.mark.slow
    def test_vm_20261115_041608(self) -> None:
        self._run_vm_case("041608", "battle_20261115_041608.jsonl")


if __name__ == "__main__":
    unittest.main()
