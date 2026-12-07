# coding: utf-8
"""调度器核心机制单测：五级优先级、追击四段位循环左移、连续行动锁、追加回合与拉条/推条。"""

import json
import os
import unittest
from typing import List

from simulator.actions import ActionKind, ActionScheduleCategory, FollowUpPhase
from simulator.core import TurnSimulator
from simulator.entity import Entity
from simulator.priority_table import INSERT_ABILITY_PRIORITY_TABLE
from simulator.scheduler import ScheduledActionIntent
from simulator.status import Modifier, ModifierOp, StatType, StatusInstance


def _make_dummy_entity(
    name: str,
    *,
    speed: float = 100.0,
    is_enemy: bool = False,
    phase: FollowUpPhase | None = None,
) -> Entity:
    ent = Entity(
        name=name,
        base_speed=speed,
        base_atk=1000.0,
        max_hp=5000.0,
        current_hp=5000.0,
        is_enemy=is_enemy,
    )
    if phase is not None:
        ent.follow_up_phase = phase
    return ent


class TestSchedulerMechanics(unittest.TestCase):
    def test_five_tier_priority_and_preempt_follow_up(self) -> None:
        """验证五级队列优先级：preempt即时追加 > 追击 > 默认即时追加 > 预约队列(大招/自动战技/欢愉/预约追加) > 旅姬追加。"""
        a = _make_dummy_entity("角色A", speed=120.0)
        b = _make_dummy_entity("角色B", speed=110.0)
        enemy = _make_dummy_entity("木桩", speed=90.0, is_enemy=True)
        sim = TurnSimulator(entities=[a, b, enemy], use_techniques=False, auto_ult=False)

        order: List[str] = []
        sched = sim.scheduler
        # 故意乱序入队同一介入波次
        sched.enqueue("角色A", lambda: order.append("voyage"), category=ActionScheduleCategory.VOYAGE_EXTRA_TURN)
        sched.enqueue("角色A", lambda: order.append("res_et"), category=ActionScheduleCategory.RESERVED_EXTRA_TURN)
        sched.enqueue("角色A", lambda: order.append("elation"), category=ActionScheduleCategory.ELATION_SKILL)
        sched.enqueue("角色A", lambda: order.append("auto_skill"), category=ActionScheduleCategory.AUTO_SKILL)
        sched.enqueue("角色A", lambda: order.append("ult"), category=ActionScheduleCategory.ULTIMATE)
        sched.enqueue("角色A", lambda: order.append("imm_normal"), category=ActionScheduleCategory.IMMEDIATE_EXTRA_TURN, preempt_follow_up=False)
        sched.enqueue("角色B", lambda: order.append("fua"), category=ActionScheduleCategory.FOLLOW_UP)
        sched.enqueue("角色A", lambda: order.append("imm_preempt"), category=ActionScheduleCategory.IMMEDIATE_EXTRA_TURN, preempt_follow_up=True)

        res = sched.drain_with_status()
        self.assertFalse(res.blocked)
        self.assertEqual(res.executed_count, 8)
        self.assertEqual(
            order,
            ["imm_preempt", "fua", "imm_normal", "ult", "auto_skill", "elation", "res_et", "voyage"],
        )

    def test_followup_four_phase_sort_and_normal_circular_left_shift(self) -> None:
        """验证同波次追击四段位排序 (FAST -> NORMAL循环左移 -> SLOW -> COUNTER) 与跨波次严格 FIFO。"""
        p1 = _make_dummy_entity("一号位", phase=FollowUpPhase.NORMAL)
        p2 = _make_dummy_entity("二号位", phase=FollowUpPhase.NORMAL)
        p3 = _make_dummy_entity("三号位", phase=FollowUpPhase.NORMAL)
        fast = _make_dummy_entity("快速追击", phase=FollowUpPhase.FAST)
        slow = _make_dummy_entity("慢速追击", phase=FollowUpPhase.SLOW)
        cnt = _make_dummy_entity("反击位", phase=FollowUpPhase.COUNTER)
        enemy = _make_dummy_entity("木桩", is_enemy=True)
        sim = TurnSimulator(entities=[p1, p2, p3, fast, slow, cnt, enemy], use_techniques=False, auto_ult=False)

        order: List[str] = []
        sched = sim.scheduler
        # 第一波次：所有段位混序入队
        sched.enqueue("反击位", lambda: order.append("cnt"), category=ActionScheduleCategory.FOLLOW_UP)
        sched.enqueue("慢速追击", lambda: order.append("slow"), category=ActionScheduleCategory.FOLLOW_UP)
        sched.enqueue("一号位", lambda: order.append("n1"), category=ActionScheduleCategory.FOLLOW_UP)
        sched.enqueue("三号位", lambda: order.append("n3"), category=ActionScheduleCategory.FOLLOW_UP)
        sched.enqueue("二号位", lambda: order.append("n2"), category=ActionScheduleCategory.FOLLOW_UP)
        sched.enqueue("快速追击", lambda: order.append("fast"), category=ActionScheduleCategory.FOLLOW_UP)
        sched.commit_staging_wave()

        # 第二波次：即便来了 FAST，也必须严格排在第一波次之后 (FIFO)
        sched.enqueue("快速追击", lambda: order.append("wave2_fast"), category=ActionScheduleCategory.FOLLOW_UP)
        sched.drain()

        # NORMAL 组 [一号位, 二号位, 三号位] 循环左移 -> [二号位, 三号位, 一号位]
        self.assertEqual(order, ["fast", "n2", "n3", "n1", "slow", "cnt", "wave2_fast"])

    def test_continuous_action_hold_head_of_line_blocking(self) -> None:
        """验证连续行动锁：队首为 ULTIMATE 可穿透执行；队首为非 ULTIMATE 时整条预约队列被阻塞，释放后按原 FIFO 排空。"""
        a = _make_dummy_entity("角色A", speed=120.0)
        enemy = _make_dummy_entity("木桩", speed=90.0, is_enemy=True)
        sim = TurnSimulator(entities=[a, enemy], use_techniques=False, auto_ult=False)

        order: List[str] = []
        sched = sim.scheduler

        # 波次 1：先预约一个 RESERVED_EXTRA_TURN，再在波次 2 预约一个 ULTIMATE
        sched.enqueue("角色A", lambda: order.append("res_et"), category=ActionScheduleCategory.RESERVED_EXTRA_TURN)
        sched.commit_staging_wave()
        sched.enqueue("角色A", lambda: order.append("ult_behind"), category=ActionScheduleCategory.ULTIMATE)
        sched.commit_staging_wave()

        with sched.hold_continuous_action():
            self.assertFalse(sched.has_executable_pending())
            res_blocked = sched.drain_with_status()
            self.assertTrue(res_blocked.blocked)
            self.assertEqual(res_blocked.executed_count, 0)
            self.assertEqual(order, [])

        # 解除锁定后严格按原 FIFO 顺序依次释放
        self.assertTrue(sched.has_executable_pending())
        res_free = sched.drain_with_status()
        self.assertFalse(res_free.blocked)
        self.assertEqual(order, ["res_et", "ult_behind"])

    def test_extra_turn_preserves_buff_duration_and_timeline_av(self) -> None:
        """验证即时追加回合不消耗常规 Buff 持续回合数，也不重置实体在时间轴上的剩余 AV。"""
        a = _make_dummy_entity("角色A", speed=100.0)
        enemy = _make_dummy_entity("木桩", speed=80.0, is_enemy=True)
        sim = TurnSimulator(entities=[a, enemy], use_techniques=False, auto_ult=False)

        sim.status_mgr.add_status(
            StatusInstance(
                id="test_regular_buff",
                name="测试常规增益",
                source=a,
                target=a,
                category="buff",
                duration=2,
                modifiers=[Modifier(stat=StatType.ATK_PERCENT, op=ModifierOp.ADD, value=0.30)],
            )
        )
        av_before = a.remaining_av

        executed = []
        sim.scheduler.enqueue(
            "角色A",
            lambda: executed.append(True),
            category=ActionScheduleCategory.IMMEDIATE_EXTRA_TURN,
            action_kind=ActionKind.SKILL,
        )
        sim.scheduler.drain()

        self.assertEqual(len(executed), 1)
        self.assertAlmostEqual(a.remaining_av, av_before, places=6)
        st = next((s for s in sim.status_mgr.get_statuses("角色A") if s.id == "test_regular_buff"), None)
        self.assertIsNotNone(st)
        self.assertEqual(st.duration, 2)

    def test_action_advance_clamp_and_delay(self) -> None:
        """验证拉条 100% 将 AV 钳位至 0 且不产生负值，推条 50% 正确增加 base_av * 0.5。"""
        a = _make_dummy_entity("角色A", speed=100.0)  # base_av = 100.0
        enemy = _make_dummy_entity("木桩", speed=80.0, is_enemy=True)
        sim = TurnSimulator(entities=[a, enemy], use_techniques=False, auto_ult=False)

        self.assertAlmostEqual(a.remaining_av, 100.0, places=4)
        sim.port.advance("角色A", "角色A", 1.0)
        self.assertAlmostEqual(a.remaining_av, 0.0, places=4)

        sim.port.delay("木桩", "角色A", 0.5)
        self.assertAlmostEqual(a.remaining_av, 50.0, places=4)

    def test_has_pending_ahead_of_staging_ult(self) -> None:
        """验证仅含同波次 RESERVED/VOYAGE 暂存意图时不阻断环境终结技入队；含更高优暂存或已提交队列时阻断。"""
        a = _make_dummy_entity("角色A", speed=100.0)
        enemy = _make_dummy_entity("木桩", speed=80.0, is_enemy=True)
        sim = TurnSimulator(entities=[a, enemy], use_techniques=False, auto_ult=False)
        sched = sim.scheduler

        self.assertFalse(sched.has_pending_ahead_of_staging_ult())

        sched.enqueue("角色A", lambda: None, category=ActionScheduleCategory.RESERVED_EXTRA_TURN)
        sched.enqueue("角色A", lambda: None, category=ActionScheduleCategory.VOYAGE_EXTRA_TURN)
        self.assertTrue(sched.has_pending())
        self.assertFalse(sched.has_pending_ahead_of_staging_ult())

        sched.enqueue("角色A", lambda: None, category=ActionScheduleCategory.ULTIMATE)
        self.assertTrue(sched.has_pending_ahead_of_staging_ult())

        sched._staging_intents.clear()
        sched.enqueue("角色A", lambda: None, category=ActionScheduleCategory.RESERVED_EXTRA_TURN)
        self.assertFalse(sched.has_pending_ahead_of_staging_ult())
        sched.commit_staging_wave()
        self.assertTrue(sched.has_pending_ahead_of_staging_ult())

        # _immediate_queue 非空时不阻断暂存区终结技入队，且 drain 严格保持 IMMEDIATE -> ULTIMATE -> RESERVED_EXTRA_TURN 顺序
        sched._staging_intents.clear()
        sched._followup_queue.clear()
        sched._reserved_queue.clear()
        sched._voyage_queue.clear()
        sched._immediate_queue.clear()
        exec_order: List[str] = []
        sched.enqueue(
            "__LEVEL__",
            lambda: exec_order.append("imm"),
            category=ActionScheduleCategory.IMMEDIATE_EXTRA_TURN,
            priority_key="MonsterSummon",
        )
        sched.commit_staging_wave()
        sched.enqueue("角色A", lambda: exec_order.append("res_et"), category=ActionScheduleCategory.RESERVED_EXTRA_TURN)
        self.assertFalse(sched.has_pending_ahead_of_staging_ult())
        sched.enqueue("角色A", lambda: exec_order.append("ult"), category=ActionScheduleCategory.ULTIMATE)
        sched.drain()
        self.assertEqual(exec_order, ["imm", "ult", "res_et"])

    def test_official_priority_table_matches_priority_config_json(self) -> None:
        """校验单一事实源 INSERT_ABILITY_PRIORITY_TABLE 与官方 PriorityConfig.json 完全一致，并支持动态重映射。"""
        root_dir = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
        cfg_path = os.path.join(root_dir, "data", "TurnBasedGameData", "Config", "GlobalConfig", "PriorityConfig.json")
        with open(cfg_path, encoding="utf-8") as f:
            raw_keys = json.load(f)["ConfigList"]["InsertAbilityPriority"]["PriorityKeys"]
        self.assertEqual(INSERT_ABILITY_PRIORITY_TABLE, raw_keys)

        a = _make_dummy_entity("角色A", speed=120.0)
        enemy = _make_dummy_entity("木桩", speed=90.0, is_enemy=True)
        sim = TurnSimulator(entities=[a, enemy], use_techniques=False, auto_ult=False)
        sched = sim.scheduler

        summon_it = ScheduledActionIntent(actor_id="__LEVEL__", callback=lambda: None, priority_key="MonsterSummon")
        use_elation_it = ScheduledActionIntent(actor_id="角色A", callback=lambda: None, priority_key="UseElationSkill")
        self.assertEqual(sched.resolve_priority_rank(summon_it), 246)
        self.assertEqual(sched.resolve_priority_rank(use_elation_it), 44)

        sched.set_priority_overrides(
            {
                "MonsterSummon": "DuringElationTime_MonsterSummon",
                "UseElationSkill": "DuringElationTime_UseElationSkill",
            }
        )
        self.assertEqual(sched.resolve_priority_rank(summon_it), 80)
        self.assertEqual(sched.resolve_priority_rank(use_elation_it), 81)

        sched.reset_priority_overrides()
        self.assertEqual(sched.resolve_priority_rank(summon_it), 246)
        self.assertEqual(sched.resolve_priority_rank(use_elation_it), 44)

    def test_deathrattle_fence_blocks_monster_summon_until_limbo_clears(self) -> None:
        """亡语栅栏单测：即使 MonsterSummon 先入队，也必须等待 MonsterDeathRattle* 与 _in_deathrattle_limbo 清空后才执行。"""
        a = _make_dummy_entity("角色A", speed=120.0)
        enemy = _make_dummy_entity("濒死怪", speed=90.0, is_enemy=True)
        enemy.current_hp = 0.0
        enemy._in_deathrattle_limbo = True  # type: ignore[attr-defined]
        enemy._pending_deathrattle_actions = 2  # type: ignore[attr-defined]
        sim = TurnSimulator(entities=[a, enemy], use_techniques=False, auto_ult=False)
        sched = sim.scheduler

        order: List[str] = []

        def _do_dr() -> None:
            order.append("deathrattle")
            enemy._pending_deathrattle_actions = max(0, enemy._pending_deathrattle_actions - 1)  # type: ignore[attr-defined]
            if enemy._pending_deathrattle_actions == 0:  # type: ignore[attr-defined]
                enemy._in_deathrattle_limbo = False  # type: ignore[attr-defined]

        def _do_dr_together() -> None:
            order.append("deathrattle_together")
            enemy._pending_deathrattle_actions = max(0, enemy._pending_deathrattle_actions - 1)  # type: ignore[attr-defined]
            if enemy._pending_deathrattle_actions == 0:  # type: ignore[attr-defined]
                enemy._in_deathrattle_limbo = False  # type: ignore[attr-defined]

        sched.enqueue(
            "__LEVEL__",
            lambda: order.append("summon"),
            name="MonsterSummon",
            category=ActionScheduleCategory.IMMEDIATE_EXTRA_TURN,
            priority_key="MonsterSummon",
        )
        sched.enqueue(
            "濒死怪",
            _do_dr,
            name="DR",
            category=ActionScheduleCategory.IMMEDIATE_EXTRA_TURN,
            priority_key="MonsterDeathRattle",
            allow_limbo=True,
        )
        sched.enqueue(
            "__LEVEL__",
            _do_dr_together,
            name="DRTogether",
            category=ActionScheduleCategory.IMMEDIATE_EXTRA_TURN,
            priority_key="MonsterDeathRattleTogether",
            allow_limbo=True,
        )
        res = sched.drain_with_status()
        self.assertFalse(res.blocked)
        self.assertEqual(order, ["deathrattle_together", "deathrattle", "summon"])

        # 纯 limbo 未解除且队列仅剩 MonsterSummon 时，必须被亡语栅栏阻塞直到 limbo 退出
        order.clear()
        enemy._in_deathrattle_limbo = True  # type: ignore[attr-defined]
        sched.enqueue(
            "__LEVEL__",
            lambda: order.append("summon_after_limbo"),
            name="MonsterSummon",
            category=ActionScheduleCategory.IMMEDIATE_EXTRA_TURN,
            priority_key="MonsterSummon",
        )
        res_blocked = sched.drain_with_status()
        self.assertTrue(res_blocked.blocked)
        self.assertEqual(res_blocked.executed_count, 0)
        self.assertEqual(order, [])

        enemy._in_deathrattle_limbo = False  # type: ignore[attr-defined]
        res_open = sched.drain_with_status()
        self.assertFalse(res_open.blocked)
        self.assertEqual(res_open.executed_count, 1)
        self.assertEqual(order, ["summon_after_limbo"])

    def test_monster_summon_vs_ally_followup_with_and_without_living_enemies(self) -> None:
        """验证补怪与我方追击相对顺序：场上有活怪时追击先出，清场 0 活怪时 MonsterSummon 先补怪再放追击。"""
        # 情况 1：场上有存活敌方 -> 追击先于 MonsterSummon
        a = _make_dummy_entity("我方", speed=120.0, phase=FollowUpPhase.NORMAL)
        e1 = _make_dummy_entity("活怪", speed=90.0, is_enemy=True)
        sim1 = TurnSimulator(entities=[a, e1], use_techniques=False, auto_ult=False)
        order_alive: List[str] = []
        sim1.scheduler.enqueue(
            "__LEVEL__",
            lambda: order_alive.append("summon"),
            name="MonsterSummon",
            category=ActionScheduleCategory.IMMEDIATE_EXTRA_TURN,
            priority_key="MonsterSummon",
        )
        sim1.scheduler.enqueue(
            "我方",
            lambda: order_alive.append("fua"),
            name="FollowUp",
            category=ActionScheduleCategory.FOLLOW_UP,
        )
        sim1.scheduler.drain()
        self.assertEqual(order_alive, ["fua", "summon"])

        # 情况 2：场上 0 存活可选敌方 -> 先 MonsterSummon 补怪，再执行我方追击
        b = _make_dummy_entity("我方", speed=120.0, phase=FollowUpPhase.NORMAL)
        e2 = _make_dummy_entity("残骸", speed=90.0, is_enemy=True)
        e2.current_hp = 0.0
        sim2 = TurnSimulator(entities=[b, e2], use_techniques=False, auto_ult=False)
        order_empty: List[str] = []

        def _spawn_replacement() -> None:
            order_empty.append("summon")
            e2.current_hp = 5000.0

        sim2.scheduler.enqueue(
            "我方",
            lambda: order_empty.append("fua"),
            name="FollowUp",
            category=ActionScheduleCategory.FOLLOW_UP,
        )
        sim2.scheduler.enqueue(
            "__LEVEL__",
            _spawn_replacement,
            name="MonsterSummon",
            category=ActionScheduleCategory.IMMEDIATE_EXTRA_TURN,
            priority_key="MonsterSummon",
        )
        sim2.scheduler.drain()
        self.assertEqual(order_empty, ["summon", "fua"])

    def test_infinite_wave_advance_fence_and_single_drain_boundary(self) -> None:
        """无限波切波栅栏与单一排空入口单测：池未耗尽/亡语悬停/动作帧内/drain内部均不许切波，四条件齐备才切至 Wave 2。"""
        from simulator.vm.runtime import VMRuntime
        from simulator.vm.stage_sim_adapter import build_data_driven_stage

        ally = _make_dummy_entity("测试角色", speed=140.0)
        sim, director = build_data_driven_stage(30326043, [ally])
        sim.vm_runtime = VMRuntime(sim)
        director.init_stage_abilities()
        self.assertEqual(director.wave, 1)

        # 清空场上全部非控制器怪，但无限波怪池尚未耗尽 -> 禁止切波
        for ent in sim.entities:
            if getattr(ent, "is_enemy", False) and not getattr(ent, "_is_stage_controller", False):
                ent.current_hp = 0.0
        self.assertFalse(director.runner.is_infinite_wave_pool_exhausted())
        self.assertFalse(director.can_advance_cleared_wave(has_vm_infinite_summon=True))
        director.after_step()
        self.assertEqual(director.wave, 1)

        # 怪池耗尽，但仍有怪处于 _in_deathrattle_limbo -> 亡语栅栏阻止切波
        wave_bp = director.runner.built_stage.waves[director.runner.state.wave_index]
        director.runner.state.infinite_wave_cursor = min(
            len(wave_bp.enemies), director.runner.state.infinite_wave_max_count
        )
        self.assertTrue(director.runner.is_infinite_wave_pool_exhausted())
        limbo_ent = next(
            e for e in sim.entities if getattr(e, "is_enemy", False) and not getattr(e, "_is_stage_controller", False)
        )
        limbo_ent._in_deathrattle_limbo = True  # type: ignore[attr-defined]
        self.assertFalse(director.can_advance_cleared_wave(has_vm_infinite_summon=True))
        director.after_step()
        self.assertEqual(director.wave, 1)
        limbo_ent._in_deathrattle_limbo = False  # type: ignore[attr-defined]

        # 处于原子动作帧内 -> 帧栅栏阻止切波
        with sim.scheduler.action_frame():
            self.assertFalse(director.can_advance_cleared_wave(has_vm_infinite_summon=True))
            director.after_step()
            self.assertEqual(director.wave, 1)

        # 单一排空入口：drain_with_status() 本身绝不重入 director.after_step()
        ran: List[str] = []
        sim.scheduler.enqueue("__LEVEL__", lambda: ran.append("ok"), category=ActionScheduleCategory.IMMEDIATE_EXTRA_TURN)
        sim.scheduler.drain_with_status()
        self.assertEqual(ran, ["ok"])
        self.assertEqual(director.wave, 1)

        # 四条件同时满足（全灭 + 无亡语limbo + 池已耗尽 + 原子帧结束），动作边界触发切换至 Wave 2
        self.assertTrue(director.can_advance_cleared_wave(has_vm_infinite_summon=True))
        director.after_step()
        self.assertEqual(director.wave, 2)

    def test_wave_clear_aborts_extra_turn_and_runs_on_insert_abort(self) -> None:
        """清屏中止额外回合单测：已入队带 OnInsertAbort 的额外回合若遇场上无活敌，应中止正体并执行 OnInsertAbort。"""
        from simulator.vm.runtime import VMRuntime
        from simulator.vm.executor import ExecutionContext

        ally = _make_dummy_entity("角色A", speed=120.0)
        enemy = _make_dummy_entity("木桩", speed=90.0, is_enemy=True)
        sim = TurnSimulator(entities=[ally, enemy], use_techniques=False, auto_ult=False)
        rt = VMRuntime(sim)
        sim.vm_runtime = rt

        ctx = ExecutionContext(runtime=rt, caster_id="角色A", ability_name="TestAbort", modifier_owner_id="角色A")
        rt.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.TurnInsertAction",
                    "TargetType": {"Alias": "Caster"},
                    "CustomTags": [{"Value": "ExtraActionTag"}],
                    "OnInsertAbort": [
                        {
                            "$type": "RPG.GameCore.DefineDynamicValue",
                            "TargetType": {"Alias": "Caster"},
                            "DynamicKey": {"Value": "_aborted_flag"},
                            "ResetValue": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                        }
                    ],
                }
            ],
            ctx,
        )
        # 动作真正弹出前全部敌人阵亡
        enemy.current_hp = 0.0
        sim.scheduler.drain()
        from simulator.vm.expr import dotnet_hash

        self.assertAlmostEqual(rt.get_dynamic_value("角色A", dotnet_hash("_aborted_flag")), 1.0)

    def test_elation_time_all_units_vs_monster_summon_vs_end_elation_time(self) -> None:
        """阿哈时刻全员欢愉技 vs 补怪/亡语/战吼 vs EndElationTime 单测（严格依据官方 PriorityConfig 映射）。"""
        a = _make_dummy_entity("角色1", speed=130.0)
        b = _make_dummy_entity("角色2", speed=120.0)
        c = _make_dummy_entity("角色3", speed=110.0)
        enemy = _make_dummy_entity("怪", speed=90.0, is_enemy=True)
        sim = TurnSimulator(entities=[a, b, c, enemy], use_techniques=False, auto_ult=False)
        sched = sim.scheduler

        sched.set_priority_overrides(
            {
                "MonsterDeathRattle": "DuringElationTime_MonsterDeathRattle",
                "MonsterSummon": "DuringElationTime_MonsterSummon",
                "UseElationSkill": "DuringElationTime_UseElationSkill",
            }
        )
        order: List[str] = []

        def _spawn_with_battle_cry() -> None:
            order.append("summon")
            sched.enqueue(
                "怪",
                lambda: order.append("battle_cry"),
                name="BattleCry",
                category=ActionScheduleCategory.IMMEDIATE_EXTRA_TURN,
                priority_key="MonsterBattleCry",
            )

        def _unit1_action() -> None:
            order.append("unit1")
            sched.enqueue(
                "__LEVEL__",
                _spawn_with_battle_cry,
                name="MonsterSummon",
                category=ActionScheduleCategory.IMMEDIATE_EXTRA_TURN,
                priority_key="MonsterSummon",
            )
            sched.enqueue(
                "怪",
                lambda: order.append("dr"),
                name="MonsterDeathRattle",
                category=ActionScheduleCategory.IMMEDIATE_EXTRA_TURN,
                priority_key="MonsterDeathRattle",
                allow_limbo=True,
            )

        # 刻意将 EndElationTime 提前入队，检验官方全序排序是否稳定置底在全员欢愉技之后
        sched.enqueue(
            "__LEVEL__",
            lambda: order.append("end_elation"),
            name="EndElationTime",
            category=ActionScheduleCategory.IMMEDIATE_EXTRA_TURN,
            priority_key="EndElationTime",
            allow_limbo=True,
        )
        sched.enqueue(
            "角色1",
            lambda: order.append("res_et"),
            name="ReservedExtra",
            category=ActionScheduleCategory.RESERVED_EXTRA_TURN,
        )
        sched.enqueue("角色1", _unit1_action, name="Elation1", category=ActionScheduleCategory.IMMEDIATE_EXTRA_TURN, priority_key="UseElationSkill")
        sched.enqueue("角色2", lambda: order.append("unit2"), name="Elation2", category=ActionScheduleCategory.IMMEDIATE_EXTRA_TURN, priority_key="UseElationSkill")
        sched.enqueue("角色3", lambda: order.append("unit3"), name="Elation3", category=ActionScheduleCategory.IMMEDIATE_EXTRA_TURN, priority_key="UseElationSkill")

        sched.drain()
        self.assertEqual(
            order,
            ["unit1", "dr", "summon", "battle_cry", "unit2", "unit3", "end_elation", "res_et"],
        )

        sched.reset_priority_overrides()
        self.assertEqual(
            sched.resolve_priority_rank(ScheduledActionIntent(actor_id="__LEVEL__", callback=lambda: None, priority_key="MonsterSummon")),
            246,
        )

    def test_elation_time_end_preempts_summon_and_deferred_insert_deaths_abort_before_summon(self) -> None:
        """阿哈时刻收尾 LevelPerformAvatarInsert(14) 抢占 DuringElationTime_MonsterSummon(80)，
        重置映射后带待中断 MonsterBuffSelf(185) 的阵亡敌人依序 Abort 并退场，早于 MonsterSummon(246)。"""
        from simulator.events import EnemyDefeatedEvent
        from simulator.vm.executor import ExecutionContext
        from simulator.vm.runtime import VMRuntime

        ally = _make_dummy_entity("我方", speed=120.0)
        e1 = _make_dummy_entity("敌A", speed=100.0, is_enemy=True)
        e2 = _make_dummy_entity("敌B", speed=90.0, is_enemy=True)
        sim = TurnSimulator(entities=[ally, e1, e2], use_techniques=False, auto_ult=False)
        rt = VMRuntime(sim)
        sim.vm_runtime = rt
        rt.loader._ability_by_name["FakeEnemyBuffInsert"] = {
            "Name": "FakeEnemyBuffInsert",
            "OnStart": [],
            "OnInsertAbort": [],
        }

        sched = sim.scheduler
        sched.set_priority_overrides(
            {
                "MonsterSummon": "DuringElationTime_MonsterSummon",
                "UseElationSkill": "DuringElationTime_UseElationSkill",
            }
        )

        trace: List[str] = []
        for eid in ("敌A", "敌B"):
            m_name = f"AbortWatch_{eid}"
            rt.loader._global_mod_by_name[m_name] = {
                "_CallbackList": [
                    {
                        "Event": "OnInsertAbilityAbort",
                        "CallbackConfig": [],
                    }
                ]
            }
            rt.modifier_engine.add_modifier(
                owner_id=eid,
                caster_id=eid,
                mod_name=m_name,
                ability_name="TestAbortWatch",
            )

        orig_dispatch = rt.modifier_engine.dispatch_event

        def _spy_dispatch(event_name: str, **kwargs):
            if event_name == "OnInsertAbilityAbort":
                trace.append(f"abort:{kwargs.get('owner_id')}")
            elif event_name == "OnListenCharacterDie":
                trace.append(f"die:{kwargs.get('param_entity_id')}")
            return orig_dispatch(event_name, **kwargs)

        rt.modifier_engine.dispatch_event = _spy_dispatch  # type: ignore[method-assign]

        for eid in ("敌A", "敌B"):
            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.TurnInsertAbility",
                        "AbilityName": {"Value": "FakeEnemyBuffInsert"},
                        "TargetType": {"Alias": "Caster"},
                        "InsertAbilityPriority": "MonsterBuffSelf",
                    }
                ],
                ExecutionContext(runtime=rt, caster_id=eid, ability_name="Init", modifier_owner_id=eid),
            )

        sched.enqueue(
            "__LEVEL__",
            lambda: (trace.append("summon")),
            name="MonsterSummon",
            category=ActionScheduleCategory.IMMEDIATE_EXTRA_TURN,
            priority_key="MonsterSummon",
        )
        # 模拟末位欢愉技完成后触发 EndElationTime (LevelPerformAvatarInsert=14)
        sched.enqueue(
            "__LEVEL__",
            lambda: (sched.reset_priority_overrides(), trace.append("end_elation")),
            name="EndElationTime",
            category=ActionScheduleCategory.IMMEDIATE_EXTRA_TURN,
            priority_key="LevelPerformAvatarInsert",
            allow_limbo=True,
        )

        # 敌A/敌B 归零且各自持有 pending non-limbo TurnInsertAbility -> 延后正式死亡至 Abort 时
        self.assertTrue(sched.has_pending_non_limbo_insert("敌A"))
        self.assertTrue(sched.has_pending_non_limbo_insert("敌B"))
        e1.current_hp = 0.0
        e2.current_hp = 0.0
        sim.resolver._handle_enemy_defeated(ally, e1, 0.0, 0)
        sim.resolver._handle_enemy_defeated(ally, e2, 0.0, 0)

        sched.drain()
        self.assertEqual(
            trace,
            ["end_elation", "abort:敌A", "die:敌A", "abort:敌B", "die:敌B", "summon"],
        )

    def test_turn_insert_ability_abort_behavior_flags_dispatches_abort(self) -> None:
        """存活敌方的 TurnInsertAbility 命中 AbortBehaviorFlags 时，应跳过正体执行并触发 OnInsertAbilityAbort 与 OnInsertAbort。"""
        from simulator.vm.expr import dotnet_hash
        from simulator.vm.executor import ExecutionContext
        from simulator.vm.runtime import VMRuntime

        ally = _make_dummy_entity("我方", speed=120.0)
        enemy = _make_dummy_entity("电视", speed=100.0, is_enemy=True)
        sim = TurnSimulator(entities=[ally, enemy], use_techniques=False, auto_ult=False)
        rt = VMRuntime(sim)
        sim.vm_runtime = rt
        rt.loader._ability_by_name["FakeEnemyInsertWithAbortFlags"] = {
            "Name": "FakeEnemyInsertWithAbortFlags",
            "OnStart": [
                {
                    "$type": "RPG.GameCore.DefineDynamicValue",
                    "TargetType": {"Alias": "Caster"},
                    "DynamicKey": {"Value": "_executed_body"},
                    "ResetValue": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                }
            ],
            "OnInsertAbort": [
                {
                    "$type": "RPG.GameCore.DefineDynamicValue",
                    "TargetType": {"Alias": "Caster"},
                    "DynamicKey": {"Value": "_ran_on_insert_abort"},
                    "ResetValue": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                }
            ],
        }
        rt.loader._global_mod_by_name["MTest_AbortListener"] = {
            "_CallbackList": [
                {
                    "Event": "OnInsertAbilityAbort",
                    "CallbackConfig": [
                        {
                            "$type": "RPG.GameCore.PredicateTaskList",
                            "Predicate": {
                                "$type": "RPG.GameCore.ByCompareParamString",
                                "CompareValue": {"Value": "FakeEnemyInsertWithAbortFlags"},
                            },
                            "SuccessTaskList": [
                                {
                                    "$type": "RPG.GameCore.DefineDynamicValue",
                                    "TargetType": {"Alias": "ModifierOwnerEntity"},
                                    "DynamicKey": {"Value": "_listener_saw_abort"},
                                    "ResetValue": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                                }
                            ],
                        }
                    ],
                }
            ]
        }
        rt.modifier_engine.add_modifier(
            owner_id="电视",
            caster_id="电视",
            mod_name="MTest_AbortListener",
            ability_name="TestAbortListener",
        )
        rt.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.TurnInsertAbility",
                    "AbilityName": {"Value": "FakeEnemyInsertWithAbortFlags"},
                    "TargetType": {"Alias": "Caster"},
                    "AbortBehaviorFlags": ["STAT_CTRL", "Break", "DisableAction"],
                    "InsertAbilityPriority": "MonsterBuffSelf",
                }
            ],
            ExecutionContext(runtime=rt, caster_id="电视", ability_name="Init", modifier_owner_id="电视"),
        )
        # 在实际弹出执行前被施加 STAT_CTRL
        rt.loader._global_mod_by_name["MTest_Stun"] = {
            "BehaviorFlagList": ["STAT_CTRL"],
        }
        rt.modifier_engine.add_modifier(
            owner_id="电视",
            caster_id="我方",
            mod_name="MTest_Stun",
            ability_name="Stun",
        )
        sim.scheduler.drain()
        self.assertAlmostEqual(rt.get_dynamic_value("电视", dotnet_hash("_executed_body")), 0.0)
        self.assertAlmostEqual(rt.get_dynamic_value("电视", dotnet_hash("_ran_on_insert_abort")), 1.0)
        self.assertAlmostEqual(rt.get_dynamic_value("电视", dotnet_hash("_listener_saw_abort")), 1.0)

    def test_level_kill_dispatches_listen_die_before_removal_and_triggers_monster_rank(self) -> None:
        """DamagePerformFinish 阶段5 `__LEVEL__` 击杀应在删除实体前派发 OnListenCharacterDie，使 ByCompareMonsterRank 触发 InfiniteWaveAddCurWaveMaxCount(-99)。"""
        from dataclasses import replace
        from simulator.vm.expr import dotnet_hash
        from simulator.vm.executor import ExecutionContext
        from simulator.vm.runtime import VMRuntime
        from simulator.vm.stage_sim_adapter import build_data_driven_stage

        ally = _make_dummy_entity("我方", speed=120.0)
        sim, director = build_data_driven_stage(30326043, [ally])
        rt = VMRuntime(sim)
        sim.vm_runtime = rt
        director.init_stage_abilities()

        enemy = next(
            e
            for e in sim.entities
            if getattr(e, "is_enemy", False) and not getattr(e, "_is_stage_controller", False)
        )
        mrs = director.runner.get_enemy_state(enemy.name)
        mrs.blueprint = replace(mrs.blueprint, rank="Elite")
        self.assertGreater(director.runner.state.infinite_wave_max_count, 0)

        entity_present_during_listen = []

        rt.loader._global_mod_by_name["MTest_LevelKillListenRank"] = {
            "_CallbackList": [
                {
                    "Event": "OnListenCharacterDie",
                    "CallbackConfig": [
                        {
                            "$type": "RPG.GameCore.PredicateTaskList",
                            "Predicate": {
                                "$type": "RPG.GameCore.ByCompareMonsterRank",
                                "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "ParamEntity"},
                                "CompareType": "GreaterEqual",
                                "CompareValue": 3,
                            },
                            "SuccessTaskList": [
                                {
                                    "$type": "RPG.GameCore.InfiniteWaveAddCurWaveMaxCount",
                                    "AddDelta": {"IsDynamic": False, "FixedValue": {"Value": -99}},
                                },
                                {
                                    "$type": "RPG.GameCore.DefineDynamicValue",
                                    "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
                                    "DynamicKey": {"Value": "_listen_rank_ok"},
                                    "ResetValue": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                                },
                            ],
                        }
                    ],
                }
            ]
        }
        orig_dispatch = rt.lifecycle._dispatch_listen_die_once

        def _spy_dispatch(dead_id: str, killer_id: str = "") -> None:
            if dead_id == enemy.name:
                entity_present_during_listen.append(sim.get_entity(dead_id) is not None)
            orig_dispatch(dead_id, killer_id)

        rt.lifecycle._dispatch_listen_die_once = _spy_dispatch  # type: ignore[method-assign]
        rt.modifier_engine.add_modifier(
            owner_id="__LEVEL__",
            caster_id="__LEVEL__",
            mod_name="MTest_LevelKillListenRank",
            ability_name="TestLevelKillListenRank",
        )

        # 在内层 attack_scope 中执行 DamagePerformFinish (对应 Stage 5 延后 __LEVEL__ 击杀)
        with rt.lifecycle.attack_scope():
            enemy.current_hp = 0.0
            rt.lifecycle.enqueue_level_kill(enemy.name, "__LEVEL__")
            rt.execute_tasks(
                [{"$type": "RPG.GameCore.DamagePerformFinish"}],
                ExecutionContext(runtime=rt, caster_id="我方", ability_name="TestFinish", modifier_owner_id="我方"),
            )

        self.assertEqual(entity_present_during_listen, [True])
        self.assertAlmostEqual(rt.get_dynamic_value("__LEVEL__", dotnet_hash("_listen_rank_ok")), 1.0)
        self.assertEqual(director.runner.state.infinite_wave_max_count, 0)
        self.assertIsNone(sim.get_entity(enemy.name))

    def test_cleared_wave_pauses_reserved_queue_until_director_advances_wave(self) -> None:
        """清屏且下一波就绪时，drain 应在 _reserved_queue 前安全让位 (blocked=True)，待外层 after_step 切波后再在新波执行预约行动。"""
        from simulator.vm.runtime import VMRuntime
        from simulator.vm.stage_sim_adapter import build_data_driven_stage

        ally = _make_dummy_entity("我方", speed=140.0)
        sim, director = build_data_driven_stage(30326043, [ally])
        sim.vm_runtime = VMRuntime(sim)
        director.init_stage_abilities()
        self.assertEqual(director.wave, 1)

        # 清空 Wave 1 非控制器敌方并耗尽无限池，使切波三栅栏全通
        director.runner.state.infinite_wave_max_count = 0
        for ent in sim.entities:
            if getattr(ent, "is_enemy", False) and not getattr(ent, "_is_stage_controller", False):
                ent.current_hp = 0.0

        seen: List[tuple] = []
        sim.scheduler.enqueue(
            "我方",
            lambda: seen.append((
                director.wave,
                sum(
                    1
                    for e in sim.entities
                    if getattr(e, "is_enemy", False)
                    and not getattr(e, "_is_stage_controller", False)
                    and float(getattr(e, "current_hp", 0.0)) > 0.0
                ),
            )),
            name="TestReservedCrossWave",
            category=ActionScheduleCategory.RESERVED_EXTRA_TURN,
            publish_execute_event=False,
        )

        res = sim.scheduler.drain_with_status()
        self.assertEqual(res.executed_count, 0)
        self.assertTrue(res.blocked)
        self.assertEqual(director.wave, 1)
        self.assertEqual(seen, [])

        # 外层动作边界调用 after_step：先切换至 Wave 2，再在边界排空 _reserved_queue
        director.after_step()
        self.assertEqual(director.wave, 2)
        self.assertEqual(len(seen), 1)
        self.assertEqual(seen[0][0], 2)
        self.assertGreater(seen[0][1], 0)

    def test_cleared_wave_aborts_turn_insert_action_while_pausing_cross_wave_ult(self) -> None:
        """清屏待切波时，TurnInsertAction (abort_on_wave_clear=True) 须在旧波弹出执行 OnInsertAbort，而 ULTIMATE 应让位至新波再放。"""
        from simulator.vm.executor import ExecutionContext
        from simulator.vm.expr import dotnet_hash
        from simulator.vm.runtime import VMRuntime
        from simulator.vm.stage_sim_adapter import build_data_driven_stage

        ally = _make_dummy_entity("我方", speed=140.0)
        sim, director = build_data_driven_stage(30326043, [ally])
        rt = VMRuntime(sim)
        sim.vm_runtime = rt
        director.init_stage_abilities()
        self.assertEqual(director.wave, 1)

        ult_waves: List[int] = []
        sim.scheduler.enqueue(
            "我方",
            lambda: ult_waves.append(director.wave),
            name="TestQueuedUlt",
            category=ActionScheduleCategory.ULTIMATE,
            publish_execute_event=False,
        )
        ctx = ExecutionContext(runtime=rt, caster_id="我方", ability_name="TestE2", modifier_owner_id="我方")
        rt.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.TurnInsertAction",
                    "TargetType": {"Alias": "Caster"},
                    "CustomTags": [{"Value": "E2BonusTag"}],
                    "OnInsertAbort": [
                        {
                            "$type": "RPG.GameCore.DefineDynamicValue",
                            "TargetType": {"Alias": "Caster"},
                            "DynamicKey": {"Value": "_e2_aborted"},
                            "ResetValue": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                        }
                    ],
                }
            ],
            ctx,
        )

        # 清空 Wave 1 活敌并耗尽无限池，使切波条件就绪，此时 _reserved_queue 同时含 ULTIMATE 与 TurnInsertAction
        director.runner.state.infinite_wave_max_count = 0
        for ent in sim.entities:
            if getattr(ent, "is_enemy", False):
                ent.current_hp = 0.0
        self.assertTrue(director.is_next_wave_ready_for_transition())

        res = sim.scheduler.drain_with_status()
        self.assertTrue(res.blocked)
        self.assertEqual(director.wave, 1)
        self.assertAlmostEqual(rt.get_dynamic_value("我方", dotnet_hash("_e2_aborted")), 1.0)
        self.assertEqual(ult_waves, [])
        self.assertEqual(sim.scheduler.count_pending_actions("我方", "E2BonusTag"), 0)

        director.after_step()
        self.assertEqual(director.wave, 2)
        self.assertEqual(ult_waves, [2])

    def test_turn_begin_skips_allow_action_for_action_state_false_or_wave_transition(self) -> None:
        """BattleEvent/ActionStateFalse 实体或待切波边界的 on_turn_begin 不应派发 OnListenAllowAction；正常可行动实体则应派发。"""
        from simulator.events import TurnBeginEvent
        from simulator.vm.runtime import VMRuntime
        from simulator.vm.stage_sim_adapter import build_data_driven_stage

        ally = _make_dummy_entity("我方", speed=140.0)
        sim, director = build_data_driven_stage(30326043, [ally])
        rt = VMRuntime(sim)
        sim.vm_runtime = rt
        director.init_stage_abilities()

        rt.loader._global_mod_by_name["MTest_InsertActionSave"] = {
            "_CallbackList": [
                {
                    "Event": "OnListenAllowAction",
                    "CallbackConfig": [{"$type": "RPG.GameCore.RemoveSelfModifier"}],
                }
            ]
        }
        rt.modifier_engine.add_modifier(
            owner_id="我方",
            caster_id="我方",
            mod_name="MTest_InsertActionSave",
            ability_name="TestInsertActionSave",
        )
        self.assertEqual(len(rt.modifier_engine.get_modifiers("我方", "MTest_InsertActionSave")), 1)

        be = next(e for e in sim.entities if getattr(e, "is_countdown", False) and not getattr(e, "is_dummy", False))
        be._action_state_false_keys = {"MTest_False"}
        rt.on_turn_begin(TurnBeginEvent(av=sim.current_av, cycle=sim.current_cycle, actor_id=be.name, actor_name=be.name, speed=be.speed, turn_id=1))
        self.assertEqual(len(rt.modifier_engine.get_modifiers("我方", "MTest_InsertActionSave")), 1)

        # 清屏使 Wave 1->2 待切波，即使正常角色触发 on_turn_begin 也不应在切波前提前派发 OnListenAllowAction
        director.runner.state.infinite_wave_max_count = 0
        for ent in sim.entities:
            if getattr(ent, "is_enemy", False) and not getattr(ent, "_is_stage_controller", False):
                ent.current_hp = 0.0
        self.assertTrue(director.is_next_wave_ready_for_transition())
        rt.on_turn_begin(TurnBeginEvent(av=sim.current_av, cycle=sim.current_cycle, actor_id="我方", actor_name="我方", speed=ally.speed, turn_id=2))
        self.assertEqual(len(rt.modifier_engine.get_modifiers("我方", "MTest_InsertActionSave")), 1)

        # 切入 Wave 2 后存在存活敌人，正常角色进入 AllowAction 应派发 OnListenAllowAction 并移除 Save Modifier
        director.after_step()
        self.assertEqual(director.wave, 2)
        self.assertFalse(director.is_next_wave_ready_for_transition())
        rt.on_turn_begin(TurnBeginEvent(av=sim.current_av, cycle=sim.current_cycle, actor_id="我方", actor_name="我方", speed=ally.speed, turn_id=3))
        self.assertEqual(len(rt.modifier_engine.get_modifiers("我方", "MTest_InsertActionSave")), 0)

    def test_turn_insert_action_on_empty_enemies_runs_on_insert_abort_preserving_save_layer(self) -> None:
        """TurnInsertAction 在场上无活敌被跳过时应触发 OnInsertAbort，配合 LayerAddWhenStack=-1 保留暂存层数至下一波刷怪。"""
        from simulator.vm.runtime import VMRuntime

        ally = _make_dummy_entity("我方", speed=120.0)
        enemy = _make_dummy_entity("木桩", speed=90.0, is_enemy=True)
        sim = TurnSimulator(entities=[ally, enemy], use_techniques=False, auto_ult=False)
        rt = VMRuntime(sim)
        sim.vm_runtime = rt

        save_mod_cfg = {
            "Stacking": "ReplaceByCaster",
            "LayerAddWhenStack": {"IsDynamic": False, "FixedValue": {"Value": 1}},
            "_CallbackList": [
                {
                    "Event": "OnCustomEvent",
                    "CallbackConfig": [{"$type": "RPG.GameCore.IncludeTaskListTemplate", "Name": "Temp_TestInsertActionSave"}],
                },
                {
                    "Event": "OnListenInsertAbilityFinish",
                    "CallbackConfig": [{"$type": "RPG.GameCore.IncludeTaskListTemplate", "Name": "Temp_TestInsertActionSave"}],
                },
                {
                    "Event": "OnWaveMonster",
                    "CallbackConfig": [{"$type": "RPG.GameCore.IncludeTaskListTemplate", "Name": "Temp_TestInsertActionSave"}],
                },
                {
                    "Event": "OnEnterBattle",
                    "Priority": -55,
                    "CallbackConfig": [{"$type": "RPG.GameCore.IncludeTaskListTemplate", "Name": "Temp_TestInsertActionSave"}],
                },
            ],
            "TaskListTemplate": [
                {
                    "Name": "Temp_TestInsertActionSave",
                    "TaskList": [
                        {
                            "$type": "RPG.GameCore.SetDynamicValueByModifierValue",
                            "ValueType": "Layer",
                            "Multiplier": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                            "DynamicKey": "MDF_Layer",
                        },
                        {
                            "$type": "RPG.GameCore.LoopExecuteTaskList",
                            "MaxLoopCount": {
                                "IsDynamic": True,
                                "PostfixExpr": {"OpCodes": "AQAR", "FixedValues": [], "DynamicHashes": [1662446059]},
                            },
                            "TaskList": [
                                {
                                    "$type": "RPG.GameCore.TurnInsertAction",
                                    "TargetType": {"Alias": "ModifierOwnerEntity"},
                                    "CustomTags": [{"Value": "SavedExtraAction"}],
                                    "OnInsertAbort": [
                                        {
                                            "$type": "RPG.GameCore.AddModifier",
                                            "TargetType": {"Alias": "Caster"},
                                            "ModifierName": {"Value": "MTest_SparxieStyleSave"},
                                        }
                                    ],
                                },
                                {
                                    "$type": "RPG.GameCore.AddModifier",
                                    "TargetType": {"Alias": "ModifierOwnerEntity"},
                                    "ModifierName": {"Value": "MTest_SparxieStyleSave"},
                                    "LayerAddWhenStack": {"IsDynamic": False, "FixedValue": {"Value": -1}},
                                },
                            ],
                        },
                        {
                            "$type": "RPG.GameCore.SetDynamicValue",
                            "Value": {"IsDynamic": False, "FixedValue": {"Value": 0}},
                            "DynamicKey": {"Value": "MDF_Layer"},
                        },
                    ],
                }
            ],
        }
        rt.loader._global_mod_by_name["MTest_SparxieStyleSave"] = save_mod_cfg
        rt.modifier_engine.add_modifier(
            owner_id="我方",
            caster_id="我方",
            mod_name="MTest_SparxieStyleSave",
            ability_name="TestSparxieSave",
        )
        mods = rt.modifier_engine.get_modifiers("我方", "MTest_SparxieStyleSave")
        self.assertEqual(len(mods), 1)
        self.assertEqual(mods[0].layer, 1)

        # 清场后触发 OnCustomEvent 与 OnListenInsertAbilityFinish：应执行 OnInsertAbort 使 layer 保持 1 (1->2->1)，不提前入队
        enemy.current_hp = 0.0
        rt.modifier_engine.dispatch_event("OnCustomEvent", owner_id="我方")
        rt.modifier_engine.dispatch_event("OnListenInsertAbilityFinish", param_entity_id="__LEVEL__")
        self.assertEqual(rt.modifier_engine.get_modifiers("我方", "MTest_SparxieStyleSave")[0].layer, 1)
        self.assertEqual(sim.scheduler.count_pending_actions("我方", "SavedExtraAction"), 0)

        # 下一波刷怪后依次触发 OnWaveMonster 与 OnEnterBattle：应只入队 1 次，且 layer 归 0
        wave2_enemy = _make_dummy_entity("二波怪", speed=90.0, is_enemy=True)
        sim.add_entity(wave2_enemy)
        rt.modifier_engine.dispatch_event("OnWaveMonster")
        self.assertEqual(sim.scheduler.count_pending_actions("我方", "SavedExtraAction"), 1)
        self.assertEqual(rt.modifier_engine.get_modifiers("我方", "MTest_SparxieStyleSave")[0].layer, 0)
        rt.modifier_engine.dispatch_event("OnEnterBattle")
        self.assertEqual(sim.scheduler.count_pending_actions("我方", "SavedExtraAction"), 1)

    def test_skip_dead_trigger_and_fallback_order(self) -> None:
        """验证合并攻击窗口中 TriggerSkipDeadHandler 显式排空与退出 depth==0 兜底排空的死亡顺序。"""
        from simulator.vm.runtime import VMRuntime

        ally = _make_dummy_entity("角色A", speed=120.0)
        enemy_a = _make_dummy_entity("怪A", speed=90.0, is_enemy=True)
        enemy_b = _make_dummy_entity("怪B", speed=90.0, is_enemy=True)
        enemy_c = _make_dummy_entity("怪C", speed=90.0, is_enemy=True)
        enemy_d = _make_dummy_entity("怪D", speed=90.0, is_enemy=True)
        sim = TurnSimulator(
            entities=[ally, enemy_a, enemy_b, enemy_c, enemy_d],
            use_techniques=False,
            auto_ult=False,
        )
        rt = VMRuntime(sim)
        sim.vm_runtime = rt
        lc = rt.lifecycle

        recorded: List[tuple[str, str]] = []
        orig_dispatch = rt.modifier_engine.dispatch_event

        def _spy_dispatch(event_name: str, **kwargs):
            if event_name in ("OnBeforeDying", "OnDeathrattle"):
                recorded.append((event_name, str(kwargs.get("owner_id") or "")))
            return orig_dispatch(event_name, **kwargs)

        rt.modifier_engine.dispatch_event = _spy_dispatch  # type: ignore[method-assign]

        # 场景 A：子技能 1 击杀怪 A（进入 pending_skip_dead_enemies），子技能 2 击杀怪 B 并先走 DamagePerformFinish 再走 TriggerSkipDeadHandler
        lc.begin_merged_attack_scope(1)
        with lc.attack_scope():
            enemy_a.current_hp = 0.0
            lc.enqueue_or_process_dying("怪A", "角色A")
        self.assertEqual(recorded, [])
        self.assertEqual(lc.pending_skip_dead_enemies, [("怪A", "角色A")])

        with lc.attack_scope():
            enemy_b.current_hp = 0.0
            lc.enqueue_or_process_dying("怪B", "角色A")
            lc.settle_attack_boundary()  # depth >= 1：仅结算怪 B，怪 A 仍等待 TriggerSkipDeadHandler
            self.assertEqual(
                recorded,
                [("OnBeforeDying", "怪B"), ("OnDeathrattle", "怪B")],
            )
            self.assertEqual(lc.pending_skip_dead_enemies, [("怪A", "角色A")])

            lc.flush_skip_dead()  # TriggerSkipDeadHandler
            self.assertEqual(
                recorded,
                [
                    ("OnBeforeDying", "怪B"),
                    ("OnDeathrattle", "怪B"),
                    ("OnBeforeDying", "怪A"),
                    ("OnDeathrattle", "怪A"),
                ],
            )
            self.assertEqual(lc.pending_skip_dead_enemies, [])
        lc.finish_merged_attack_scope()
        lc.assert_clean()

        # 场景 B：未配置 TriggerSkipDeadHandler，退出 merged scope 到 depth == 0 时兜底按 [怪C, 怪D] 先后顺序结算
        recorded.clear()
        lc.begin_merged_attack_scope(2)
        with lc.attack_scope():
            enemy_c.current_hp = 0.0
            lc.enqueue_or_process_dying("怪C", "角色A")
        with lc.attack_scope():
            enemy_d.current_hp = 0.0
            lc.enqueue_or_process_dying("怪D", "角色A")
            lc.finish_merged_attack_scope()
        self.assertEqual(
            recorded,
            [
                ("OnBeforeDying", "怪C"),
                ("OnDeathrattle", "怪C"),
                ("OnBeforeDying", "怪D"),
                ("OnDeathrattle", "怪D"),
            ],
        )
        lc.assert_clean()

    def test_monster_custom_values_readable_in_on_listen_character_create(self) -> None:
        """验证新入场怪物在 add_entity 触发 OnListenCharacterCreate 时即可读到官方 CustomValues 且不被覆盖。"""
        from simulator.vm.expr import dotnet_hash
        from simulator.vm.runtime import VMRuntime
        from simulator.vm.stage_sim_adapter import build_data_driven_stage

        ally = _make_dummy_entity("测试角色", speed=140.0)
        sim, director = build_data_driven_stage(30326043, [ally])
        rt = VMRuntime(sim)
        sim.vm_runtime = rt
        director.init_stage_abilities()
        sim.battle_started = True

        seen_dyn: List[tuple[str, float]] = []
        test_mod = {
            "_CallbackList": [
                {
                    "Event": "OnListenCharacterCreate",
                    "CallbackConfig": [
                        {
                            "$type": "RPG.GameCore.PredicateTaskList",
                            "Predicate": {
                                "$type": "RPG.GameCore.ByCompareDynamicValue",
                                "TargetType": {"Alias": "ParamEntity"},
                                "DynamicKey": {"Value": "Buff_LifeTime"},
                                "ContextScope": "TargetEntity",
                                "CompareType": "Equal",
                                "CompareValue": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                            },
                            "SuccessTaskList": [
                                {
                                    "$type": "RPG.GameCore.SetDynamicValueByAddValue",
                                    "TargetType": {"Alias": "Caster"},
                                    "DynamicKey": {"Value": "_SeenRipperPartCustomVal"},
                                    "AddValue": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                                }
                            ],
                        }
                    ],
                }
            ]
        }
        orig_on_created = rt.modifier_engine.on_entity_created

        def _spy_created(new_entity_id: str) -> None:
            seen_dyn.append(
                (new_entity_id, rt.get_dynamic_value(new_entity_id, dotnet_hash("Buff_LifeTime")))
            )
            orig_on_created(new_entity_id)

        rt.modifier_engine.on_entity_created = _spy_created  # type: ignore[method-assign]
        rt.loader._global_mod_by_name["MTest_CheckCustomValCreate"] = test_mod
        waves_2 = director.runner.built_stage.waves[2]
        bp = next(b for b in waves_2.enemies if b.monster_template_id == 5022010)
        added_summon_key: int | None = None
        if bp.monster_id not in waves_2.summon_blueprints and not any(
            sb.monster_template_id == 5022010 for sb in waves_2.summon_blueprints.values()
        ):
            if isinstance(waves_2.summon_blueprints, dict):
                waves_2.summon_blueprints[bp.monster_id] = bp
                added_summon_key = bp.monster_id
        try:
            rt.modifier_engine.add_modifier(
                owner_id="__LEVEL__",
                caster_id="__LEVEL__",
                mod_name="MTest_CheckCustomValCreate",
                ability_name="TestCustomValCreate",
            )
            # 1. 波次切换 after_step() 路径：推进至 Wave 2 (director.wave == 3)，验证入场 5022010 在 on_entity_created 时可读到 CustomValues
            for _ in range(2):
                for ent in sim.entities:
                    if getattr(ent, "is_enemy", False) and not getattr(ent, "_is_stage_controller", False):
                        ent.current_hp = 0.0
                w_bp = director.runner.built_stage.waves[director.runner.state.wave_index]
                director.runner.state.infinite_wave_cursor = min(
                    len(w_bp.enemies), director.runner.state.infinite_wave_max_count
                )
                director.after_step()
            self.assertEqual(director.wave, 3)

            wave2_ripper_parts = [
                mrs.entity.name
                for mrs in director.runner.state.enemies
                if mrs.blueprint.monster_template_id == 5022010
            ]
            self.assertTrue(wave2_ripper_parts)
            for pname in wave2_ripper_parts:
                self.assertIn((pname, 1.0), seen_dyn)
                self.assertEqual(rt.get_dynamic_value(pname, dotnet_hash("Buff_LifeTime")), 1.0)
            seen_after_wave = rt.get_dynamic_value("__LEVEL__", dotnet_hash("_SeenRipperPartCustomVal"))
            self.assertGreaterEqual(seen_after_wave, float(len(wave2_ripper_parts)))

            # 2. sync_spawned_entities() 路径
            seen_dyn.clear()
            ent2 = bp.to_entity(name=director.runner._alloc_infinite_name(bp.name))
            director.runner._register_enemy(ent2, bp)
            synced = director.sync_spawned_entities()
            self.assertEqual([e.name for e in synced], [ent2.name])
            self.assertIn((ent2.name, 1.0), seen_dyn)
            self.assertEqual(
                rt.get_dynamic_value("__LEVEL__", dotnet_hash("_SeenRipperPartCustomVal")),
                seen_after_wave + 1.0,
            )
            self.assertEqual(rt.get_dynamic_value(ent2.name, dotnet_hash("Buff_LifeTime")), 1.0)

            # 3. summon_enemy() 路径：腾出空位至场上在编敌方 < 5 后召唤
            seen_dyn.clear()
            caster_enemy = next(
                e for e in sim.entities if getattr(e, "is_enemy", False) and not getattr(e, "_is_stage_controller", False) and e.current_hp > 0.0
            )
            living_in_fmt = [
                e
                for e in director.runner.living_enemies()
                if not getattr(e, "_not_in_formation", False) and e is not caster_enemy
            ]
            while len(living_in_fmt) + 1 >= 5:
                living_in_fmt.pop().current_hp = 0.0
            spawned = director.summon_enemy(
                caster_enemy.name,
                {"SummonMonsterDataList": [{"MonsterID": bp.monster_id}]},
            )
            self.assertEqual(len(spawned), 1)
            new_ent = spawned[0]
            self.assertIn((new_ent.name, 1.0), seen_dyn)
            self.assertEqual(
                rt.get_dynamic_value("__LEVEL__", dotnet_hash("_SeenRipperPartCustomVal")),
                seen_after_wave + 2.0,
            )
            self.assertEqual(rt.get_dynamic_value(new_ent.name, dotnet_hash("Buff_LifeTime")), 1.0)
        finally:
            if added_summon_key is not None and isinstance(waves_2.summon_blueprints, dict):
                waves_2.summon_blueprints.pop(added_summon_key, None)
            rt.loader._global_mod_by_name.pop("MTest_CheckCustomValCreate", None)

    def test_record_entity_formation_index_pure_read_and_refill(self) -> None:
        """验证 RecordEntityFormationIndex 纯记录不摘除名册，且与 refill_next_infinite_monster / ClearRecordEntityFormation 配合正确。"""
        from simulator.vm.executor import ExecutionContext
        from simulator.vm.runtime import VMRuntime
        from simulator.vm.stage_sim_adapter import build_data_driven_stage

        ally = _make_dummy_entity("测试角色", speed=140.0)
        sim, director = build_data_driven_stage(30326043, [ally])
        rt = VMRuntime(sim)
        sim.vm_runtime = rt
        director.init_stage_abilities()
        runner = director.runner

        def _in_fmt_enemies():
            return [
                mrs.entity
                for mrs in runner.state.enemies
                if not getattr(mrs.entity, "_not_in_formation", False)
                and not getattr(mrs.entity, "_is_stage_controller", False)
            ]

        fmt_before = _in_fmt_enemies()
        self.assertGreaterEqual(len(fmt_before), 3)
        living_before = [e.name for e in runner.living_enemies()]

        # 1. 对存活怪执行 RecordEntityFormationIndex：纯记录槽位，不摘除名册、不置 _not_in_formation
        ctx = ExecutionContext(
            runtime=rt,
            caster_id="__LEVEL__",
            ability_name="TestRecordFmt",
            ability_target_ids=(fmt_before[0].name,),
        )
        rt.execute_tasks(
            [{"$type": "RPG.GameCore.RecordEntityFormationIndex", "TargetType": {"Alias": "AbilityTargetEntity"}}],
            ctx,
        )
        self.assertEqual([e.name for e in runner.living_enemies()], living_before)
        self.assertFalse(getattr(fmt_before[0], "_not_in_formation", False))
        self.assertEqual(runner.state.recorded_formation_slots, [0])

        # 2. 击杀 0 号与 2 号位后依次记录 [0, 2]，再按 LIFO (先 2 后 0) 补怪：新怪准确占位至原 0、2 号槽位
        runner.state.recorded_formation_slots.clear()
        fmt_before[0].current_hp = 0.0
        fmt_before[2].current_hp = 0.0
        for tid in (fmt_before[0].name, fmt_before[2].name):
            rt.execute_tasks(
                [{"$type": "RPG.GameCore.RecordEntityFormationIndex", "TargetType": {"Alias": "AbilityTargetEntity"}}],
                ExecutionContext(
                    runtime=rt,
                    caster_id="__LEVEL__",
                    ability_name="TestRecordFmt",
                    ability_target_ids=(tid,),
                ),
            )
        self.assertEqual(runner.state.recorded_formation_slots, [0, 2])

        slot_first = runner.state.recorded_formation_slots.pop()
        slot_second = runner.state.recorded_formation_slots.pop()
        self.assertEqual((slot_first, slot_second), (2, 0))
        refill_2 = runner.refill_next_infinite_monster(formation_slot=slot_first)
        refill_0 = runner.refill_next_infinite_monster(formation_slot=slot_second)
        self.assertIsNotNone(refill_2)
        self.assertIsNotNone(refill_0)

        fmt_after = _in_fmt_enemies()
        self.assertEqual(fmt_after[0].name, refill_0.name)  # type: ignore[union-attr]
        self.assertEqual(fmt_after[1].name, fmt_before[1].name)
        self.assertEqual(fmt_after[2].name, refill_2.name)  # type: ignore[union-attr]

        # 3. ClearRecordEntityFormation 清理未补满的阵亡尸体，保留活怪与控制器
        fmt_after[1].current_hp = 0.0
        rt.execute_tasks(
            [{"$type": "RPG.GameCore.RecordEntityFormationIndex", "TargetType": {"Alias": "AbilityTargetEntity"}}],
            ExecutionContext(
                runtime=rt,
                caster_id="__LEVEL__",
                ability_name="TestRecordFmt",
                ability_target_ids=(fmt_after[1].name,),
            ),
        )
        self.assertEqual(runner.state.recorded_formation_slots, [1])
        rt.execute_tasks([{"$type": "RPG.GameCore.ClearRecordEntityFormation", "Team": "TeamDark"}], ctx)
        self.assertEqual(runner.state.recorded_formation_slots, [])
        remaining_names = {mrs.entity.name for mrs in runner.state.enemies}
        self.assertNotIn(fmt_after[1].name, remaining_names)
        self.assertIn(refill_0.name, remaining_names)  # type: ignore[union-attr]
        self.assertTrue(any(getattr(mrs.entity, "_is_stage_controller", False) for mrs in runner.state.enemies))

    def test_action_state_false_with_reset_action_delay_in_own_turn_does_not_loop(self) -> None:
        """自然回合主动作内执行 ActionState=false + ResetActionDelay(SkipTargetTurn=true) 时不得触发 0-AV 死循环或泄漏跳过标记。"""
        from typing import Any
        from simulator.actions import AbilityDefinition, ResourceCost, TargetMode
        from simulator.protocols import KitHandler
        from simulator.vm.runtime import VMRuntime
        from simulator.vm.target_alias import ExecutionContext

        locker = _make_dummy_entity("锁定角色", speed=200.0)
        ally = _make_dummy_entity("队友", speed=100.0)
        enemy = _make_dummy_entity("木桩", speed=100.0, is_enemy=True)
        enemy.max_hp = 1e9
        enemy.current_hp = 1e9
        sim = TurnSimulator(entities=[locker, ally, enemy], use_techniques=False, auto_ult=False)
        rt = VMRuntime(sim)
        sim.vm_runtime = rt

        locker_execs: List[ActionKind] = []
        other_execs: List[str] = []

        class _LockerKit(KitHandler):
            def definition(self, kind: ActionKind) -> AbilityDefinition:
                return AbilityDefinition(
                    kind=kind,
                    name="测试自锁技能",
                    target_mode=TargetMode.SINGLE_ENEMY,
                    cost=ResourceCost(sp=0),
                )

            def execute(self, ctx: Any) -> None:
                locker_execs.append(ctx.kind)
                if len(locker_execs) == 1:
                    vm_ctx = ExecutionContext(
                        runtime=rt,
                        caster_id=locker.name,
                        modifier_owner_id=locker.name,
                        ability_name="TestFieldSelfLock",
                    )
                    rt.execute_tasks(
                        [
                            {
                                "$type": "RPG.GameCore.SetEntityActionState",
                                "UniqueName": "FieldLock",
                                "TargetType": {"Alias": "ModifierOwnerEntity"},
                                "ActionState": False,
                            },
                            {
                                "$type": "RPG.GameCore.ResetActionDelay",
                                "TargetType": {"Alias": "ModifierOwnerEntity"},
                                "SkipTargetTurn": True,
                            },
                        ],
                        vm_ctx,
                    )
                    self.assert_locked_mid_turn(vm_ctx)

            def assert_locked_mid_turn(self_kit, _ctx: Any) -> None:
                assert locker.distance_remaining >= 1e11
                assert getattr(locker, "_saved_distance_before_action_state_false", None) == 10000.0
                assert sim._is_action_bar_frozen(locker) is True

        class _SimpleKit(KitHandler):
            def definition(self, kind: ActionKind) -> AbilityDefinition:
                return AbilityDefinition(
                    kind=kind,
                    name="测试普攻",
                    target_mode=TargetMode.SINGLE_ENEMY,
                    cost=ResourceCost(sp=0),
                )

            def execute(self, ctx: Any) -> None:
                other_execs.append(self.owner_id)

        locker.kit = _LockerKit(locker.name, sim.port)
        ally.kit = _SimpleKit(ally.name, sim.port)
        enemy.kit = _SimpleKit(enemy.name, sim.port)

        # 1. 第一回合由 200 速的锁定角色先手并在主动作中挂载 ActionState=false + ResetActionDelay(SkipTargetTurn=true)
        first_actor = sim.step()
        self.assertIsNotNone(first_actor)
        self.assertEqual(first_actor.name, "锁定角色")  # type: ignore[union-attr]
        self.assertEqual(len(locker_execs), 1)
        self.assertGreaterEqual(locker.distance_remaining, 1e11)
        self.assertEqual(getattr(locker, "_saved_distance_before_action_state_false", None), 10000.0)
        self.assertTrue(sim._is_action_bar_frozen(locker))
        self.assertFalse(getattr(locker, "_vm_skip_current_turn", False))
        self.assertNotIn(locker.name, sim._ready_queue)

        # 2. 对 ActionState=false 实体执行 100% 拉条（ModifyActionDelay AddNormalizedValue=-1）不得将其拽回跑道
        rt.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.ModifyActionDelay",
                    "TargetType": {"Alias": "ModifierOwnerEntity"},
                    "AddNormalizedValue": {"IsDynamic": False, "FixedValue": {"Value": -1.0}},
                }
            ],
            ExecutionContext(
                runtime=rt,
                caster_id=ally.name,
                modifier_owner_id=locker.name,
                ability_name="TestAdvanceWhileLocked",
            ),
        )
        self.assertGreaterEqual(locker.distance_remaining, 1e11)
        self.assertNotIn(locker.name, sim._ready_queue)

        # 3. 连续推进 4 步：AV 必须正常推进，且只有队友与木桩行动，锁定角色不得触发 0-AV 死循环
        prev_av = sim.current_av
        for _ in range(4):
            actor = sim.step()
            self.assertIsNotNone(actor)
            self.assertNotEqual(actor.name, "锁定角色")  # type: ignore[union-attr]
            self.assertGreaterEqual(locker.distance_remaining, 1e11)
            self.assertNotIn(locker.name, sim._ready_queue)
        self.assertGreater(sim.current_av, prev_av)
        self.assertEqual(len(locker_execs), 1)
        self.assertEqual(len(other_execs), 4)

        # 4. 解除 ActionState=false：应准确恢复到 10000.0，并在下一自然回合真正执行主动作（_vm_skip_current_turn 未泄漏）
        rt.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.SetEntityActionState",
                    "UniqueName": "FieldLock",
                    "TargetType": {"Alias": "ModifierOwnerEntity"},
                    "ActionState": True,
                }
            ],
            ExecutionContext(
                runtime=rt,
                caster_id=locker.name,
                modifier_owner_id=locker.name,
                ability_name="TestFieldUnlock",
            ),
        )
        self.assertAlmostEqual(locker.distance_remaining, 10000.0)
        self.assertFalse(sim._is_action_bar_frozen(locker))

        stepped_names: List[str] = []
        for _ in range(6):
            actor = sim.step()
            self.assertIsNotNone(actor)
            stepped_names.append(actor.name)  # type: ignore[union-attr]
            if actor.name == "锁定角色":  # type: ignore[union-attr]
                break
        self.assertIn("锁定角色", stepped_names)
        self.assertEqual(len(locker_execs), 2)


if __name__ == "__main__":
    unittest.main()
