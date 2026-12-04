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


if __name__ == "__main__":
    unittest.main()
