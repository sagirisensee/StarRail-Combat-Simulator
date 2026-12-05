# coding: utf-8
"""关卡 1052096（周本・万色返空主，归寂 / 海瑟音 DoT 队）官方 ConfigAbility VM 全自动对账测试套件。"""

import os
import unittest

import pytest

from simulator.db.character_db import CharacterDB
from simulator.vm.loader import GameDataLoader
from simulator.vm.reconcile.golden_cases import assert_golden_alignment, get_golden_case
from simulator.vm.reconcile.models import DEFAULT_CHAR_DB_PATH
from simulator.vm.reconcile.runner import reconcile_log

ROOT_DIR = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


class TestVM1052096Alignment(unittest.TestCase):
    """验证关卡 1052096（DoT 队实机录屏）在官方 VM + 纯机械提取 + Layer-4 DoT RNG 求解下的全量对齐（< 0.0001%）。"""

    @classmethod
    def setUpClass(cls) -> None:
        cls.db = CharacterDB().load(DEFAULT_CHAR_DB_PATH)
        cls.loader = GameDataLoader()

    @pytest.mark.slow
    def test_vm_log_20261126_060855_alignment(self) -> None:
        case = get_golden_case("battle_20261126_060855.jsonl")
        log_path = os.path.join(ROOT_DIR, "battle_logs", case.log_file)
        rep = reconcile_log(
            log_path,
            db=self.db,
            loader=self.loader,
            loadouts=case.loadouts,
            force_data_driven=True,
        )
        assert_golden_alignment(self, rep, case, tag="1052096")
