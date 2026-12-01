# coding: utf-8
"""关卡 30511012（异相仲裁·王棋）纯数据驱动 VM 实机对账回归测试。"""

from __future__ import annotations

import os
import unittest

import pytest

from simulator.db.character_db import CharacterDB
from simulator.vm.loader import GameDataLoader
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

    def _run_alignment(
        self,
        log_filename: str,
        team_names: list[str],
        *,
        extra_maze_buff_ids: tuple[int, ...] = (),
        total_limit: float = 5e-6,
        turn_limit: float = 2e-5,
        dot_limit: float = 2e-5,
    ) -> None:
        log_path = os.path.join(ROOT_DIR, "battle_logs", log_filename)
        if not os.path.exists(log_path):
            self.skipTest(f"未找到实机日志文件: {log_path}")

        rep = reconcile_log(
            log_path,
            db=self.db,
            loader=self.loader,
            team_override=team_names,
            force_data_driven=True,
            use_existing_plugin=False,
            threshold=turn_limit,
            extra_maze_buff_ids=extra_maze_buff_ids,
        )
        self.assertEqual(rep.turn_matched, rep.turn_total)
        self.assertEqual(rep.ult_matched, rep.ult_total)
        self.assertEqual(rep.sp_granted, 0)
        self.assertEqual(rep.ult_energy_granted, 0.0)
        self.assertEqual(rep.memoria_granted, 0.0)
        self.assertEqual(rep.presence_grants, 0)
        self.assertEqual(rep.forced_or_failed, 0)
        self.assertEqual(rep.enemy_hit_mismatches, [])
        self.assertLess(rep.total_err, total_limit)
        self.assertLess(rep.max_turn_err, turn_limit)
        for td in rep.turn_diffs:
            self.assertLess(
                td.err,
                turn_limit,
                f"av={td.av} 偏差超限: gt={td.gt_total} sim={td.sim_total} err={td.err}",
            )
        for dd in rep.dot_diffs:
            self.assertLess(
                dd.err,
                dot_limit,
                f"DoT av={dd.av} 偏差超限: gt={dd.gt_total} sim={dd.sim_total} err={dd.err}",
            )

    @pytest.mark.slow
    def test_30511012_dahlia_fugue_firefly_lingsha(self) -> None:
        self._run_alignment(
            "battle_20261128_033442.jsonl",
            ["大丽花", "忘归人", "流萤", "灵砂"],
            extra_maze_buff_ids=(3034013,),
        )


if __name__ == "__main__":
    unittest.main()
