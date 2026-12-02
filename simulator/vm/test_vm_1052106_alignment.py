# coding: utf-8
"""关卡 1052106（周本・贪欢的神颅，卡芙卡 / 黑天鹅 / 海瑟音 / 藿藿 DoT 队）官方 ConfigAbility VM 全自动对账测试。"""

import os
import unittest

import pytest

from simulator.db.character_db import CharacterDB
from simulator.vm.loader import GameDataLoader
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
        log_path = os.path.join(ROOT_DIR, "battle_logs", "battle_20261203_014306.jsonl")
        rep = reconcile_log(
            log_path,
            db=self.db,
            loader=self.loader,
            force_data_driven=True,
            threshold=1e-6,
        )

        self.assertEqual(rep.turn_matched, rep.turn_total)
        self.assertEqual(rep.ult_matched, rep.ult_total)
        self.assertEqual(rep.sp_granted, 0)
        self.assertEqual(rep.ult_energy_granted, 0.0)
        self.assertEqual(rep.memoria_granted, 0.0)
        self.assertEqual(rep.presence_grants, 0)
        self.assertEqual(rep.forced_or_failed, 0)
        self.assertEqual(
            rep.enemy_hit_mismatches,
            [],
            f"1052106 存在敌方三方命中审计错配: {rep.enemy_hit_mismatches}",
        )
        self.assertLess(
            rep.total_err,
            1e-6,
            f"1052106 总伤误差过大: {rep.total_err:.6%} (GT={rep.golden_total_damage:.2f}, SIM={rep.sim_total_damage:.2f})",
        )
        self.assertLess(
            rep.max_turn_err,
            1e-6,
            f"1052106 最大单动误差过大: {rep.max_turn_err:.6%}",
        )
        self.assertTrue(rep.dot_diffs, "1052106 应产出逐 AV DoT 对比摘要")
        for d in rep.dot_diffs:
            self.assertLess(
                d.err,
                1e-6,
                f"1052106 AV={d.av:.2f} DoT 偏差过大: {d.err:.6%} (GT={d.gt_total:.2f}, SIM={d.sim_total:.2f})",
            )
