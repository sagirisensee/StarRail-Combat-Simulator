"""Differential parity & micro-benchmark tests: Python kernel vs Rust `hsr_kernel` (PyO3).

Verifies 1-to-1 numeric and semantic parity across:
1. `dotnet_hash` (ASCII, CJK, symbols, and all official PostfixExpr builtin functions)
2. `CompiledPostfixExpr` (synthetic modern/legacy bytecodes + real official TurnBasedGameData abilities)
3. `priority_table` (`INSERT_ABILITY_PRIORITY_TABLE`, `INTERNAL_SCHEDULER_PRIORITY_TABLE`, overrides, deathrattle/summon checks)
4. `SkillPointManager` (consume/generate/overflow/max_sp)
5. `DamageCalculator` (standard 8-multiplier, Elation punchline, True damage, barrier/fatigue/enemy target)
"""

from __future__ import annotations

import math
import time
import unittest

import pytest

hsr_kernel = pytest.importorskip("hsr_kernel")

from simulator.actions import DamageType
from simulator.damage import DamageCalculator, DamageRequest
from simulator.entity import Entity
from simulator.priority_table import (
    INSERT_ABILITY_PRIORITY_TABLE,
    INTERNAL_SCHEDULER_PRIORITY_TABLE,
    is_deathrattle_priority_key,
    is_summon_priority_key,
    resolve_priority_rank,
)
from simulator.sp import SkillPointManager
from simulator.vm.expr import (
    BUILTIN_FUNCS,
    CompiledPostfixExpr,
    dotnet_hash,
    eval_compiled_expr,
)


