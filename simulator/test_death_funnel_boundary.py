# coding: utf-8
"""阵亡收口状态机边界棘轮。

`simulator/death_funnel.py` 是亡语悬停 / 延迟击杀 / 待完成亡语动作的唯一策略入口。
本测试统计"其它模块直接触达这些标记字符串"的位置数，并把它当棘轮：

- 每个已知模块有上限预算，只许随迁移减少，不许增加；
- 出现新的模块直接触达标记 → 直接失败，必须改走 `death_funnel` 的读写函数。

这样"阵亡收口收敛成显式状态机"的进度是可度量的，而不是一次性大重构。
"""

from __future__ import annotations

import pathlib
import re
import unittest

ROOT = pathlib.Path(__file__).resolve().parent

MARKER_LITERAL_RE = re.compile(
    r"""["']_(?:in_deathrattle_limbo|pending_deathrattle_actions|"""
    r"""deferred_insert_death_killer|deferred_defeat_killer)["']"""
)

# 迁移中：这些模块尚未收口，预算只许下调。空字典表示全部收口完成。
DIRECT_ACCESS_BUDGET: dict[str, int] = {
    "simulator/combat_port.py": 2,
    "simulator/damage.py": 1,
    "simulator/lifecycle.py": 19,
    "simulator/vm/executor.py": 2,
    "simulator/vm/stage_runner.py": 4,
    "simulator/vm/target_alias.py": 8,
    "simulator/vm/ops/combat_ops.py": 8,
    "simulator/vm/ops/dynamic_ops.py": 1,
    "simulator/vm/ops/modifier_ops.py": 2,
    "simulator/vm/ops/predicates.py": 8,
    "simulator/vm/ops/stage_ops.py": 6,
    "simulator/vm/ops/turn_ops.py": 5,
}


def _count_direct_marker_accesses() -> dict[str, int]:
    counts: dict[str, int] = {}
    for path in sorted(ROOT.rglob("*.py")):
        rel = path.relative_to(ROOT.parent).as_posix()
        if path.name.startswith("test_") or path.name == "death_funnel.py":
            continue
        hits = len(MARKER_LITERAL_RE.findall(path.read_text(encoding="utf-8")))
        if hits:
            counts[rel] = hits
    return counts


class _DummyEntity:
    """最小的实体替身：只带 `death_funnel` 需要的属性。"""

    def __init__(self, hp: float = 0.0) -> None:
        self.current_hp = hp
        self.name = "dummy"


class TestDeathFunnelStateMachine(unittest.TestCase):
    def test_limbo_roundtrip(self) -> None:
        from simulator.death_funnel import (
            clear_deathrattle_limbo,
            enter_deathrattle_limbo,
            in_deathrattle_limbo,
        )

        ent = _DummyEntity()
        self.assertFalse(in_deathrattle_limbo(ent))
        enter_deathrattle_limbo(ent)
        self.assertTrue(in_deathrattle_limbo(ent))
        was_limbo, was_deferred = clear_deathrattle_limbo(ent)
        self.assertTrue(was_limbo)
        self.assertFalse(was_deferred)
        self.assertFalse(in_deathrattle_limbo(ent))

    def test_pending_actions_counter(self) -> None:
        from simulator.death_funnel import (
            decrement_deathrattle_actions,
            has_pending_deathrattle_actions,
            increment_deathrattle_actions,
            pending_deathrattle_actions,
        )

        ent = _DummyEntity()
        self.assertEqual(pending_deathrattle_actions(ent), 0)
        self.assertEqual(increment_deathrattle_actions(ent), 1)
        self.assertEqual(increment_deathrattle_actions(ent), 2)
        self.assertTrue(has_pending_deathrattle_actions(ent))
        self.assertEqual(decrement_deathrattle_actions(ent), 1)
        self.assertEqual(decrement_deathrattle_actions(ent), 0)
        self.assertEqual(decrement_deathrattle_actions(ent), 0)  # 钳位
        self.assertFalse(has_pending_deathrattle_actions(ent))

    def test_deferred_kill_roundtrip(self) -> None:
        from simulator.death_funnel import (
            consume_deferred_defeat_killer,
            consume_deferred_insert_killer,
            defer_defeat_kill,
            defer_insert_kill,
            deferred_defeat_killer,
            deferred_insert_killer,
            has_deferred_kill,
        )

        ent = _DummyEntity()
        self.assertFalse(has_deferred_kill(ent))
        defer_insert_kill(ent, "星神 阿哈")
        self.assertTrue(has_deferred_kill(ent))
        self.assertEqual(deferred_insert_killer(ent), "星神 阿哈")
        self.assertEqual(consume_deferred_insert_killer(ent), "星神 阿哈")
        self.assertFalse(has_deferred_kill(ent))

        defer_defeat_kill(ent, "银狼LV.999")
        self.assertEqual(deferred_defeat_killer(ent), "银狼LV.999")
        self.assertEqual(consume_deferred_defeat_killer(ent), "银狼LV.999")
        self.assertFalse(has_deferred_kill(ent))

    def test_alive_or_limbo(self) -> None:
        from simulator.death_funnel import (
            enter_deathrattle_limbo,
            is_entity_alive_or_limbo,
        )

        dead = _DummyEntity(hp=0.0)
        self.assertFalse(is_entity_alive_or_limbo(dead))
        enter_deathrattle_limbo(dead)
        self.assertTrue(is_entity_alive_or_limbo(dead))
        self.assertTrue(is_entity_alive_or_limbo(_DummyEntity(hp=10.0)))

    def test_state_snapshot(self) -> None:
        from simulator.death_funnel import defer_insert_kill, enter_deathrattle_limbo, state_of

        ent = _DummyEntity()
        enter_deathrattle_limbo(ent)
        defer_insert_kill(ent, "killer")
        snapshot = state_of(ent)
        self.assertEqual(
            snapshot,
            {"limbo": True, "pending": 0, "insert_killer": "killer", "defeat_killer": ""},
        )


class TestDeathFunnelBoundaryRatchet(unittest.TestCase):
    def test_no_new_module_reaches_markers_directly(self) -> None:
        counts = _count_direct_marker_accesses()
        unexpected = {path: cnt for path, cnt in counts.items() if path not in DIRECT_ACCESS_BUDGET}
        self.assertEqual(
            unexpected,
            {},
            "以下模块新增了对阵亡收口标记的直接访问，必须改走 simulator/death_funnel.py 的读写函数",
        )

    def test_direct_access_budget_never_grows(self) -> None:
        counts = _count_direct_marker_accesses()
        over_budget = {
            path: (cnt, DIRECT_ACCESS_BUDGET.get(path, 0))
            for path, cnt in counts.items()
            if cnt > DIRECT_ACCESS_BUDGET.get(path, 0)
        }
        self.assertEqual(
            over_budget,
            {},
            "阵亡收口标记的直接访问超出预算（path: 实际/预算），请改走 death_funnel 或下调预算",
        )


if __name__ == "__main__":
    unittest.main()
