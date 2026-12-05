# coding: utf-8
"""关卡 1052106（周本・贪欢的神颅，卡芙卡 / 黑天鹅 / 海瑟音 / 藿藿 DoT 队）官方 ConfigAbility VM 全自动对账测试。"""

import os
import unittest

import pytest

from simulator.db.character_db import CharacterDB
from simulator.vm.loader import GameDataLoader
from simulator.vm.reconcile.golden_cases import assert_golden_alignment, get_golden_case
from simulator.vm.reconcile.models import DEFAULT_CHAR_DB_PATH
from simulator.vm.reconcile.runner import reconcile_log

ROOT_DIR = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


class TestVM1052106Alignment(unittest.TestCase):
    """验证关卡 1052106（V2 实机录屏，含 151104 全局技能与欢愉/手枪对战事件）在官方 VM 下的全量对齐。"""

    @classmethod
    def setUpClass(cls) -> None:
        cls.db = CharacterDB().load(DEFAULT_CHAR_DB_PATH)
        cls.loader = GameDataLoader()

    @pytest.mark.slow
    def test_vm_log_20261203_014306_alignment(self) -> None:
        case = get_golden_case("battle_20261203_014306.jsonl")
        log_path = os.path.join(ROOT_DIR, "battle_logs", case.log_file)
        rep = reconcile_log(
            log_path,
            db=self.db,
            loader=self.loader,
            loadouts=case.loadouts,
            force_data_driven=True,
        )
        assert_golden_alignment(self, rep, case, tag="1052106")