class TestRustKernelParity(unittest.TestCase):
    def test_dotnet_hash_parity(self) -> None:
        samples = [
            "",
            "a",
            "ab",
            "SkillParam_0",
            "Avatar_1413_Skill01",
            "Modifier_Break_Quantum",
            "星穹铁道",
            "欢愉笑点_Test_123",
            *BUILTIN_FUNCS.keys(),
        ]
        for s in samples:
            self.assertEqual(hsr_kernel.dotnet_hash(s), dotnet_hash(s), f"mismatch for {s!r}")

    def test_postfix_expr_parity_and_speed(self) -> None:
        h_clamp = dotnet_hash("clamp")
        h_round = dotnet_hash("round")
        h_x = dotnet_hash("SkillParam_0")
        h_y = dotnet_hash("SkillParam_1")

        # Modern: clamp(round(x * 2.5 + y), 0.0, 10.0)
        ops = (1, 0, 1, 1, 1, 2, 0, 0, 4, 1, 3, 2, 16, 1, 0, 1, 0, 2, 16, 3, 17)
        fixed = (2.5, 0.0, 10.0)
        hashes = (h_clamp, h_round, h_x, h_y)

        py_expr = CompiledPostfixExpr(ops=ops, fixed_values=fixed, dynamic_hashes=hashes, is_legacy=False)
        rs_expr = hsr_kernel.CompiledPostfixExpr(list(ops), list(fixed), list(hashes))

        for x in (-3.0, 0.0, 1.0, 2.0, 3.0, 5.5):
            for y in (-1.0, 0.0, 0.5, 2.5):
                env = {h_x: x, h_y: y}
                py_val = eval_compiled_expr(py_expr, env)
                rs_val = rs_expr.eval(env)
                self.assertAlmostEqual(rs_val, py_val, places=12, msg=f"x={x}, y={y}")

                # Callable resolver parity
                rs_cb_val = rs_expr.eval(lambda h, _e=env: _e.get(h, 0.0))
                self.assertAlmostEqual(rs_cb_val, py_val, places=12)

        # Micro-benchmark: 50,000 inner-loop evaluations (zero-FFI Rust vs Python)
        env = {h_x: 1.75, h_y: 0.5}
        iters = 50_000
        t0 = time.perf_counter()
        py_acc = 0.0
        for _ in range(iters):
            py_acc += eval_compiled_expr(py_expr, env)
        py_dt = time.perf_counter() - t0

        t1 = time.perf_counter()
        rs_acc = hsr_kernel.bench_eval_expr(rs_expr, env, iters)
        rs_dt = time.perf_counter() - t1

        self.assertAlmostEqual(rs_acc, py_acc, places=6)
        self.assertLess(rs_dt, py_dt)
        print(
            f"\n[Expr Bench {iters}x] Python={py_dt*1000:.2f}ms | "
            f"Rust(no-FFI)={rs_dt*1000:.2f}ms | Speedup={py_dt/max(rs_dt,1e-9):.1f}x"
        )

    def test_priority_table_parity(self) -> None:
        overrides = {"MonsterDeathRattle": "DuringElationTime_MonsterDeathRattle"}
        all_keys = list(INSERT_ABILITY_PRIORITY_TABLE.keys()) + list(INTERNAL_SCHEDULER_PRIORITY_TABLE.keys()) + [
            "UnknownCustomKey",
            None,
        ]
        for key in all_keys:
            for ov in ({}, overrides):
                self.assertEqual(
                    hsr_kernel.resolve_priority_rank(key, ov),
                    resolve_priority_rank(key, ov),
                    f"rank mismatch for key={key!r}, ov={ov}",
                )
                self.assertEqual(
                    hsr_kernel.is_deathrattle_priority_key(key, ov),
                    is_deathrattle_priority_key(key, ov),
                )
                self.assertEqual(
                    hsr_kernel.is_summon_priority_key(key, ov),
                    is_summon_priority_key(key, ov),
                )

    def test_sp_manager_parity(self) -> None:
        py_sp = SkillPointManager(initial_sp=3, max_sp=5)
        rs_sp = hsr_kernel.SkillPointManager(initial_sp=3, max_sp=5)

        self.assertEqual(rs_sp.consume(1, "A", "Skill", 10.0), py_sp.consume(1, "A", "Skill", 10.0))
        self.assertEqual(rs_sp.generate(4, "B", "Ult", 12.0), py_sp.generate(4, "B", "Ult", 12.0))
        self.assertEqual(rs_sp.current_sp, py_sp.current_sp)
        self.assertEqual(rs_sp.total_wasted, py_sp.total_wasted)
        rs_sp.set_max_sp(7)
        py_sp.set_max_sp(7)
        self.assertEqual(rs_sp.generate(2, "C", "Basic", 15.0), py_sp.generate(2, "C", "Basic", 15.0))
        self.assertEqual(rs_sp.current_sp, py_sp.current_sp)

    def test_damage_calculator_parity(self) -> None:
        attacker = Entity(
            name="Attacker",
            base_speed=134.0,
            max_hp=3000.0,
            current_hp=3000.0,
            is_enemy=False,
            base_atk=3200.0,
            base_crit_rate=0.80,
            base_crit_dmg=1.65,
            level=80,
        )

        enemy = Entity(
            name="Enemy",
            base_speed=100.0,
            max_hp=100000.0,
            current_hp=100000.0,
            is_enemy=True,
            level=95,
        )

        # Case 1: Standard 8-multiplier hit
        req = DamageRequest(
            attacker=attacker,
            target=enemy,
            skill_multiplier=2.4,
            flat_damage=350.0,
            attacker_level=80,
            target_level=95,
            target_base_res=0.20,
            target_is_broken=False,
            force_crit=True,
            extra_dmg_boost=0.92,
            extra_def_ignore=0.35,
            extra_res_pen=0.24,
            extra_vuln=0.40,
            damage_type=DamageType.ULTIMATE,
        )
        py_bd = DamageCalculator.calculate(req)
        rs_bd = hsr_kernel.calculate_damage(
            base_stat=3200.0,
            skill_multiplier=2.4,
            flat_damage=350.0,
            attacker_level=80,
            target_level=95,
            target_is_enemy=True,
            attacker_is_enemy=False,
            target_base_res=0.20,
            target_is_broken=False,
            crit_rate=0.80,
            crit_dmg=1.65,
            force_crit=True,
            dmg_boost=0.92,
            attacker_def_ignore=0.35,
            res_pen=0.24,
            vuln=0.40,
            damage_tag="Ultimate",
        )
        self.assertAlmostEqual(rs_bd.final_damage, py_bd.final_damage, places=9)
        self.assertAlmostEqual(rs_bd.def_mult, py_bd.def_mult, places=12)
        self.assertAlmostEqual(rs_bd.res_mult, py_bd.res_mult, places=12)
        self.assertAlmostEqual(rs_bd.vuln_mult, py_bd.vuln_mult, places=12)

        # Case 2: Elation damage with punchlines
        req_el = DamageRequest(
            attacker=attacker,
            target=enemy,
            skill_multiplier=1.5,
            is_elation_dmg=True,
            elation_level_base=3767.55,
            elation_point_num=85.0,
            extra_elation=0.65,
            extra_elation_extra=0.30,
            force_crit=True,
            target_is_broken=True,
            target_base_res=0.0,
            damage_type=DamageType.ELATION,
        )
        py_el = DamageCalculator.calculate(req_el)
        rs_el = hsr_kernel.calculate_damage(
            base_stat=3767.55,
            skill_multiplier=1.5,
            attacker_level=80,
            target_level=95,
            target_is_enemy=True,
            target_base_res=0.0,
            target_is_broken=True,
            crit_dmg=1.65,
            force_crit=True,
            is_elation_dmg=True,
            elation_val=0.65,
            elation_extra_val=0.30,
            elation_point_num=85.0,
            damage_tag="Elation",
        )
        self.assertAlmostEqual(rs_el.final_damage, py_el.final_damage, places=9)
        self.assertAlmostEqual(rs_el.punchline_mult, py_el.punchline_mult, places=12)

    def test_status_manager_parity(self) -> None:
        from simulator.status import (
            DurationTiming,
            Modifier,
            ModifierOp,
            StackPolicy,
            StatType,
            StatusInstance,
            StatusManager,
            StatusTag,
        )

        robin = Entity(name="Robin", base_speed=120.0, max_hp=4000.0, current_hp=4000.0, base_atk=2500.0, base_white_atk=1200.0)
        dps = Entity(name="DPS", base_speed=134.0, max_hp=3000.0, current_hp=3000.0, base_atk=3000.0, base_white_atk=1300.0)

        py_sm = StatusManager(simulator=None)
        rs_sm = hsr_kernel.StatusManager()

        py_sm.add_status(StatusInstance(
            id="HostAura",
            name="HostAura",
            source=robin,
            target=robin,
            duration=1,
            timing=DurationTiming.TARGET_TURN_END,
            modifiers=[Modifier(StatType.ATK_PERCENT, ModifierOp.PERCENT, 0.50)],
            stack_policy=StackPolicy.REPLACE,
        ))
        rs_sm.add_status(
            "HostAura",
            "Robin",
            "Robin",
            [("ATK_PERCENT", "PERCENT", 0.50)],
            duration=1,
            timing="TARGET_TURN_END",
        )

        py_sm.add_status(StatusInstance(
            id="ChildCrit",
            name="ChildCrit",
            source=robin,
            target=dps,
            duration=None,
            modifiers=[
                Modifier(StatType.CRIT_DMG, ModifierOp.ADD, 0.45),
                Modifier(StatType.BREAK_EFFECT, ModifierOp.ADD, 0.23405),
            ],
            tags=[StatusTag.AURA_SHARED],
            parent_key="HostAura",
            parent_target_name="Robin",
        ))
        rs_sm.add_status(
            "ChildCrit",
            "Robin",
            "DPS",
            [("CRIT_DMG", "ADD", 0.45), ("BREAK_EFFECT", "ADD", 0.23405)],
            duration=None,
            tags=["aura_shared"],
            parent_key="HostAura",
            parent_target_name="Robin",
        )

        self.assertAlmostEqual(
            rs_sm.calculate_stat("Robin", 2500.0, "ATK_BASE", white_base=1200.0),
            py_sm.calculate_stat("Robin", 2500.0, StatType.ATK_BASE, white_base=1200.0),
            places=12,
        )
        self.assertAlmostEqual(
            rs_sm.calculate_stat("DPS", 1.0, "BREAK_EFFECT"),
            py_sm.calculate_stat("DPS", 1.0, StatType.BREAK_EFFECT),
            places=12,
        )

        # Parent expires -> child cascades away identically
        py_sm.tick_on_turn_end(robin)
        rs_sm.tick_on_turn_end("Robin")
        self.assertEqual(rs_sm.has_status("Robin", "HostAura"), py_sm.has_status("Robin", "HostAura"))
        self.assertEqual(rs_sm.has_status("DPS", "ChildCrit"), py_sm.has_status("DPS", "ChildCrit"))
        self.assertFalse(rs_sm.has_status("DPS", "ChildCrit"))

    def test_scheduler_fences_and_circular_shift_parity(self) -> None:
        rs_sched = hsr_kernel.ActionScheduler()
        rs_sched.add_entity("A", is_enemy=False, is_alive=True, follow_up_phase="NORMAL")
        rs_sched.add_entity("B", is_enemy=False, is_alive=True, follow_up_phase="NORMAL")
        rs_sched.add_entity("C", is_enemy=False, is_alive=True, follow_up_phase="NORMAL")
        rs_sched.add_entity("Mob", is_enemy=True, is_alive=True)

        rs_sched.enqueue(1, "A", category="FOLLOW_UP", phase="NORMAL")
        rs_sched.enqueue(2, "B", category="FOLLOW_UP", phase="NORMAL")
        rs_sched.enqueue(3, "C", category="FOLLOW_UP", phase="NORMAL")
        rs_sched.commit_staging_wave()

        popped = []
        while True:
            status, pid, actor = rs_sched.pop_next_intent()
            if status != "INTENT":
                break
            popped.append((pid, actor))
        self.assertEqual(popped, [(2, "B"), (3, "C"), (1, "A")])

        # Continuous action hold blocks non-Ultimate reserved head
        rs_sched.set_continuous_action_hold(True)
        rs_sched.enqueue(10, "A", category="RESERVED_EXTRA_TURN")
        rs_sched.enqueue(11, "B", category="ULTIMATE")
        rs_sched.commit_staging_wave()
        # Same wave sorts ULTIMATE before RESERVED_EXTRA_TURN -> 11 pops, then 10 is BLOCKED
        self.assertEqual(rs_sched.pop_next_intent(), ("INTENT", 11, "B"))
        self.assertEqual(rs_sched.pop_next_intent(), ("BLOCKED", None, None))
        rs_sched.set_continuous_action_hold(False)
        self.assertEqual(rs_sched.pop_next_intent(), ("INTENT", 10, "A"))

    def test_vm_ir_and_modifier_engine_parity(self) -> None:
        import json
        from simulator.vm.loader import GameDataLoader

        # 1. Load real TurnBasedGameData abilities into Rust CompiledAbilityBundle
        loader = GameDataLoader()
        loader.ensure_ability_index()
        bundle = hsr_kernel.CompiledAbilityBundle()
        sample_names = sorted(loader._ability_by_name.keys())[:40]
        for ab_name in sample_names:
            ab = loader.get_ability(ab_name)
            if ab is not None:
                bundle.load_ability_json(ab_name, json.dumps(ab, ensure_ascii=False))
        self.assertEqual(bundle.ability_count, len(sample_names))

        # 2. Verify Stacking, *Convert isolation, enemy DEF_SHRED, Dependency cascade, and Priority ordering
        bundle.load_ability_json(
            "Ab_Synthetic",
            json.dumps({
                "Modifiers": {
                    "M_Stack": {
                        "Stacking": "Stack",
                        "MaxLayer": {"FixedValue": {"Value": 3}},
                        "LifeTime": {"FixedValue": {"Value": 2}},
                        "LifeStepMoment": "TurnEnd",
                        "Properties": {"AttackAddedRatio": {"FixedValue": {"Value": 0.2}}},
                        "_CallbackList": [
                            {"Event": "OnBeforeHitAll", "Priority": -80, "CallbackConfig": []}
                        ],
                    },
                    "M_First": {
                        "Stacking": "Unique",
                        "_CallbackList": [
                            {"Event": "OnBeforeHitAll", "Priority": -92, "CallbackConfig": []}
                        ],
                    },
                    "M_Dep": {
                        "Stacking": "Unique",
                        "AdditionConfig": {
                            "DependencyOnAdd": {"DependentModifier": "M_Stack"},
                            "DependencyOnRemove": {"DependentModifier": "M_Stack"},
                        },
                    },
                    "M_DefDown": {
                        "Stacking": "Replace",
                        "StatusType": "Debuff",
                        "Properties": {"DefenceAddedRatio": {"FixedValue": {"Value": -0.30}}},
                    },
                }
            }),
        )
        eng = hsr_kernel.ModifierEngine()
        self.assertIsNone(eng.add_modifier(bundle, "DPS", "Sup", "M_Dep", "Ab_Synthetic"))

        u1, is_new1 = eng.add_modifier(
            bundle, "DPS", "Sup", "M_Stack", "Ab_Synthetic", current_turn_entity="DPS", current_turn_id=1
        )
        self.assertTrue(is_new1)
        u2, is_new2 = eng.add_modifier(bundle, "DPS", "Sup", "M_Stack", "Ab_Synthetic")
        self.assertFalse(is_new2)
        self.assertEqual(u1, u2)
        self.assertEqual(eng.get_layer(u1), 2)

        dep_uid, _ = eng.add_modifier(bundle, "DPS", "Sup", "M_Dep", "Ab_Synthetic")
        self.assertTrue(eng.has_modifier("DPS", "M_Dep"))

        # SpeedConvert excluded when exclude_transfers=True
        eng.stack_property(u1, "SpeedConvert", 15.0, is_convert=True)
        self.assertEqual(eng.get_stat_sums("DPS", "SPEED", exclude_transfers=False), (15.0, 0.0))
        self.assertEqual(eng.get_stat_sums("DPS", "SPEED", exclude_transfers=True), (0.0, 0.0))

        # Enemy DefenceAddedRatio=-0.30 -> DEF_SHRED=+0.30 (debuff)
        eng.add_modifier(bundle, "Boss", "Sup", "M_DefDown", "Ab_Synthetic")
        self.assertEqual(
            eng.get_stat_sums("Boss", "DEF_SHRED", category="debuff", is_enemy=True),
            (0.30, 0.0),
        )
        self.assertEqual(
            eng.get_stat_sums("Boss", "DEF_SHRED", category="buff", is_enemy=True),
            (0.0, 0.0),
        )

        # Priority ordering (-92 before -80)
        eng.add_modifier(bundle, "DPS", "Sup", "M_First", "Ab_Synthetic")
        cbs = eng.collect_event_callbacks(bundle, "OnBeforeHitAll", owner_id="DPS")
        self.assertEqual([c[2] for c in cbs], ["M_First", "M_Stack"])

        # Same-turn TurnEnd skip: turn 1 skipped (life_time stays 2), turn 2 -> 1, turn 3 -> expires & cascades M_Dep
        self.assertEqual(eng.tick_life_step(bundle, "TurnEnd", "DPS", current_turn_id=1), [])
        self.assertEqual(eng.tick_life_step(bundle, "TurnEnd", "DPS", current_turn_id=2), [])
        expired = eng.tick_life_step(bundle, "TurnEnd", "DPS", current_turn_id=3)
        self.assertIn(u1, expired)
        self.assertIn(dep_uid, expired)
        self.assertFalse(eng.has_modifier("DPS", "M_Dep"))

    def test_vm_battle_world_executor_parity_and_speed(self) -> None:
        import json

        w = hsr_kernel.BattleWorld(crit_mode="always")
        w.add_entity(
            "DPS",
            base_speed=134.0,
            max_hp=3000.0,
            is_enemy=False,
            base_atk=3000.0,
            base_white_atk=1200.0,
            base_crit_rate=1.0,
            base_crit_dmg=1.50,
            level=80,
            element="Quantum",
            max_energy=120.0,
        )
        w.add_entity("Sup", base_speed=160.0, max_hp=2500.0, is_enemy=False)
        w.add_entity("MemoDPS", base_speed=100.0, max_hp=1500.0, is_enemy=False, is_memosprite=True, master_name="DPS")
        w.add_entity(
            "Boss",
            base_speed=100.0,
            max_hp=10_000_000.0,
            is_enemy=True,
            level=90,
            weaknesses=["Quantum"],
            max_toughness=120.0,
        )
        w.add_entity("Mob", base_speed=95.0, max_hp=50000.0, is_enemy=True, level=90)

        # TargetAlias parity
        self.assertEqual(w.resolve_target_alias("AllLightTeam - Caster", "DPS"), ["Sup", "MemoDPS"])
        self.assertEqual(
            w.resolve_target_alias("AllLightTeam.RemoveServant.SortByHP.SelectFirst", "DPS"),
            ["Sup"],
        )
        self.assertEqual(
            w.resolve_target_alias("Caster.GetServant + AbilityTargetAdjoinEntity", "DPS", ["Boss"]),
            ["MemoDPS", "Mob"],
        )

        # Predicate parity
        pred = json.dumps({
            "$type": "RPG.GameCore.ByAnd",
            "PredicateList": [
                {
                    "$type": "RPG.GameCore.ByCompareBP",
                    "CompareType": "GreaterEqual",
                    "CompareValue": {"FixedValue": {"Value": 3}},
                },
                {
                    "$type": "RPG.GameCore.ByHasStanceWeak",
                    "TargetType": {"Alias": "AbilityTargetEntity"},
                    "WeakType": {"DamageType": "Quantum"},
                },
            ],
        })
        self.assertTrue(w.eval_predicate_json(pred, "DPS", ["Boss"]))
        self.assertFalse(w.eval_predicate_json(pred, "DPS", ["Mob"]))

        # Full end-to-end ConfigAbility execution (Predicate -> BP -> Modifier -> OnBeforeHitAll -> Damage -> Toughness/Energy)
        ab_json = json.dumps({
            "OnStart": [
                {
                    "$type": "RPG.GameCore.PredicateTaskList",
                    "Predicate": {
                        "$type": "RPG.GameCore.ByCompareBP",
                        "CompareType": "GreaterEqual",
                        "CompareValue": {"FixedValue": {"Value": 1}},
                    },
                    "SuccessTaskList": [
                        {
                            "$type": "RPG.GameCore.ModifyTeamBoostPoint",
                            "AddValue": {"FixedValue": {"Value": -1}},
                        },
                        {
                            "$type": "RPG.GameCore.AddModifier",
                            "TargetType": {"Alias": "Caster"},
                            "ModifierName": "M_SkillBuff",
                        },
                        {
                            "$type": "RPG.GameCore.DamageByAttackProperty",
                            "TargetType": {"Alias": "AbilityTargetEntity"},
                            "AttackProperty": {
                                "DamageType": "Quantum",
                                "DamageProperty": "Attack",
                                "DamagePercentage": {"FixedValue": {"Value": 2.0}},
                                "StanceValue": {"FixedValue": {"Value": 30.0}},
                                "SPHitRatio": {"FixedValue": {"Value": 30.0}},
                            },
                        },
                    ],
                }
            ],
            "Modifiers": {
                "M_SkillBuff": {
                    "Stacking": "Replace",
                    "LifeTime": {"FixedValue": {"Value": 2}},
                    "Properties": {
                        "AttackAddedRatio": {"FixedValue": {"Value": 0.50}},
                    },
                    "_CallbackList": [
                        {
                            "Event": "OnBeforeHitAll",
                            "Priority": -80,
                            "CallbackConfig": [
                                {
                                    "$type": "RPG.GameCore.ModifyDamageData",
                                    "Property": "AllDamageTypeAddedRatio",
                                    "Value": {"FixedValue": {"Value": 0.30}},
                                }
                            ],
                        }
                    ],
                }
            },
        })
        w.load_ability_json("Ab_Skill", ab_json)
        w.execute_ability("Ab_Skill", "DPS", ["Boss"])

        self.assertEqual(w.current_sp, 2)
        self.assertTrue(w.has_modifier("DPS", "M_SkillBuff"))
        expected_dmg = (3000.0 + 1200.0 * 0.50) * 2.0 * 2.5 * 1.3 * (1000.0 / 2100.0) * 1.0 * 1.0 * 0.9
        self.assertAlmostEqual(w.total_damage, expected_dmg, places=6)
        self.assertAlmostEqual(w.entity_toughness("Boss"), 90.0, places=6)
        self.assertAlmostEqual(w.entity_energy("DPS"), 30.0, places=6)

        # Throughput benchmark: 1,000 full ability executions (Modifier + OnBeforeHitAll + Damage)
        bench_ab = json.dumps({
            "OnStart": [
                {
                    "$type": "RPG.GameCore.AddModifier",
                    "TargetType": {"Alias": "Caster"},
                    "ModifierName": "M_SkillBuff",
                },
                {
                    "$type": "RPG.GameCore.DamageByAttackProperty",
                    "TargetType": {"Alias": "AbilityTargetEntity"},
                    "AttackProperty": {
                        "DamageType": "Quantum",
                        "DamageProperty": "Attack",
                        "DamagePercentage": {"FixedValue": {"Value": 2.0}},
                    },
                },
            ]
        })
        w.load_ability_json("Ab_Bench", bench_ab)
        t0 = time.perf_counter()
        w.bench_execute_ability("Ab_Bench", "DPS", ["Boss"], 1000)
        dt_ms = (time.perf_counter() - t0) * 1000.0
        print(f"\n[Rust VM BattleWorld 1,000x full ability+OnBeforeHitAll+Damage] {dt_ms:.2f}ms ({dt_ms/1000:.4f}ms/cast)")
        self.assertEqual(w.damage_count, 1001)

    def test_turn_simulator_full_loop_and_rollout_speed(self) -> None:
        import json

        sim = hsr_kernel.TurnSimulator(crit_mode="always", auto_ult=True, initial_sp=3, max_sp=5)
        sim.load_ability_json(
            "Ab_Basic",
            json.dumps({
                "OnStart": [{
                    "$type": "RPG.GameCore.DamageByAttackProperty",
                    "TargetType": {"Alias": "AbilityTargetEntity"},
                    "AttackProperty": {
                        "DamageType": "Quantum",
                        "DamageProperty": "Attack",
                        "DamagePercentage": {"FixedValue": {"Value": 1.0}},
                        "StanceValue": {"FixedValue": {"Value": 10.0}},
                        "SPHitRatio": {"FixedValue": {"Value": 20.0}},
                    },
                }]
            }),
        )
        sim.load_ability_json(
            "Ab_Skill",
            json.dumps({
                "OnStart": [
                    {
                        "$type": "RPG.GameCore.AddModifier",
                        "TargetType": {"Alias": "Caster"},
                        "ModifierName": "M_AtkUp",
                    },
                    {
                        "$type": "RPG.GameCore.DamageByAttackProperty",
                        "TargetType": {"Alias": "AbilityTargetEntity"},
                        "AttackProperty": {
                            "DamageType": "Quantum",
                            "DamageProperty": "Attack",
                            "DamagePercentage": {"FixedValue": {"Value": 2.2}},
                            "StanceValue": {"FixedValue": {"Value": 30.0}},
                            "SPHitRatio": {"FixedValue": {"Value": 35.0}},
                        },
                    },
                ],
                "Modifiers": {
                    "M_AtkUp": {
                        "Stacking": "Replace",
                        "LifeTime": {"FixedValue": {"Value": 2}},
                        "Properties": {"AttackAddedRatio": {"FixedValue": {"Value": 0.40}}},
                    }
                },
            }),
        )
        sim.load_ability_json(
            "Ab_Ult",
            json.dumps({
                "OnStart": [{
                    "$type": "RPG.GameCore.DamageByAttackProperty",
                    "TargetType": {"Alias": "AbilityTargetEntity"},
                    "AttackProperty": {
                        "DamageType": "Quantum",
                        "DamageProperty": "Attack",
                        "DamagePercentage": {"FixedValue": {"Value": 4.0}},
                        "StanceValue": {"FixedValue": {"Value": 60.0}},
                        "SPHitRatio": {"FixedValue": {"Value": 5.0}},
                    },
                }]
            }),
        )
        sim.load_ability_json(
            "Ab_Enemy",
            json.dumps({
                "OnStart": [{
                    "$type": "RPG.GameCore.DamageByAttackProperty",
                    "TargetType": {"Alias": "AllLightTeam.SelectFirst"},
                    "AttackProperty": {
                        "DamageType": "Physical",
                        "DamageProperty": "Attack",
                        "DamagePercentage": {"FixedValue": {"Value": 0.5}},
                    },
                }]
            }),
        )

        sim.add_entity(
            "DPS",
            base_speed=134.0,
            max_hp=3500.0,
            is_enemy=False,
            base_atk=3000.0,
            base_white_atk=1200.0,
            base_crit_rate=1.0,
            base_crit_dmg=1.5,
            level=80,
            element="Quantum",
            max_energy=100.0,
            initial_energy=65.0,
            policy="EE",
            basic_ability="Ab_Basic",
            skill_ability="Ab_Skill",
            ult_ability="Ab_Ult",
        )
        sim.add_entity(
            "Sup",
            base_speed=160.0,
            max_hp=4000.0,
            is_enemy=False,
            base_atk=1800.0,
            element="Quantum",
            max_energy=120.0,
            policy="A",
            basic_ability="Ab_Basic",
            skill_ability="Ab_Skill",
        )
        sim.add_entity(
            "Wave1_Mob",
            base_speed=100.0,
            max_hp=35000.0,
            is_enemy=True,
            level=90,
            weaknesses=["Quantum"],
            max_toughness=60.0,
            enemy_skills=["Ab_Enemy"],
        )
        sim.add_wave_enemy(
            2,
            "Wave2_Boss",
            base_speed=110.0,
            max_hp=500000.0,
            level=90,
            weaknesses=["Quantum"],
            max_toughness=120.0,
            enemy_skills=["Ab_Enemy"],
        )

        # Single full battle run (2 waves, 250 AV, auto-ult, AV runway tie-breaking)
        base_clone = sim.clone_sim()
        summary = sim.run_until_av(max_av=250.0, max_turns=50)
        self.assertGreaterEqual(summary["total_turns"], 6)
        self.assertEqual(summary["final_wave"], 2)
        self.assertGreater(summary["total_damage"], 35000.0)
        actions = sim.turn_log_actions()
        self.assertTrue(any(a[4] == "Ultimate" for a in actions))

        # Benchmark: 500 full multi-wave battle rollouts (clone + run_until_av(250.0))
        t0 = time.perf_counter()
        avg_dmg = base_clone.bench_rollouts(max_av=250.0, max_turns=50, rollouts=500)
        dt_ms = (time.perf_counter() - t0) * 1000.0
        self.assertAlmostEqual(avg_dmg, summary["total_damage"], places=6)
        print(
            f"\n[Rust TurnSimulator 500x full multi-wave rollouts (250 AV)] "
            f"{dt_ms:.2f}ms total ({dt_ms/500:.3f}ms/battle | {500/(dt_ms/1000):.0f} battles/s)"
        )

    def test_v2_golden_case_420564_bridge_stat_parity_and_execution(self) -> None:
        from simulator.vm.rust_bridge import build_v2_case_pair, verify_base_stat_parity

        py_sim, rust_sim, export_stats, _meta = build_v2_case_pair(
            "battle_20261124_085116.jsonl",
            crit_mode="always",
            sync_modifiers=False,
        )
        self.assertEqual(export_stats.entities_exported, 7)
        self.assertGreaterEqual(export_stats.abilities_loaded, 80)
        self.assertGreaterEqual(export_stats.global_modifiers_loaded, 7000)
        self.assertGreaterEqual(export_stats.global_templates_loaded, 700)
        self.assertGreaterEqual(export_stats.dynamic_entries_loaded, 200)
        self.assertGreater(export_stats.rank_hashes_loaded, 0)

        # 1. Exact 63/63 base/panel stat parity across all 7 exported entities
        parity = verify_base_stat_parity(py_sim, rust_sim)
        self.assertEqual(parity["checked"], 63)
        self.assertEqual(parity["mismatches"], [])

        # 2. Direct real TurnBasedGameData multi-phase ConfigAbility execution (Phase01 -> Phase02)
        enemy_target = next(e.name for e in py_sim.entities if e.is_enemy and not getattr(e, "is_unselectable", False))
        cases = [
            ("风堇", "Avatar_Hyacine_00_Skill01_Phase01", 1),
            ("缇宝", "Avatar_Tribbie_00_Skill01_Phase01", 1),
            ("长夜月", "Avatar_Evernight_00_Skill01_Phase01", 1),
            ("长夜", "Servant_EvernightServant_00_Skill01_Phase01", 6),
        ]
        for caster, ability_name, expected_hits in cases:
            sim_copy = rust_sim.clone_sim()
            sim_copy.execute_ability(ability_name, caster, [enemy_target])
            records = sim_copy.damage_log_records()
            self.assertEqual(len(records), expected_hits, f"{caster} {ability_name} hit count")
            self.assertGreater(sim_copy.total_damage, 0.0, f"{caster} {ability_name} damage")

        # 3. Real V2 420564 full simulation loop + Arc-shared rollout benchmark
        run_sim = rust_sim.clone_sim()
        summary = run_sim.run_until_av(max_av=150.0, max_turns=40)
        self.assertGreater(summary["total_turns"], 5)
        self.assertGreater(summary["total_damage"], 0.0)

        rollouts = 200
        t0 = time.perf_counter()
        avg_dmg = rust_sim.bench_rollouts(max_av=150.0, max_turns=40, rollouts=rollouts)
        dt_ms = (time.perf_counter() - t0) * 1000.0
        self.assertAlmostEqual(avg_dmg, summary["total_damage"], places=6)
        print(
            f"\n[Real V2 420564 Bridge {rollouts}x rollouts (150 AV, 7599 gmods Arc-shared)] "
            f"{dt_ms:.2f}ms total ({dt_ms/rollouts:.3f}ms/battle | {rollouts/(dt_ms/1000):.0f} battles/s)"
        )

    def test_v2_golden_case_420564_live_stat_and_hit1_damage_parity(self) -> None:
        from simulator.events import DamageAppliedEvent
        from simulator.vm.rust_bridge import build_v2_case_pair, verify_live_stat_parity

        py_sim, rust_sim, export_stats, _meta = build_v2_case_pair(
            "battle_20261124_085116.jsonl",
            crit_mode="always",
            sync_modifiers=True,
        )
        self.assertGreaterEqual(export_stats.modifiers_synced, 150)
        self.assertGreaterEqual(export_stats.abilities_loaded, 100)

        # 1. Exact 84/84 live post-init stat parity (including all 177 active modifiers)
        live_parity = verify_live_stat_parity(py_sim, rust_sim)
        self.assertEqual(live_parity["checked"], 84)
        self.assertEqual(live_parity["mismatches"], [])

        # 2. Bit-exact (< 0.0001%) live primary-hit damage parity across 3 real characters
        target = "含辛茹苦的列车长"
        for caster, ability_name in [
            ("风堇", "Avatar_Hyacine_00_Skill01_Phase01"),
            ("缇宝", "Avatar_Tribbie_00_Skill01_Phase01"),
            ("长夜月", "Avatar_Evernight_00_Skill01_Phase01"),
        ]:
            py_case, rs_case, _, _ = build_v2_case_pair(
                "battle_20261124_085116.jsonl",
                crit_mode="always",
                sync_modifiers=True,
            )
            py_dmgs: list[float] = []
            py_case.event_bus.subscribe(
                DamageAppliedEvent,
                lambda ev, _buf=py_dmgs: _buf.append(float(ev.damage)),
            )
            py_case.vm_runtime.trigger_ability(
                caster_id=caster,
                ability_name=ability_name,
                target_ids=[target],
                current_skill_type="Normal",
                current_attack_type="Normal",
            )
            rs_case.execute_ability(ability_name, caster, [target], "Normal", "Normal")
            rs_records = rs_case.damage_log_records()

            self.assertGreater(len(py_dmgs), 0, f"{caster} py damage missing")
            self.assertGreater(len(rs_records), 0, f"{caster} rust damage missing")
            py_hit1 = py_dmgs[0]
            rs_hit1 = rs_records[0][5]
            rel_err = abs(rs_hit1 - py_hit1) / max(abs(py_hit1), 1e-12)
            self.assertLess(
                rel_err,
                1e-6,
                f"{caster} {ability_name}: py={py_hit1:.6f} vs rs={rs_hit1:.6f} (rel={rel_err:.8%})",
            )

    def test_v2_golden_case_420564_tribbie_ult_4hit_chain_parity(self) -> None:
        from simulator.events import DamageAppliedEvent
        from simulator.vm.rust_bridge import build_v2_case_pair

        py_case, rs_case, _, _ = build_v2_case_pair(
            "battle_20261124_085116.jsonl",
            crit_mode="always",
            sync_modifiers=True,
        )
        # Prevent Python TurnResolver from auto-firing a second queued Ultimate during resolve_all()
        py_case.auto_ult = False
        for ent in py_case.entities:
            ent.energy = 0.0

        target = "含辛茹苦的列车长"
        py_dmgs: list[float] = []
        py_case.event_bus.subscribe(
            DamageAppliedEvent,
            lambda ev, _buf=py_dmgs: _buf.append(float(ev.damage)),
        )
        py_case.vm_runtime.trigger_ability(
            caster_id="缇宝",
            ability_name="Avatar_Tribbie_00_Skill03_Phase01",
            target_ids=[target],
            current_skill_type="Ultra",
            current_attack_type="Ultra",
        )
        rs_case.execute_ability("Avatar_Tribbie_00_Skill03_Phase01", "缇宝", [target], "Ultra", "Ultra")
        rs_dmgs = [rec[5] for rec in rs_case.damage_log_records()]

        # 4-hit chain: Ult primary hit + 2x E2 Additional hits + E1 True Damage
        self.assertEqual(len(py_dmgs), 4, f"expected 4 hits in Python, got {py_dmgs}")
        self.assertEqual(len(rs_dmgs), 4, f"expected 4 hits in Rust, got {rs_dmgs}")
        for idx, (py_d, rs_d) in enumerate(zip(py_dmgs, rs_dmgs), start=1):
            rel_err = abs(rs_d - py_d) / max(abs(py_d), 1e-12)
            self.assertLess(
                rel_err,
                1e-6,
                f"Tribbie Ult hit #{idx}: py={py_d:.6f} vs rs={rs_d:.6f} (rel={rel_err:.8%})",
            )

    def test_v2_golden_case_420564_evernight_servant_6hit_and_summon_parity(self) -> None:
        from simulator.events import DamageAppliedEvent
        from simulator.vm.rust_bridge import build_v2_case_pair

        def _clear_py_scheduler(sim) -> None:
            for attr in ("_staging_intents", "_immediate_queue", "_followup_queue", "_reserved_queue", "_voyage_queue"):
                q = getattr(sim.scheduler, attr, None)
                if isinstance(q, list):
                    q.clear()

        target = "含辛茹苦的列车长"

        # Case A: 1-enemy state (Evernight E1 1.5x BaseDamageMultiRatio + grouped attack lifecycle)
        py_a, rs_a, _, _ = build_v2_case_pair(
            "battle_20261124_085116.jsonl",
            crit_mode="always",
            sync_modifiers=True,
        )
        py_a.auto_ult = False
        for ent in py_a.entities:
            ent.energy = 0.0
        _clear_py_scheduler(py_a)

        py_dmgs_a: list[float] = []
        py_a.event_bus.subscribe(DamageAppliedEvent, lambda ev: py_dmgs_a.append(float(ev.damage)))
        py_a.vm_runtime.trigger_ability(
            caster_id="长夜",
            ability_name="Servant_EvernightServant_00_Skill01_Phase01",
            target_ids=[target],
            current_skill_type="Servant",
            current_attack_type="Servant",
        )
        rs_a.execute_ability("Servant_EvernightServant_00_Skill01_Phase01", "长夜", [target], "Servant", "Servant")
        rs_dmgs_a = [rec[5] for rec in rs_a.damage_log_records()]

        self.assertEqual(len(py_dmgs_a), 6, f"Case A expected 6 hits in Python, got {py_dmgs_a}")
        self.assertEqual(len(rs_dmgs_a), 6, f"Case A expected 6 hits in Rust, got {rs_dmgs_a}")
        for idx, (py_d, rs_d) in enumerate(zip(py_dmgs_a, rs_dmgs_a), start=1):
            rel_err = abs(rs_d - py_d) / max(abs(py_d), 1e-12)
            self.assertLess(
                rel_err,
                1e-6,
                f"Evernight Servant 1-enemy hit #{idx}: py={py_d:.6f} vs rs={rs_d:.6f} (rel={rel_err:.8%})",
            )

        # Case B: 5-enemy post-SummonMonster state (Evernight E1 shifts 1.5x -> 1.20x)
        py_b, rs_b, _, _ = build_v2_case_pair(
            "battle_20261124_085116.jsonl",
            crit_mode="always",
            sync_modifiers=True,
        )
        py_b.auto_ult = False
        for ent in py_b.entities:
            ent.energy = 0.0

        be_name = next(e.name for e in py_b.entities if getattr(e, "is_battle_event", False))
        py_b.vm_runtime.trigger_ability(
            caster_id=be_name,
            ability_name="BattleEventAbility_W5_Pam_SummonMonster_IF",
            target_ids=[be_name],
        )
        _clear_py_scheduler(py_b)
        rs_b.execute_ability("BattleEventAbility_W5_Pam_SummonMonster_IF", be_name, [be_name])

        rs_names = rs_b.entity_names()
        self.assertIn("破晓战队•赤焰_1", rs_names)
        self.assertIn("破晓战队•灰烬_1", rs_names)

        py_dmgs_b: list[float] = []
        py_b.event_bus.subscribe(DamageAppliedEvent, lambda ev: py_dmgs_b.append(float(ev.damage)))
        py_b.vm_runtime.trigger_ability(
            caster_id="长夜",
            ability_name="Servant_EvernightServant_00_Skill01_Phase01",
            target_ids=[target],
            current_skill_type="Servant",
            current_attack_type="Servant",
        )
        rs_b.execute_ability("Servant_EvernightServant_00_Skill01_Phase01", "长夜", [target], "Servant", "Servant")
        rs_dmgs_b = [rec[5] for rec in rs_b.damage_log_records()]

        self.assertEqual(len(py_dmgs_b), 6, f"Case B expected 6 hits in Python, got {py_dmgs_b}")
        self.assertEqual(len(rs_dmgs_b), 6, f"Case B expected 6 hits in Rust, got {rs_dmgs_b}")
        # Verify E1 ratio shifted 1.5x -> 1.20x (5 enemies total: 1.20 / 1.50 = 0.80)
        self.assertAlmostEqual(rs_dmgs_b[0] / rs_dmgs_a[0], 1.20 / 1.50, places=9)
        for idx, (py_d, rs_d) in enumerate(zip(py_dmgs_b, rs_dmgs_b), start=1):
            rel_err = abs(rs_d - py_d) / max(abs(py_d), 1e-12)
            self.assertLess(
                rel_err,
                1e-6,
                f"Evernight Servant 3-enemy hit #{idx}: py={py_d:.6f} vs rs={rs_d:.6f} (rel={rel_err:.8%})",
            )

    def test_v2_golden_case_420564_5turn_step_parity(self) -> None:
        from simulator.events import DamageAppliedEvent
        from simulator.vm.rust_bridge import build_v2_case_pair

        py_sim, rs_sim, _, _ = build_v2_case_pair(
            "battle_20261124_085116.jsonl",
            crit_mode="always",
            sync_modifiers=True,
        )
        py_sim.auto_ult = False
        rs_sim.set_auto_ult(False)

        py_dmgs: list[float] = []
        py_sim.event_bus.subscribe(
            DamageAppliedEvent,
            lambda ev: py_dmgs.append(float(ev.damage)),
        )

        for turn in range(1, 6):
            py_before = len(py_dmgs)
            rs_before = len(rs_sim.damage_log_records())
            py_ent = py_sim.step()
            rs_actor = rs_sim.step()
            py_actor = py_ent.name if hasattr(py_ent, "name") else str(py_ent)

            self.assertEqual(rs_actor, py_actor, f"Turn {turn} actor mismatch")
            self.assertLess(
                abs(rs_sim.current_av - py_sim.current_av),
                1e-4,
                f"Turn {turn} AV mismatch: py={py_sim.current_av:.6f} vs rs={rs_sim.current_av:.6f}",
            )
            self.assertEqual(
                rs_sim.current_sp,
                py_sim.sp.current_sp,
                f"Turn {turn} SP mismatch",
            )

            py_turn = py_dmgs[py_before:]
            rs_turn = [rec[5] for rec in rs_sim.damage_log_records()[rs_before:]]
            self.assertEqual(
                len(rs_turn),
                len(py_turn),
                f"Turn {turn} ({py_actor}) hit count mismatch: py={len(py_turn)} vs rs={len(rs_turn)}",
            )
            py_sum = sum(py_turn)
            rs_sum = sum(rs_turn)
            if py_sum > 0.0 or rs_sum > 0.0:
                rel_err = abs(rs_sum - py_sum) / max(abs(py_sum), 1e-12)
                self.assertLess(
                    rel_err,
                    1e-6,
                    f"Turn {turn} ({py_actor}) damage sum mismatch: py={py_sum:.6f} vs rs={rs_sum:.6f} (rel={rel_err:.8%})",
                )

    def _assert_v2_case_turn_parity(
        self,
        log_file: str,
        max_turns: int,
        min_turns_expected: int,
    ) -> int:
        from simulator.events import DamageAppliedEvent
        from simulator.vm.rust_bridge import build_v2_case_pair

        py_sim, rs_sim, _, _ = build_v2_case_pair(
            log_file,
            crit_mode="always",
            sync_modifiers=True,
        )
        py_sim.auto_ult = False
        rs_sim.set_auto_ult(False)

        py_dmgs: list[float] = []
        py_sim.event_bus.subscribe(
            DamageAppliedEvent,
            lambda ev: py_dmgs.append(float(ev.damage)),
        )

        def _py_has_living(is_enemy: bool) -> bool:
            return any(
                e.is_enemy == is_enemy
                and not getattr(e, "is_countdown", False)
                and not getattr(e, "_is_stage_controller", False)
                and (e.current_hp > 0 or getattr(e, "is_infinite_hp", False))
                for e in py_sim.entities
            )

        turns_verified = 0
        for turn in range(1, max_turns + 1):
            if not _py_has_living(True) or not _py_has_living(False):
                break
            py_before = len(py_dmgs)
            rs_before = len(rs_sim.damage_log_records())
            py_ent = py_sim.step()
            rs_actor = rs_sim.step()
            if py_ent is None and rs_actor is None:
                break
            turns_verified = turn
            py_actor = py_ent.name if hasattr(py_ent, "name") else str(py_ent)

            self.assertEqual(rs_actor, py_actor, f"{log_file} T{turn} actor mismatch")
            self.assertLess(
                abs(rs_sim.current_av - py_sim.current_av),
                1e-4,
                f"{log_file} T{turn} AV mismatch: py={py_sim.current_av:.6f} vs rs={rs_sim.current_av:.6f}",
            )
            self.assertEqual(
                rs_sim.current_sp,
                py_sim.sp.current_sp,
                f"{log_file} T{turn} SP mismatch",
            )

            py_turn = py_dmgs[py_before:]
            rs_turn = [rec[5] for rec in rs_sim.damage_log_records()[rs_before:]]
            self.assertEqual(
                len(rs_turn),
                len(py_turn),
                f"{log_file} T{turn} ({py_actor}) hit count mismatch: py={len(py_turn)} vs rs={len(rs_turn)}",
            )
            py_sum = sum(py_turn)
            rs_sum = sum(rs_turn)
            if py_sum > 0.0 or rs_sum > 0.0:
                rel_err = abs(rs_sum - py_sum) / max(abs(py_sum), 1e-12)
                self.assertLess(
                    rel_err,
                    1e-6,
                    f"{log_file} T{turn} ({py_actor}) damage sum mismatch: py={py_sum:.6f} vs rs={rs_sum:.6f} (rel={rel_err:.8%})",
                )

        self.assertGreaterEqual(
            turns_verified,
            min_turns_expected,
            f"{log_file} verified only {turns_verified} turns (< {min_turns_expected})",
        )
        return turns_verified

    def test_v2_golden_case_420564_full_battle_parity(self) -> None:
        """Verify 100% exact full-battle parity on 420564 (all 41 turns until defeat at AV 328.2828)."""
        verified = self._assert_v2_case_turn_parity(
            "battle_20261124_085116.jsonl",
            max_turns=120,
            min_turns_expected=41,
        )
        self.assertEqual(verified, 41)

    def test_v2_golden_multi_case_step_parity(self) -> None:
        """Verify multi-case exact turn-by-turn parity across 30510021, 30326041, 30126122, and 30126123."""
        self._assert_v2_case_turn_parity("battle_20261025_131019.jsonl", max_turns=25, min_turns_expected=25)
        self._assert_v2_case_turn_parity("battle_20261026_062503.jsonl", max_turns=25, min_turns_expected=25)
        self._assert_v2_case_turn_parity("battle_20261101_171232.jsonl", max_turns=26, min_turns_expected=26)
        self._assert_v2_case_turn_parity("battle_20261122_023749.jsonl", max_turns=45, min_turns_expected=45)
        self._assert_v2_case_turn_parity("battle_20261122_193501.jsonl", max_turns=45, min_turns_expected=45)
        self._assert_v2_case_turn_parity("battle_20261130_060208.jsonl", max_turns=14, min_turns_expected=14)
        self._assert_v2_case_turn_parity("battle_20261114_155925.jsonl", max_turns=20, min_turns_expected=20)

    def test_bridge_t0_invariants_across_golden_cases(self) -> None:
        """Verify bidirectional t=0 bridge invariants (roster, HP/energy/toughness/dist, SP/AV, modifiers, 12 live stats)."""
        from simulator.vm.rust_bridge import build_v2_case_pair, verify_bridge_invariants

        for log_file in (
            "battle_20261124_085116.jsonl",
            "battle_20261122_023749.jsonl",
            "battle_20261114_155925.jsonl",
            "battle_20261203_031656.jsonl",
            "battle_20261128_031017.jsonl",
        ):
            py_sim, rs_sim, _, _ = build_v2_case_pair(log_file)
            res = verify_bridge_invariants(py_sim, rs_sim)
            self.assertEqual(
                res["mismatches"],
                [],
                f"{log_file} t=0 bridge invariant drift: {res['mismatches'][:5]}",
            )

    def test_rust_reconcile_av_drift_fail_fast(self) -> None:
        """Verify Rust V2 GT reconciliation fails fast with AVDriftError on turn AV drift."""
        from scripts.rust_reconcile import AVDriftError, reconcile_rust_case

        # Clean aligned case must pass with zero AV drift
        res = reconcile_rust_case(
            "battle_20261114_155925.jsonl",
            stop_on_av_drift=True,
            raise_on_av_drift=True,
        )
        self.assertIsNone(res["av_drift"])
        self.assertLess(res["tot_err"], 1e-6)
        self.assertLess(res["max_turn_err"], 1e-6)

        # Force drift violation via impossible tolerance: must abort immediately with AVDriftError
        with self.assertRaises(AVDriftError) as ctx:
            reconcile_rust_case(
                "battle_20261114_155925.jsonl",
                stop_on_av_drift=True,
                av_drift_tol=-1.0,
                raise_on_av_drift=True,
            )
        self.assertLessEqual(ctx.exception.drift["turn_idx"], 1)

        # Non-raising mode must stop early on first drifted turn without finishing the battle
        stopped = reconcile_rust_case(
            "battle_20261114_155925.jsonl",
            stop_on_av_drift=True,
            av_drift_tol=-1.0,
            raise_on_av_drift=False,
        )
        self.assertIsNotNone(stopped["av_drift"])
        self.assertLessEqual(stopped["av_drift"]["turn_idx"], 1)
        self.assertLess(stopped["turns_matched"], stopped["turns_total"])


if __name__ == "__main__":
    unittest.main()
