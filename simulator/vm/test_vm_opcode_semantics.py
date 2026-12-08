# coding: utf-8
"""VM 引擎通用原语与语义单测（合成 ConfigAbility JSON，零角色耦合，不随新增角色膨胀）。"""

import base64
import json
import os
import tempfile
import unittest

from simulator.actions import ActionContext, ActionKind
from simulator.core import TurnSimulator
from simulator.effects import ReduceToughnessEffect
from simulator.entity import Entity
from simulator.events import ActionEndEvent, DamageAppliedEvent, HealAppliedEvent, WeaknessBreakEvent
from simulator.lifecycle import AbilityFrameSpec
from simulator.vm.executor import (
    ExecutionContext,
    IGNORED_MECHANICAL_TASK_STUBS,
    IGNORED_OBFUSCATED_TASK_STUBS,
    TaskExecutor,
)
from simulator.vm.expr import dotnet_hash
from simulator.vm.loader import CompiledCharacterSpec, GameDataLoader, prune_task_list
from simulator.vm.runtime import ConfigAbilityKitAdapter, ConfigAbilityLightConeAdapter, VMRuntime
from simulator.vm.stage_prunable_types import ALL_SAFE_PRUNABLE_TYPES
from simulator.vm.stage_sim_adapter import build_data_driven_stage


def _make_sim_with_vm() -> tuple[TurnSimulator, VMRuntime, Entity, Entity]:
    ally = Entity(
        name="测试角色",
        base_speed=100.0,
        base_atk=1200.0,
        max_hp=5000.0,
        current_hp=3000.0,
        max_energy=100.0,
        energy=20.0,
        base_crit_rate=0.50,
        base_crit_dmg=1.50,
    )
    enemy = Entity(
        name="测试木桩",
        base_speed=90.0,
        base_atk=800.0,
        max_hp=100_000.0,
        current_hp=100_000.0,
        is_enemy=True,
        weaknesses=["Ice", "Quantum"],
    )
    sim = TurnSimulator(entities=[ally, enemy], use_techniques=False, auto_ult=False)
    rt = VMRuntime(sim)
    sim.vm_runtime = rt
    return sim, rt, ally, enemy


class TestVMOpcodeSemantics(unittest.TestCase):
    def test_add_remove_modifier_and_dynamic_value_predicate(self) -> None:
        """验证 AddModifier / RemoveModifier / DynamicValue 读写与 ByCompareDynamicValue 谓词分支。"""
        _, rt, _, _ = _make_sim_with_vm()
        rt.loader._global_mod_by_name["MSynth_TestBuff"] = {
            "BehaviorFlagList": ["TestFlagA"],
            "MaxLayer": 3,
            "Stacking": "Multiple",
        }
        try:
            ctx = ExecutionContext(
                runtime=rt,
                caster_id="测试角色",
                ability_name="TestSynth",
                ability_target_ids=("测试木桩",),
            )

            # 添加 2 层并设置 DynamicValue = 5
            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.AddModifier",
                        "TargetType": {"Alias": "Caster"},
                        "ModifierName": "MSynth_TestBuff",
                        "Count": {"IsDynamic": False, "FixedValue": {"Value": 2}},
                    },
                    {
                        "$type": "RPG.GameCore.DefineDynamicValue",
                        "TargetType": {"Alias": "Caster"},
                        "DynamicKey": "SynthStack",
                        "ResetValue": {"IsDynamic": False, "FixedValue": {"Value": 5}},
                    },
                ],
                ctx,
            )
            self.assertTrue(rt.modifier_engine.has_modifier("测试角色", "MSynth_TestBuff"))
            self.assertTrue(rt.modifier_engine.has_behavior_flag("测试角色", "TestFlagA"))
            self.assertAlmostEqual(
                rt.get_dynamic_value("测试角色", dotnet_hash("SynthStack"), ability_name="TestSynth", local_ctx=ctx),
                5.0,
            )

            # PredicateTaskList: SynthStack >= 5 -> 移除 Modifier
            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.PredicateTaskList",
                        "Predicate": {
                            "$type": "RPG.GameCore.ByCompareDynamicValue",
                            "TargetType": {"Alias": "Caster"},
                            "DynamicKey": "SynthStack",
                            "CompareType": "GreaterEqual",
                            "CompareValue": {"IsDynamic": False, "FixedValue": {"Value": 5}},
                        },
                        "SuccessTaskList": [
                            {
                                "$type": "RPG.GameCore.RemoveModifier",
                                "TargetType": {"Alias": "Caster"},
                                "ModifierName": "MSynth_TestBuff",
                            }
                        ],
                    }
                ],
                ctx,
            )
            self.assertFalse(rt.modifier_engine.has_modifier("测试角色", "MSynth_TestBuff"))
        finally:
            rt.loader._global_mod_by_name.pop("MSynth_TestBuff", None)

    def test_set_control_skill_mapping_remaps_and_clears(self) -> None:
        """验证 RPG.GameCore.SetControlSkillMapping 原生改写与清空控制技能映射。"""
        _, rt, _, _ = _make_sim_with_vm()
        ctx = ExecutionContext(
            runtime=rt,
            caster_id="测试角色",
            ability_name="TestSynth",
            ability_target_ids=("测试角色",),
        )

        rt.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.SetControlSkillMapping",
                    "TargetType": {"Alias": "Caster"},
                    "ControlSkillType": "ControlSkill01",
                    "SkillTriggerKey": "Skill03",
                }
            ],
            ctx,
        )
        self.assertEqual(rt.control_skill_mapping.get(("测试角色", "ControlSkill01")), "Skill03")

        rt.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.SetControlSkillMapping",
                    "TargetType": {"Alias": "Caster"},
                    "ControlSkillType": "ControlSkill01",
                    "SkillTriggerKey": "",
                }
            ],
            ctx,
        )
        self.assertNotIn(("测试角色", "ControlSkill01"), rt.control_skill_mapping)

    def test_modify_sp_heal_and_action_delay_opcodes(self) -> None:
        """验证 ModifySPNew（回能）、HealHP（治疗）与 ModifyActionDelay（拉条/推条）通用原语。"""
        sim, rt, ally, _ = _make_sim_with_vm()
        heals = []
        sim.event_bus.subscribe(HealAppliedEvent, lambda e: heals.append(e))
        ctx = ExecutionContext(
            runtime=rt,
            caster_id="测试角色",
            ability_name="TestSynth",
            ability_target_ids=("测试角色",),
        )

        energy_before = ally.energy
        hp_before = ally.current_hp
        av_before = ally.remaining_av

        rt.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.ModifySPNew",
                    "TargetType": {"Alias": "Caster"},
                    "AddRatio": {"IsDynamic": False, "FixedValue": {"Value": 0}},
                    "AddValue": {"IsDynamic": False, "FixedValue": {"Value": 25}},
                },
                {
                    "$type": "RPG.GameCore.HealHP",
                    "TargetType": {"Alias": "Caster"},
                    "HealPercentage": {"IsDynamic": False, "FixedValue": {"Value": 0.10}},
                    "ModifyValue": {"IsDynamic": False, "FixedValue": {"Value": 200}},
                },
                {
                    "$type": "RPG.GameCore.ModifyActionDelay",
                    "TargetType": {"Alias": "Caster"},
                    "AddNormalizedValue": {"IsDynamic": False, "FixedValue": {"Value": -0.25}},
                },
            ],
            ctx,
        )

        self.assertGreater(ally.energy, energy_before)
        self.assertGreater(ally.current_hp, hp_before)
        self.assertGreater(len(heals), 0)
        self.assertLess(ally.remaining_av, av_before)

    def test_task_dispatch_table_integrity_and_disjointness(self) -> None:
        """校验 TaskExecutor._TASK_DISPATCH 覆盖与忽略注册表互斥，且未知节点保持 strict 报错。"""
        dispatch = TaskExecutor._TASK_DISPATCH
        self.assertGreaterEqual(len(dispatch), 100)
        self.assertTrue(all(callable(fn) for fn in dispatch.values()))

        from simulator.vm.node_classification import (
            MECHANICAL_GAP_TASK_TYPES,
            UNRESOLVED_OBFUSCATED_TASK_TYPES,
        )

        dispatch_keys = set(dispatch.keys())
        gap_keys = set(MECHANICAL_GAP_TASK_TYPES.keys())
        self.assertEqual(dispatch_keys & ALL_SAFE_PRUNABLE_TYPES, set())
        self.assertEqual(dispatch_keys & IGNORED_MECHANICAL_TASK_STUBS, set())
        self.assertEqual(dispatch_keys & IGNORED_OBFUSCATED_TASK_STUBS, set())
        self.assertEqual(dispatch_keys & gap_keys, set())
        self.assertEqual(dispatch_keys & UNRESOLVED_OBFUSCATED_TASK_TYPES, set())
        self.assertEqual(gap_keys & ALL_SAFE_PRUNABLE_TYPES, set())
        self.assertEqual(gap_keys & UNRESOLVED_OBFUSCATED_TASK_TYPES, set())
        self.assertEqual(UNRESOLVED_OBFUSCATED_TASK_TYPES & ALL_SAFE_PRUNABLE_TYPES, set())
        self.assertEqual(IGNORED_MECHANICAL_TASK_STUBS & IGNORED_OBFUSCATED_TASK_STUBS, set())

        _, rt, _, _ = _make_sim_with_vm()
        ctx = ExecutionContext(runtime=rt, caster_id="测试角色", ability_name="TestSynth")
        with self.assertRaises(NotImplementedError):
            rt.execute_tasks([{"$type": "RPG.GameCore.NonExistentTestTask"}], ctx)

    def test_use_technique_triggers_only_entry_ability(self) -> None:
        """验证 ConfigAbilityKitAdapter.use_technique 仅触发 SkillMaze 的 EntryAbility，不抢跑派生 Insert。"""
        sim, rt, _, _ = _make_sim_with_vm()
        rt.loader.ensure_ability_index()
        spec = CompiledCharacterSpec(
            unit_id=999999,
            is_servant=False,
            config={
                "SkillList": [
                    {
                        "Name": "SkillMaze",
                        "SkillType": "Maze",
                        "EntryAbility": "Synth_Maze_Entry",
                    }
                ],
                "SkillAbilityList": [
                    {
                        "Skill": "SkillMaze",
                        "AbilityList": ["Synth_Maze_Entry", "Synth_Maze_Insert"],
                    }
                ],
            },
            abilities={},
            global_modifiers={},
            global_templates={},
            dynamic_floats={},
            skill_levels={},
        )

        class _SynthCharLoader:
            def load_character(self, *_args, **_kwargs) -> CompiledCharacterSpec:
                return spec

        rt.loader._ability_by_name["Synth_Maze_Entry"] = {
            "Name": "Synth_Maze_Entry",
            "OnStart": [
                {
                    "$type": "RPG.GameCore.SetDynamicValue",
                    "DynamicKey": "SynthEntryRan",
                    "Value": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                }
            ],
        }
        rt.loader._ability_by_name["Synth_Maze_Insert"] = {
            "Name": "Synth_Maze_Insert",
            "OnStart": [
                {
                    "$type": "RPG.GameCore.SetDynamicValue",
                    "DynamicKey": "SynthInsertRan",
                    "Value": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                }
            ],
        }
        try:
            adapter = ConfigAbilityKitAdapter(
                owner_id="测试角色",
                avatar_or_servant_id=999999,
                port=sim.port,
                runtime=rt,
                loader=_SynthCharLoader(),  # type: ignore[arg-type]
            )
            adapter.use_technique()
            self.assertAlmostEqual(rt.get_dynamic_value("测试角色", dotnet_hash("SynthEntryRan")), 1.0)
            self.assertAlmostEqual(rt.get_dynamic_value("测试角色", dotnet_hash("SynthInsertRan")), 0.0)
        finally:
            rt.loader._ability_by_name.pop("Synth_Maze_Entry", None)
            rt.loader._ability_by_name.pop("Synth_Maze_Insert", None)

    def test_add_modifier_success_and_fail_task_lists_with_chance(self) -> None:
        """验证 AddModifier 支持 SuccessTaskList / FailTaskList 与含效果命中抵抗的 Chance 循环终止。"""
        ally = Entity(
            name="测试角色",
            base_speed=100.0,
            base_atk=1200.0,
            max_hp=5000.0,
            current_hp=5000.0,
            base_effect_hit_rate=1.2,
        )
        enemy = Entity(
            name="测试木桩",
            base_speed=90.0,
            base_atk=800.0,
            max_hp=100_000.0,
            current_hp=100_000.0,
            is_enemy=True,
            base_effect_res=0.4,
        )
        sim = TurnSimulator(entities=[ally, enemy], use_techniques=False, auto_ult=False)
        rt = VMRuntime(sim)
        sim.vm_runtime = rt
        rt.loader._global_mod_by_name["MSynth_LoopDot"] = {
            "MaxLayer": 10,
            "LayerAddWhenStack": 1,
            "Stacking": "ReplaceByCaster",
        }
        rt.loader._global_mod_by_name["MSynth_StopFlag"] = {}

        def _b64(ops: list[int]) -> str:
            return base64.b64encode(bytes(ops)).decode("ascii")

        chance_hash = dotnet_hash("_current_chance")
        loop_cnt_hash = dotnet_hash("_loop_count")
        raw_tasks = [
            {
                "$type": "RPG.GameCore.SetDynamicValue",
                "DynamicKey": "_can_continue",
                "Value": {"IsDynamic": False, "FixedValue": {"Value": 1}},
            },
            {
                "$type": "RPG.GameCore.SetDynamicValue",
                "DynamicKey": "_loop_count",
                "Value": {"IsDynamic": False, "FixedValue": {"Value": 0}},
            },
            {
                "$type": "RPG.GameCore.SetDynamicValue",
                "DynamicKey": "_current_chance",
                "Value": {"IsDynamic": False, "FixedValue": {"Value": 1.5}},
            },
            {
                "$type": "RPG.GameCore.ConditionLoopExecuteTaskListWithInterval",
                "Predicate": {
                    "$type": "RPG.GameCore.ByCompareDynamicValue",
                    "DynamicKey": "_can_continue",
                    "CompareType": "GreaterEqual",
                    "CompareValue": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                },
                "TaskList": [
                    {
                        "$type": "RPG.GameCore.SetDynamicValue",
                        "DynamicKey": "_loop_count",
                        "Value": {
                            "IsDynamic": True,
                            "PostfixExpr": {
                                "OpCodes": _b64([1, 0, 0, 0, 2, 17]),
                                "FixedValues": [{"Value": 1}],
                                "DynamicHashes": [loop_cnt_hash],
                            },
                        },
                    },
                    {
                        "$type": "RPG.GameCore.SetDynamicValue",
                        "DynamicKey": "_can_continue",
                        "Value": {"IsDynamic": False, "FixedValue": {"Value": 0}},
                    },
                    {
                        "$type": "RPG.GameCore.AddModifier",
                        "TargetType": {"Alias": "AbilityTargetEntity"},
                        "ModifierName": "MSynth_LoopDot",
                        "MaxLayer": {"IsDynamic": False, "FixedValue": {"Value": 10}},
                        "LayerAddWhenStack": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                        "Chance": {
                            "IsDynamic": True,
                            "PostfixExpr": {
                                "OpCodes": _b64([1, 0, 17]),
                                "FixedValues": [],
                                "DynamicHashes": [chance_hash],
                            },
                        },
                        "SuccessTaskList": [
                            {
                                "$type": "RPG.GameCore.SetDynamicValue",
                                "DynamicKey": "_can_continue",
                                "Value": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                            }
                        ],
                        "FailTaskList": [
                            {
                                "$type": "RPG.GameCore.TriggerAnimState",
                                "TargetType": {"Alias": "ParamEntity"},
                                "AnimStateName": "Hit",
                            },
                            {
                                "$type": "RPG.GameCore.AddModifier",
                                "TargetType": {"Alias": "ParamEntity"},
                                "ModifierName": "MSynth_StopFlag",
                            },
                        ],
                    },
                    {
                        "$type": "RPG.GameCore.SetDynamicValue",
                        "DynamicKey": "_current_chance",
                        "Value": {
                            "IsDynamic": True,
                            "PostfixExpr": {
                                "OpCodes": _b64([1, 0, 0, 0, 4, 17]),
                                "FixedValues": [{"Value": 0.5}],
                                "DynamicHashes": [chance_hash],
                            },
                        },
                    },
                ],
            },
        ]
        pruned_tasks = prune_task_list(raw_tasks)
        loop_add_mod = pruned_tasks[3]["TaskList"][2]
        self.assertEqual([t["$type"] for t in loop_add_mod["FailTaskList"]], ["RPG.GameCore.AddModifier"])

        try:
            ctx = ExecutionContext(
                runtime=rt,
                caster_id="测试角色",
                ability_name="TestSynth",
                ability_target_ids=("测试木桩",),
            )
            rt.execute_tasks(pruned_tasks, ctx)

            dot_mods = rt.modifier_engine.get_modifiers("测试木桩", "MSynth_LoopDot")
            self.assertEqual(len(dot_mods), 1)
            self.assertEqual(dot_mods[0].layer, 2)
            self.assertTrue(rt.modifier_engine.has_modifier("测试木桩", "MSynth_StopFlag"))
            self.assertAlmostEqual(rt.get_dynamic_value("测试角色", loop_cnt_hash), 3.0)
        finally:
            rt.loader._global_mod_by_name.pop("MSynth_LoopDot", None)
            rt.loader._global_mod_by_name.pop("MSynth_StopFlag", None)

    def test_common_skill_pool_strict_fail_fast(self) -> None:
        """验证 ConfigCommonSkillPool 缺失目录或缺失技能池在 strict 模式下快速失败。"""
        with tempfile.TemporaryDirectory() as tmpdir:
            loader = GameDataLoader(data_root=tmpdir)
            self.assertIsNone(loader.get_common_skill_pool("MissingPool", strict=False))
            with self.assertRaises(FileNotFoundError):
                loader.get_common_skill_pool("MissingPool", strict=True)

            pool_dir = os.path.join(tmpdir, "Config", "ConfigCommonSkillPool")
            os.makedirs(pool_dir, exist_ok=True)
            with open(os.path.join(pool_dir, "SynthPool.json"), "w", encoding="utf-8") as f:
                json.dump({"PoolList": [{"UniqueName": "ExistingPool", "SkillList": []}]}, f)

            loader2 = GameDataLoader(data_root=tmpdir)
            self.assertIsNotNone(loader2.get_common_skill_pool("ExistingPool", strict=True))
            self.assertIsNone(loader2.get_common_skill_pool("MissingPool", strict=False))
            with self.assertRaises(KeyError):
                loader2.get_common_skill_pool("MissingPool", strict=True)

            sim, rt, _, _ = _make_sim_with_vm()
            rt.loader = loader2
            ctx = ExecutionContext(runtime=rt, caster_id="测试角色", ability_name="TestSynth")
            with self.assertRaises(KeyError):
                rt.execute_tasks(
                    [{"$type": "EOCFKGFAPHJ", "MBDAKKKPKCG": "MissingPool"}],
                    ctx,
                )

    def test_auto_use_ultra_skill_skips_player_avatar_keeps_battle_event(self) -> None:
        """验证无 BindUltraSkillNames 的 AutoUseUltraSkill 不触发可控角色，但保留 BattleEvent 自动施放。"""
        sim, rt, ally, _ = _make_sim_with_vm()
        ally.energy = ally.max_energy

        be_ent = Entity(
            name="BattleEvent_99999",
            base_speed=100.0,
            base_atk=1000.0,
            max_hp=1000.0,
            current_hp=1000.0,
            max_energy=100.0,
            energy=100.0,
        )
        be_ent.is_battle_event = True  # type: ignore[attr-defined]
        sim.add_entity(be_ent, trigger_battle_start=False)

        rt.loader._ability_by_name["Synth_BE_Ultra"] = {
            "Name": "Synth_BE_Ultra",
            "OnStart": [
                {
                    "$type": "RPG.GameCore.SetDynamicValue",
                    "DynamicKey": "_synth_be_fired",
                    "Value": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                }
            ],
        }
        try:
            rt.register_character(
                "BattleEvent_99999",
                CompiledCharacterSpec(
                    unit_id=99999,
                    is_servant=False,
                    config={
                        "SkillList": [
                            {
                                "Name": "Skill03",
                                "SkillType": "Ultra",
                                "EntryAbility": "Synth_BE_Ultra",
                            }
                        ]
                    },
                    abilities={
                        "Synth_BE_Ultra": rt.loader._ability_by_name["Synth_BE_Ultra"],
                    },
                    global_modifiers={},
                    global_templates={},
                    dynamic_floats={},
                    skill_levels={},
                ),
            )

            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.AutoUseUltraSkill",
                        "Target": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
                    }
                ],
                ExecutionContext(runtime=rt, caster_id=ally.name, modifier_owner_id=ally.name, ability_name="TestAvatarPassive"),
            )
            self.assertNotIn(ally.name, rt.auto_use_entity_ultra_skills)

            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.AutoUseUltraSkill",
                        "Target": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllDarkTeam"},
                    }
                ],
                ExecutionContext(runtime=rt, caster_id=be_ent.name, modifier_owner_id=be_ent.name, ability_name="TestBEPassive"),
            )
            self.assertIn(be_ent.name, rt.auto_use_entity_ultra_skills)

            rt.trigger_auto_use_ultra_skills()
            self.assertEqual(ally.energy, ally.max_energy)
            self.assertEqual(be_ent.energy, 0.0)
            self.assertAlmostEqual(rt.get_dynamic_value(be_ent.name, dotnet_hash("_synth_be_fired")), 1.0)
        finally:
            rt.loader._ability_by_name.pop("Synth_BE_Ultra", None)

    def test_by_random_chance_consumes_provider_budget_when_certain(self) -> None:
        """验证 ByRandomChance 在 Chance>=1.0 时仍消耗 random_chance_provider 计数，而不触发 target provider 或 rng_trace。"""
        sim, rt, ally, enemy = _make_sim_with_vm()
        prov_calls: list[tuple[str, str, float]] = []
        target_prov_calls: list[tuple[str, str, str, float]] = []
        trace_calls: list[tuple[Any, ...]] = []
        budget = [2]

        def _prov(caster_id: str, ability_name: str, chance: float) -> bool:
            prov_calls.append((caster_id, ability_name, chance))
            if budget[0] > 0:
                budget[0] -= 1
                return True
            return False

        sim.random_chance_provider = _prov
        sim.random_chance_target_provider = lambda c, t, a, ch: target_prov_calls.append((c, t, a, ch)) or None  # type: ignore[func-returns-value]
        sim.rng_trace_recorder = lambda *args: trace_calls.append(args)

        ctx = ExecutionContext(
            runtime=rt,
            caster_id=ally.name,
            param_entity_id=enemy.name,
            ability_name="TestChanceAbility",
        )
        ex = rt.executor
        self.assertTrue(
            ex.eval_predicate(
                {"$type": "RPG.GameCore.ByRandomChance", "Chance": {"IsDynamic": False, "FixedValue": {"Value": 1.0}}},
                ctx,
            )
        )
        self.assertEqual(len(prov_calls), 1)
        self.assertEqual(budget[0], 1)
        self.assertEqual(target_prov_calls, [])
        self.assertEqual(trace_calls, [])

        self.assertTrue(
            ex.eval_predicate(
                {"$type": "RPG.GameCore.ByRandomChance", "Chance": {"IsDynamic": False, "FixedValue": {"Value": 0.5}}},
                ctx,
            )
        )
        self.assertEqual(budget[0], 0)
        self.assertFalse(
            ex.eval_predicate(
                {"$type": "RPG.GameCore.ByRandomChance", "Chance": {"IsDynamic": False, "FixedValue": {"Value": 0.25}}},
                ctx,
            )
        )
        self.assertEqual(len(trace_calls), 2)

    def test_trigger_clamped_change_and_set_dynamic_by_change_value_modes(self) -> None:
        """验证 TriggerClampedChange=True 在满能量限幅零增量时仍触发 OnChange，并正确写入 ClampedAdd 与 RawDelta。"""
        _, rt, ally, _ = _make_sim_with_vm()
        ally.max_energy = 8.0
        ally.energy = 8.0
        rt.loader._global_mod_by_name["MSynth_ClampedOverflow"] = {
            "OnAbilityPropertyChange": [
                {
                    "Property": "CurrentSpecialSP",
                    "Ranges": [
                        {
                            "Min": {"IsDynamic": False, "FixedValue": {"Value": 0}},
                            "TriggerClampedChange": True,
                            "OnChange": [
                                {
                                    "$type": "RPG.GameCore.SetDynamicValueByChangeValue",
                                    "DynamicKey": "_SynthClampedAdd",
                                    "ContextScope": "ContextModifier",
                                    "ValueType": "ClampedAdd",
                                },
                                {
                                    "$type": "RPG.GameCore.SetDynamicValueByChangeValue",
                                    "DynamicKey": "_SynthRawDelta",
                                    "ContextScope": "ContextModifier",
                                    "ValueType": "RawDelta",
                                },
                                {
                                    "$type": "RPG.GameCore.ModifyProperty",
                                    "TargetType": {"Alias": "ModifierOwnerEntity"},
                                    "Property": "CurExtraSpecialSP",
                                    "ModifyValue": {
                                        "IsDynamic": True,
                                        "PostfixExpr": {
                                            "OpCodes": "AQAR",
                                            "FixedValues": [],
                                            "DynamicHashes": [dotnet_hash("_SynthClampedAdd")],
                                        },
                                    },
                                },
                            ],
                        }
                    ],
                }
            ],
        }
        try:
            ctx = ExecutionContext(runtime=rt, caster_id=ally.name, ability_name="TestClamped")
            mod = rt.modifier_engine.add_modifier(
                owner_id=ally.name,
                caster_id=ally.name,
                mod_name="MSynth_ClampedOverflow",
                ability_name="TestClamped",
            )
            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.ModifySpecialSP",
                        "TargetType": {"Alias": "Caster"},
                        "FixedAddValue": {"IsDynamic": False, "FixedValue": {"Value": 3}},
                    }
                ],
                ctx,
            )
            assert mod is not None
            self.assertEqual(ally.energy, 8.0)
            self.assertAlmostEqual(ally.extra_special_sp, 3.0)
            self.assertAlmostEqual(mod.dynamic_values[dotnet_hash("_SynthClampedAdd")], 3.0)
            self.assertAlmostEqual(mod.dynamic_values[dotnet_hash("_SynthRawDelta")], 3.0)
        finally:
            rt.loader._global_mod_by_name.pop("MSynth_ClampedOverflow", None)

    def test_deferred_action_end_preserves_skill_name_for_by_current_skill_name(self) -> None:
        """验证延迟到 ActionEndEvent 派发 OnAfterSkillUse 时仍保留 skill_name 供 ByCurrentSkillName 匹配。"""
        sim, rt, ally, enemy = _make_sim_with_vm()
        rt.loader._global_mod_by_name["MSynth_OnAfterUltra"] = {
            "_CallbackList": [
                {
                    "Event": "OnAfterSkillUse",
                    "CallbackConfig": [
                        {
                            "$type": "RPG.GameCore.PredicateTaskList",
                            "Predicate": {
                                "$type": "RPG.GameCore.ByCurrentSkillName",
                                "SkillName": "Skill03",
                            },
                            "SuccessTaskList": [
                                {
                                    "$type": "RPG.GameCore.SetDynamicValue",
                                    "TargetType": {"Alias": "ModifierOwnerEntity"},
                                    "DynamicKey": "_synth_ultra_after_fired",
                                    "Value": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                                }
                            ],
                        }
                    ],
                }
            ],
        }
        try:
            rt.register_character(
                ally.name,
                CompiledCharacterSpec(
                    unit_id=99998,
                    is_servant=False,
                    config={"SkillList": []},
                    abilities={},
                    global_modifiers={"MSynth_OnAfterUltra": rt.loader._global_mod_by_name["MSynth_OnAfterUltra"]},
                    global_templates={},
                    dynamic_floats={},
                    skill_levels={},
                ),
            )
            rt.modifier_engine.add_modifier(
                owner_id=ally.name,
                caster_id=ally.name,
                mod_name="MSynth_OnAfterUltra",
                ability_name="MSynth_OnAfterUltra",
            )
            sim._action_seq = 77
            rt.lifecycle.run_ability_frame(
                AbilityFrameSpec(
                    caster_id=ally.name,
                    ability_name="",
                    target_ids=(enemy.name,),
                    skill_target_ids=(enemy.name,),
                    skill_type="Ultra",
                    attack_type="Ultra",
                    skill_name="Skill03",
                    emit_before_skill=True,
                    emit_listen_before_skill=True,
                    pass_skill_targets_to_before_hooks=True,
                )
            )
            self.assertEqual(getattr(rt, "_current_skill_name", ""), "")
            self.assertAlmostEqual(rt.get_dynamic_value(ally.name, dotnet_hash("_synth_ultra_after_fired")), 0.0)

            rt.on_action_end(
                ActionEndEvent(
                    av=0.0,
                    cycle=0,
                    actor_id=ally.name,
                    actor_name=ally.name,
                    action_type="Ultra",
                    action_kind=None,
                    skill_config_id=0,
                    action_id=77,
                )
            )
            self.assertEqual(getattr(rt, "_current_skill_name", ""), "")
            self.assertAlmostEqual(rt.get_dynamic_value(ally.name, dotnet_hash("_synth_ultra_after_fired")), 1.0)
        finally:
            rt.loader._global_mod_by_name.pop("MSynth_OnAfterUltra", None)

    def test_by_is_team_location_index_type_odd_and_even_pools(self) -> None:
        """Official Left/Right/Medium/Min/Max semantics across pool sizes 1..5."""
        expected = {
            1: [(True, True, False)],
            2: [(True, False, False), (False, True, False)],
            3: [(True, False, False), (True, True, True), (False, True, False)],
            4: [(True, False, False), (True, False, True), (False, True, True), (False, True, False)],
            5: [
                (True, False, False),
                (True, False, True),
                (True, True, True),
                (False, True, True),
                (False, True, False),
            ],
        }
        for n, rows in expected.items():
            ally = Entity(name="AllyA", base_speed=100.0, base_atk=1000.0, max_hp=5000.0, current_hp=5000.0, is_enemy=False)
            enemies = [
                Entity(name=f"Enemy{i}", base_speed=90.0, base_atk=800.0, max_hp=10000.0, current_hp=10000.0, is_enemy=True)
                for i in range(n)
            ]
            sim = TurnSimulator([ally, *enemies])
            rt = VMRuntime(sim)
            for idx, ent in enumerate(enemies):
                ctx = ExecutionContext(runtime=rt, caster_id=ent.name)
                got = tuple(
                    rt.executor.eval_predicate(
                        {
                            "$type": "RPG.GameCore.ByIsTeamLocationIndexType",
                            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
                            "TeamType": "TeamDark",
                            "Type": loc_type,
                        },
                        ctx,
                    )
                    for loc_type in ("Left", "Right", "Medium")
                )
                self.assertEqual(got, rows[idx], f"n={n} idx={idx} got={got} expected={rows[idx]}")

    def test_on_after_attack_order_ascending_with_nondamage_ability2_last(self) -> None:
        """验证 OnAfterAttack 按 Priority 升序执行，非直伤 Ability2* 延后至 Priority=100 后，含直伤 Ability2* 保留于同优先级队列。"""
        _, rt, ally, enemy = _make_sim_with_vm()

        def _seq_mod(flag_key: str, expected_idx: int, *, prio: int = 0, with_atk_dmg: bool = False) -> dict:
            tasks = [
                {
                    "$type": "RPG.GameCore.PredicateTaskList",
                    "Predicate": {
                        "$type": "RPG.GameCore.ByCompareDynamicValue",
                        "TargetType": {"Alias": "ModifierOwnerEntity"},
                        "DynamicKey": "_after_seq",
                        "CompareType": "Equal",
                        "CompareValue": {"IsDynamic": False, "FixedValue": {"Value": expected_idx}},
                    },
                    "SuccessTaskList": [
                        {
                            "$type": "RPG.GameCore.SetDynamicValue",
                            "TargetType": {"Alias": "ModifierOwnerEntity"},
                            "DynamicKey": flag_key,
                            "Value": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                        }
                    ],
                },
                {
                    "$type": "RPG.GameCore.SetDynamicValueByAddValue",
                    "TargetType": {"Alias": "ModifierOwnerEntity"},
                    "Key": {"Value": "_after_seq"},
                    "AddValue": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                },
            ]
            if with_atk_dmg:
                tasks.insert(
                    0,
                    {
                        "$type": "RPG.GameCore.PredicateTaskList",
                        "Predicate": {
                            "$type": "RPG.GameCore.ByCompareDynamicValue",
                            "TargetType": {"Alias": "ModifierOwnerEntity"},
                            "DynamicKey": "_never_flag",
                            "CompareType": "Equal",
                            "CompareValue": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                        },
                        "SuccessTaskList": [
                            {
                                "$type": "RPG.GameCore.DamageByAttackProperty",
                                "TargetType": {"Alias": "ParamEntity"},
                                "AttackProperty": {
                                    "$type": "RPG.GameCore.AttackData",
                                    "DamagePercentage": {"IsDynamic": False, "FixedValue": {"Value": 0.1}},
                                },
                            }
                        ],
                    },
                )
            return {"_CallbackList": [{"Event": "OnAfterAttack", "Priority": prio, "CallbackConfig": tasks}]}

        mods = {
            "MSynth_AfterP100": _seq_mod("_ok_p100", 3, prio=100),
            "MSynth_DebuffEquip": _seq_mod("_ok_debuff_eq", 4, prio=0),
            "MSynth_NormP0": _seq_mod("_ok_norm_p0", 0, prio=0),
            "MSynth_AtkEquip": _seq_mod("_ok_atk_eq", 1, prio=0, with_atk_dmg=True),
            "MSynth_LaterP0": _seq_mod("_ok_later_p0", 2, prio=0),
        }
        rt.loader._global_mod_by_name.update(mods)
        try:
            rt.modifier_engine.add_modifier(owner_id=ally.name, caster_id=ally.name, mod_name="MSynth_AfterP100", ability_name="Synth_SuperBreak")
            rt.modifier_engine.add_modifier(owner_id=ally.name, caster_id=ally.name, mod_name="MSynth_DebuffEquip", ability_name="Ability23043")
            rt.modifier_engine.add_modifier(owner_id=ally.name, caster_id=ally.name, mod_name="MSynth_NormP0", ability_name="Avatar_Synth_SkillTree03")
            rt.modifier_engine.add_modifier(owner_id=ally.name, caster_id=ally.name, mod_name="MSynth_AtkEquip", ability_name="Ability23042")
            rt.modifier_engine.add_modifier(owner_id=ally.name, caster_id=ally.name, mod_name="MSynth_LaterP0", ability_name="Monster_Synth_Cleanup")

            rt.modifier_engine.dispatch_event("OnAfterAttack", owner_id=ally.name, param_entity_id=enemy.name)

            self.assertAlmostEqual(rt.get_dynamic_value(ally.name, dotnet_hash("_after_seq")), 5.0)
            for flag in ("_ok_norm_p0", "_ok_atk_eq", "_ok_later_p0", "_ok_p100", "_ok_debuff_eq"):
                self.assertAlmostEqual(rt.get_dynamic_value(ally.name, dotnet_hash(flag)), 1.0, msg=flag)
        finally:
            for mname in mods:
                rt.loader._global_mod_by_name.pop(mname, None)

    def test_summon_servant_initial_and_resummon_zero_max_energy(self) -> None:
        """验证 summon_servant 新生成及再召唤忆灵时 max_energy 与 energy 均归零。"""
        _, rt, ally, _ = _make_sim_with_vm()
        sv_spec = CompiledCharacterSpec(
            unit_id=999001,
            is_servant=True,
            config={"SkillList": [], "AbilityList": []},
            abilities={},
            global_modifiers={},
            global_templates={},
            dynamic_floats={},
            skill_levels={},
        )
        orig_inh = rt.loader.get_servant_base_inheritance
        orig_load = rt.loader.load_servant
        rt.loader.get_servant_base_inheritance = (  # type: ignore[method-assign]
            lambda servant_id, eidolon=0: {"hp_base": 0.0, "hp_inherit": 0.5, "speed_base": 100.0, "speed_inherit": 0.0}
        )
        rt.loader.load_servant = (  # type: ignore[method-assign]
            lambda servant_id, owner_avatar_id=None, eidolon=0, trained_levels=None: sv_spec
        )
        try:
            sv = rt.summon_servant(ally.name, 999001)
            assert sv is not None
            self.assertEqual(sv.max_energy, 0.0)
            self.assertEqual(sv.energy, 0.0)

            sv.max_energy = 120.0
            sv.energy = 50.0
            sv2 = rt.summon_servant(ally.name, 999001)
            assert sv2 is sv
            self.assertEqual(sv2.max_energy, 0.0)
            self.assertEqual(sv2.energy, 0.0)
        finally:
            rt.loader.get_servant_base_inheritance = orig_inh  # type: ignore[method-assign]
            rt.loader.load_servant = orig_load  # type: ignore[method-assign]

    def test_reduce_toughness_overkill_white_bar_vs_dead_red_stance(self) -> None:
        """验证同次超杀时白韧仍可结算首破，但已阵亡目标不触发红韧再破。"""
        sim, _, ally, enemy = _make_sim_with_vm()
        brk_events: list[WeaknessBreakEvent] = []
        sim.event_bus.subscribe(WeaknessBreakEvent, lambda e: brk_events.append(e))

        enemy.max_toughness = 30.0
        enemy.current_toughness = 30.0
        enemy.current_hp = 0.0
        enemy.is_broken = False
        sim.resolver.enqueue(ReduceToughnessEffect(attacker=ally, target=enemy, amount=30.0, element="Ice"))
        sim.resolver.resolve_all()
        self.assertTrue(enemy.is_broken)
        self.assertEqual(enemy.current_toughness, 0.0)
        self.assertEqual(len(brk_events), 1)

        dead_red = Entity(
            name="已倒下红韧桩",
            base_speed=90.0,
            base_atk=800.0,
            max_hp=100_000.0,
            current_hp=0.0,
            is_enemy=True,
            weaknesses=["Ice"],
            max_toughness=30.0,
            current_toughness=0.0,
            is_broken=True,
            red_stance_active=True,
            max_red_stance=30.0,
            current_red_stance=30.0,
            base_red_stance_count=1,
            red_stance_count=1,
        )
        sim.add_entity(dead_red, trigger_battle_start=False)
        sim.resolver.enqueue(ReduceToughnessEffect(attacker=ally, target=dead_red, amount=30.0, element="Ice"))
        sim.resolver.resolve_all()
        self.assertEqual(dead_red.current_red_stance, 30.0)
        self.assertEqual(len(brk_events), 1)

    def test_modify_action_delay_preserves_full_aa_order_and_sorts_partial_aa(self) -> None:
        """验证群体部分拉条按先前 AV 升序入队，而 100% 满拉条保持目标结算顺序（不被 prev_av 重排）。"""
        a1 = Entity(name="先发角色", base_speed=100.0, base_atk=1000.0, max_hp=5000.0, current_hp=5000.0, distance_remaining=500.0)
        a2 = Entity(name="后发角色", base_speed=200.0, base_atk=1000.0, max_hp=5000.0, current_hp=5000.0, distance_remaining=4000.0)
        enemy = Entity(name="木桩", base_speed=10.0, base_atk=500.0, max_hp=50000.0, current_hp=50000.0, is_enemy=True)
        sim = TurnSimulator(entities=[a1, a2, enemy], use_techniques=False, auto_ult=False)
        rt = VMRuntime(sim)
        sim.vm_runtime = rt
        ctx = ExecutionContext(runtime=rt, caster_id=a1.name, ability_name="TestAA")

        rt.execute_tasks(
            [{"$type": "RPG.GameCore.ModifyActionDelay", "TargetType": {"Alias": "AllLightTeam"}, "AddNormalizedValue": {"IsDynamic": False, "FixedValue": {"Value": -0.5}}}],
            ctx,
        )
        self.assertEqual(sim._ready_queue, [a1.name, a2.name])

        sim._ready_queue.clear()
        sim._natural_due_names.clear()
        a1.distance_remaining = 500.0
        a2.distance_remaining = 4000.0
        rt.execute_tasks(
            [{"$type": "RPG.GameCore.ModifyActionDelay", "TargetType": {"Alias": "AllLightTeam"}, "AddNormalizedValue": {"IsDynamic": False, "FixedValue": {"Value": -1.0}}}],
            ctx,
        )
        self.assertEqual(sim._ready_queue, [a2.name, a1.name])

    def test_build_data_driven_stage_enter_battle_uses_matching_element_caster(self) -> None:
        """验证首站位属性与 entry_element 不一致时，EnterBattle_<Elem> 挂载到对应属性队友并正确进场削韧。"""

        class _DummyVMKit:
            def _ensure_registered(self, trigger_passives: bool = False) -> None:
                return None

            def on_battle_start(self) -> None:
                return None

            def on_event(self, _evt: object) -> None:
                return None

        ally_ice = Entity(name="IceAlly", base_speed=120.0, base_atk=1000.0, max_hp=5000.0, current_hp=5000.0, element="Ice", kit=_DummyVMKit())
        ally_quantum = Entity(name="QuantumAlly", base_speed=100.0, base_atk=1000.0, max_hp=5000.0, current_hp=5000.0, element="Quantum", kit=_DummyVMKit())
        sim, _director = build_data_driven_stage(
            30325041,
            [ally_ice, ally_quantum],
            technique_users=[],
            auto_ult=False,
            entry_element="Quantum",
            entry_toughness=30.0,
        )
        q_enemies = [e for e in sim.entities if getattr(e, "is_enemy", False) and "Quantum" in getattr(e, "weaknesses", ())]
        self.assertGreater(len(q_enemies), 0)
        for qe in q_enemies:
            self.assertAlmostEqual(qe.current_toughness, qe.max_toughness - 30.0, msg=qe.name)

    def test_hold_turn_skill_skips_target_provider_consumption(self) -> None:
        """验证 FakeSkillConfig 连续蓄力槽位不会提前消费 target_provider 游标，保留给后续伤害普攻。"""
        ally = Entity(
            name="蓄力角色",
            avatar_id=999002,
            base_speed=100.0,
            base_atk=1200.0,
            max_hp=5000.0,
            current_hp=5000.0,
            max_energy=100.0,
            energy=50.0,
        )
        enemy_a = Entity(name="敌方A", base_speed=90.0, base_atk=800.0, max_hp=10_000.0, current_hp=10_000.0, is_enemy=True)
        enemy_b = Entity(name="敌方B", base_speed=90.0, base_atk=800.0, max_hp=10_000.0, current_hp=10_000.0, is_enemy=True)
        sim = TurnSimulator(entities=[ally, enemy_a, enemy_b], use_techniques=False, auto_ult=False)
        rt = VMRuntime(sim)
        sim.vm_runtime = rt

        char_spec = CompiledCharacterSpec(
            unit_id=999002,
            is_servant=False,
            config={
                "SkillList": [
                    {
                        "Name": "Skill01",
                        "TargetInfo": {"TargetType": "EnemySelect", "SubTargetType": "TargetAdjoinEntity"},
                        "EntryAbility": "Synth_Basic",
                    },
                    {
                        "Name": "Skill02",
                        "TargetInfo": {"TargetType": "EnemySelect", "SubTargetType": "TargetAdjoinEntity"},
                        "EntryAbility": "Synth_Hold",
                        "FakeSkillConfig": {"PendingUltraSkill": True},
                    },
                ],
                "AbilityList": [],
                "SkillAbilityList": [
                    {"Skill": "Skill01", "AbilityList": ["Synth_Basic"]},
                    {"Skill": "Skill02", "AbilityList": ["Synth_Hold"]},
                ],
            },
            abilities={
                "Synth_Basic": {
                    "Name": "Synth_Basic",
                    "TargetInfo": {"TargetType": "SkillTargetEntityList"},
                    "OnStart": [],
                },
                "Synth_Hold": {
                    "Name": "Synth_Hold",
                    "TargetInfo": {"TargetType": "SkillTargetEntityList"},
                    "OnStart": [],
                },
            },
            global_modifiers={},
            global_templates={},
            dynamic_floats={},
            skill_levels={},
        )
        orig_load = rt.loader.load_character
        orig_avatar_cfg = rt.loader.get_avatar_config
        rt.loader.load_character = (  # type: ignore[method-assign]
            lambda avatar_id, eidolon=0, trained_levels=None, enhanced=False: char_spec
        )
        rt.loader.get_avatar_config = (  # type: ignore[method-assign]
            lambda avatar_id, enhanced=False: {"SkillList": []}
        )
        try:
            kit = ConfigAbilityKitAdapter(ally.name, 999002, port=sim.port, runtime=rt, loader=rt.loader)
            ally.kit = kit

            provider_queue = [enemy_b]
            provider_calls: list[str] = []

            def _tp(_attacker: object, candidates: list[Entity], _hit_idx: int) -> Entity | None:
                picked = provider_queue.pop(0) if provider_queue else candidates[0]
                provider_calls.append(picked.name)
                return picked

            sim.target_provider = _tp  # type: ignore[attr-defined]
            recorded_skill_targets: list[tuple[str, ...]] = []
            orig_run_frame = rt.lifecycle.run_ability_frame

            def _capture_run_frame(frame_spec: object) -> object:
                recorded_skill_targets.append(tuple(getattr(frame_spec, "skill_target_ids", ())))
                return orig_run_frame(frame_spec)  # type: ignore[arg-type]

            rt.lifecycle.run_ability_frame = _capture_run_frame  # type: ignore[method-assign]
            try:
                kit.execute(ActionContext(action_id=1, actor_id=ally.name, kind=ActionKind.SKILL, target_ids=()))
                self.assertEqual(provider_calls, [])
                self.assertEqual(len(provider_queue), 1)
                self.assertEqual(recorded_skill_targets[-1], (enemy_a.name,))

                kit.execute(ActionContext(action_id=2, actor_id=ally.name, kind=ActionKind.BASIC, target_ids=()))
                self.assertEqual(provider_calls, [enemy_b.name])
                self.assertEqual(provider_queue, [])
                self.assertEqual(recorded_skill_targets[-1], (enemy_b.name,))
            finally:
                rt.lifecycle.run_ability_frame = orig_run_frame  # type: ignore[method-assign]
        finally:
            rt.loader.load_character = orig_load  # type: ignore[method-assign]
            rt.loader.get_avatar_config = orig_avatar_cfg  # type: ignore[method-assign]


    def test_relic_and_lc_predicates_and_tasks(self) -> None:
        """验证遗器与五星光锥补齐的 8 个节点语义（SetResilience/TargetFetchActualOwner 与 6 个 Predicate）。"""
        from simulator.vm.audit_vm_coverage import STRUCTURAL_DATA_TYPES

        ally_a = Entity(
            name="星穹队友A",
            avatar_id=1003,
            base_speed=100.0,
            base_atk=1200.0,
            max_hp=5000.0,
            current_hp=5000.0,
            base_crit_rate=1.0,
            base_crit_dmg=1.5,
        )
        ally_b = Entity(
            name="非列车队友B",
            avatar_id=1212,
            base_speed=100.0,
            base_atk=1200.0,
            max_hp=5000.0,
            current_hp=5000.0,
            base_crit_rate=0.0,
            base_crit_dmg=1.5,
        )
        enemy_a = Entity(
            name="敌方木桩A",
            base_speed=90.0,
            base_atk=800.0,
            max_hp=100_000.0,
            current_hp=100_000.0,
            is_enemy=True,
        )
        enemy_b = Entity(
            name="敌方木桩B",
            base_speed=90.0,
            base_atk=800.0,
            max_hp=100_000.0,
            current_hp=100_000.0,
            is_enemy=True,
        )
        sim = TurnSimulator(entities=[ally_a, ally_b, enemy_a, enemy_b], use_techniques=False, auto_ult=False)
        rt = VMRuntime(sim)
        sim.vm_runtime = rt
        ex = rt.executor

        # 1. TargetFetchActualOwner 已纳入 STRUCTURAL_DATA_TYPES 且 TargetSequence 解析正常
        self.assertIn("RPG.GameCore.TargetFetchActualOwner", STRUCTURAL_DATA_TYPES)
        ctx_base = ExecutionContext(
            runtime=rt,
            caster_id=ally_a.name,
            modifier_owner_id=ally_a.name,
            param_entity_id=ally_b.name,
            ability_name="TestStep1",
        )
        resolved = ex._resolve_targets(
            {
                "$type": "RPG.GameCore.TargetSequence",
                "Sequence": [
                    {"$type": "RPG.GameCore.TargetAlias", "Alias": "ParamEntity"},
                    {"$type": "RPG.GameCore.TargetFetchActualOwner"},
                ],
            },
            ctx_base,
        )
        self.assertEqual(resolved, [ally_b.name])

        # 2. SetResilience 在 strict 模式下正常注册并无副作用通过
        rt.execute_tasks(
            [
                {"$type": "RPG.GameCore.SetResilience"},
                {"$type": "RPG.GameCore.SetResilience", "DoReset": True},
            ],
            ctx_base,
        )

        # 3. ByStatusCount & ByCompareCurrentModifierStatusType
        rt.loader._global_mod_by_name["MSynth_TestDebuff1"] = {"StatusType": "Debuff"}
        rt.loader._global_mod_by_name["MSynth_TestDebuff2"] = {"StatusType": "Debuff"}
        rt.loader._global_mod_by_name["MSynth_TestBuff1"] = {"StatusType": "Buff"}
        rt.loader._global_mod_by_name["MSynth_CritListener"] = {
            "_CallbackList": [
                {
                    "Event": "OnAfterHit",
                    "CallbackConfig": [
                        {
                            "$type": "RPG.GameCore.PredicateTaskList",
                            "Predicate": {"$type": "RPG.GameCore.ByIsDamageCritical"},
                            "SuccessTaskList": [
                                {
                                    "$type": "RPG.GameCore.SetDynamicValueByAddValue",
                                    "TargetType": {"Alias": "ModifierOwnerEntity"},
                                    "Key": {"Value": "_synth_crit_hits"},
                                    "AddValue": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                                }
                            ],
                        }
                    ],
                }
            ]
        }
        try:
            m_deb1 = rt.modifier_engine.add_modifier(
                owner_id=enemy_a.name, caster_id=ally_a.name, mod_name="MSynth_TestDebuff1", ability_name="TestStep1"
            )
            rt.modifier_engine.add_modifier(
                owner_id=enemy_a.name, caster_id=ally_b.name, mod_name="MSynth_TestDebuff2", ability_name="TestStep1"
            )
            m_buf1 = rt.modifier_engine.add_modifier(
                owner_id=enemy_a.name, caster_id=ally_a.name, mod_name="MSynth_TestBuff1", ability_name="TestStep1"
            )
            ctx_enemy = ctx_base.clone(param_entity_id=enemy_a.name)
            self.assertTrue(
                ex.eval_predicate(
                    {
                        "$type": "RPG.GameCore.ByStatusCount",
                        "TargetType": {"Alias": "ParamEntity"},
                        "StatusType": "Debuff",
                        "CompareType": "GreaterEqual",
                        "CompareValue": {"IsDynamic": False, "FixedValue": {"Value": 2}},
                    },
                    ctx_enemy,
                )
            )
            self.assertFalse(
                ex.eval_predicate(
                    {
                        "$type": "RPG.GameCore.ByStatusCount",
                        "TargetType": {"Alias": "ParamEntity"},
                        "StatusType": "Debuff",
                        "CasterFilter": {"Alias": "Caster"},
                        "CompareType": "GreaterEqual",
                        "CompareValue": {"IsDynamic": False, "FixedValue": {"Value": 2}},
                    },
                    ctx_enemy,
                )
            )
            self.assertTrue(
                ex.eval_predicate(
                    {
                        "$type": "RPG.GameCore.ByStatusCount",
                        "TargetType": {"Alias": "ParamEntity"},
                        "StatusType": "Buff",
                        "CompareType": "Equal",
                        "CompareValue": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                    },
                    ctx_enemy,
                )
            )

            self.assertTrue(
                ex.eval_predicate(
                    {"$type": "RPG.GameCore.ByCompareCurrentModifierStatusType", "TargetStatusType": "Debuff"},
                    ctx_base.clone(callback_status_type="Debuff"),
                )
            )
            self.assertFalse(
                ex.eval_predicate(
                    {"$type": "RPG.GameCore.ByCompareCurrentModifierStatusType", "TargetStatusType": "Buff"},
                    ctx_base.clone(callback_status_type="Debuff"),
                )
            )
            self.assertTrue(
                ex.eval_predicate(
                    {"$type": "RPG.GameCore.ByCompareCurrentModifierStatusType", "TargetStatusType": "Debuff"},
                    ctx_base.clone(modifier_instance=m_deb1),
                )
            )

            # 4. ByIsDamageCritical（端到端 DamageByAttackProperty -> OnAfterHit）
            rt.modifier_engine.add_modifier(
                owner_id=ally_a.name, caster_id=ally_a.name, mod_name="MSynth_CritListener", ability_name="TestStep1"
            )
            rt.modifier_engine.add_modifier(
                owner_id=ally_b.name, caster_id=ally_b.name, mod_name="MSynth_CritListener", ability_name="TestStep1"
            )
            atk_task = {
                "$type": "RPG.GameCore.DamageByAttackProperty",
                "TargetType": {"Alias": "ParamEntity"},
                "AttackProperty": {
                    "$type": "RPG.GameCore.AttackData",
                    "DamageType": {"DamageType": "Fire"},
                    "DamagePercentage": {"IsDynamic": False, "FixedValue": {"Value": 1.0}},
                    "AttackType": "Normal",
                },
            }
            rt.execute_tasks([atk_task], ExecutionContext(runtime=rt, caster_id=ally_a.name, param_entity_id=enemy_a.name, ability_name="TestCrit"))
            rt.execute_tasks([atk_task], ExecutionContext(runtime=rt, caster_id=ally_b.name, param_entity_id=enemy_a.name, ability_name="TestNoCrit"))
            self.assertAlmostEqual(rt.get_dynamic_value(ally_a.name, dotnet_hash("_synth_crit_hits")), 1.0)
            self.assertAlmostEqual(rt.get_dynamic_value(ally_b.name, dotnet_hash("_synth_crit_hits")), 0.0)

            # 5. ByIsTeammate
            pred_tm = {"$type": "RPG.GameCore.ByIsTeammate", "TargetType": {"Alias": "ParamEntity"}}
            self.assertTrue(ex.eval_predicate(pred_tm, ctx_base.clone(param_entity_id=ally_b.name)))
            self.assertTrue(ex.eval_predicate(pred_tm, ctx_base.clone(param_entity_id=ally_a.name)))
            self.assertFalse(ex.eval_predicate(pred_tm, ctx_base.clone(param_entity_id=enemy_a.name)))
            self.assertTrue(
                ex.eval_predicate(
                    pred_tm,
                    ExecutionContext(runtime=rt, caster_id=enemy_a.name, modifier_owner_id=enemy_a.name, param_entity_id=enemy_b.name),
                )
            )

            # 6. ByCheckModifierCallBackIsSelf
            pred_self = {"$type": "RPG.GameCore.ByCheckModifierCallBackIsSelf"}
            self.assertTrue(ex.eval_predicate(pred_self, ctx_base.clone(modifier_instance=m_deb1, callback_modifier_instance=m_deb1)))
            self.assertFalse(ex.eval_predicate(pred_self, ctx_base.clone(modifier_instance=m_deb1, callback_modifier_instance=m_buf1)))
            self.assertTrue(ex.eval_predicate(pred_self, ctx_base.clone(param_entity_id=ally_a.name)))
            self.assertFalse(ex.eval_predicate(pred_self, ctx_base.clone(param_entity_id=ally_b.name)))

            # 7. ByIsInCharacterIDGroup（数据驱动加载 GameCoreConstValue.json）
            self.assertTrue(
                ex.eval_predicate(
                    {
                        "$type": "RPG.GameCore.ByIsInCharacterIDGroup",
                        "TargetType": {"Alias": "Caster"},
                        "Group": "AstralExpress",
                    },
                    ctx_base,
                )
            )
            self.assertFalse(
                ex.eval_predicate(
                    {
                        "$type": "RPG.GameCore.ByIsInCharacterIDGroup",
                        "TargetType": {"Alias": "ParamEntity"},
                        "Group": "AstralExpress",
                    },
                    ctx_base,
                )
            )
            self.assertFalse(
                ex.eval_predicate(
                    {
                        "$type": "RPG.GameCore.ByIsInCharacterIDGroup",
                        "TargetType": {"Alias": "Caster"},
                        "Group": "NonExistentGroup",
                    },
                    ctx_base,
                )
            )
        finally:
            for k in ("MSynth_TestDebuff1", "MSynth_TestDebuff2", "MSynth_TestBuff1", "MSynth_CritListener"):
                rt.loader._global_mod_by_name.pop(k, None)


    def test_five_star_avatar_remaining_predicates(self) -> None:
        """验证 5StarAvatar 补齐的 16 个 Predicate 语义（战技点、血量共享、波次、再动、拉条锁定等）。"""
        sim, rt, ally, enemy = _make_sim_with_vm()
        ex = rt.executor
        ctx = ExecutionContext(
            runtime=rt,
            caster_id=ally.name,
            modifier_owner_id=ally.name,
            param_entity_id=enemy.name,
            ability_target_ids=(enemy.name,),
            ability_name="TestStep2",
            current_skill_type="BPSkill",
        )

        # 1. ByCompareBP
        sim.sp.current_sp = 4
        self.assertTrue(
            ex.eval_predicate(
                {
                    "$type": "RPG.GameCore.ByCompareBP",
                    "CompareType": "GreaterEqual",
                    "CompareValue": {"IsDynamic": False, "FixedValue": {"Value": 4}},
                },
                ctx,
            )
        )
        self.assertFalse(
            ex.eval_predicate(
                {
                    "$type": "RPG.GameCore.ByCompareBP",
                    "CompareType": "Greater",
                    "CompareValue": {"IsDynamic": False, "FixedValue": {"Value": 4}},
                },
                ctx,
            )
        )

        # 2. ByIsSubTargetOfHpSharedGroup
        rt.hp_shared_groups[enemy.name] = ally.name
        self.assertTrue(
            ex.eval_predicate(
                {"$type": "RPG.GameCore.ByIsSubTargetOfHpSharedGroup", "TargetType": {"Alias": "ParamEntity"}},
                ctx,
            )
        )
        self.assertFalse(
            ex.eval_predicate(
                {"$type": "RPG.GameCore.ByIsSubTargetOfHpSharedGroup", "TargetType": {"Alias": "Caster"}},
                ctx,
            )
        )

        # 3. ByIsStageFirstWave
        sim.current_wave = 1
        self.assertTrue(ex.eval_predicate({"$type": "RPG.GameCore.ByIsStageFirstWave"}, ctx))
        sim.current_wave = 2
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByIsStageFirstWave"}, ctx))

        # 4. ByTurnOwnerHasPendingOneMore
        sim._current_turn_entity = ally
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByTurnOwnerHasPendingOneMore"}, ctx))
        rt._pending_use_skill_one_more[ally.name] = ["ControlSkill01"]
        self.assertTrue(ex.eval_predicate({"$type": "RPG.GameCore.ByTurnOwnerHasPendingOneMore"}, ctx))
        rt._pending_use_skill_one_more.pop(ally.name, None)

        # 5. ByIsForbidChangeOthersActionDelay
        pred_forbid = {
            "$type": "RPG.GameCore.ByIsForbidChangeOthersActionDelay",
            "TargetType": {"Alias": "Caster"},
            "ActionDelayTargetType": {"Alias": "AbilityTargetEntity"},
            "ChangeType": "Bit_Decrease",
        }
        self.assertFalse(ex.eval_predicate(pred_forbid, ctx))
        enemy._action_delay_locked = True
        enemy._action_delay_lock_whitelist = set()
        self.assertTrue(ex.eval_predicate(pred_forbid, ctx))
        enemy._action_delay_lock_whitelist = {ally.name}
        self.assertFalse(ex.eval_predicate(pred_forbid, ctx))

        # 6. ByIsCurrentSkillActive
        self.assertTrue(
            ex.eval_predicate({"$type": "RPG.GameCore.ByIsCurrentSkillActive", "TargetType": {"Alias": "Caster"}}, ctx)
        )
        self.assertFalse(
            ex.eval_predicate(
                {"$type": "RPG.GameCore.ByIsCurrentSkillActive", "TargetType": {"Alias": "Caster"}},
                ctx.clone(current_skill_type="Insert"),
            )
        )

        # 7. ByCurrentSkillTargetType & ByCompareTargetCountClientOnly
        self.assertFalse(
            ex.eval_predicate({"$type": "RPG.GameCore.ByCurrentSkillTargetType", "IsDynamic": "True"}, ctx)
        )
        self.assertTrue(
            ex.eval_predicate(
                {
                    "$type": "RPG.GameCore.ByCompareTargetCountClientOnly",
                    "TargetType": {"Alias": "AllDarkTeam"},
                    "CompareType": "Equal",
                    "Number": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                },
                ctx,
            )
        )

        # 8. ByIsFirstInsertAbilityInQueue & KKGGBIEDPKJ
        self.assertTrue(ex.eval_predicate({"$type": "RPG.GameCore.ByIsFirstInsertAbilityInQueue"}, ctx))
        self.assertFalse(ex.eval_predicate({"$type": "KKGGBIEDPKJ", "GMPGDEINODK": "PierceCost"}, ctx))
        self.assertTrue(
            ex.eval_predicate(
                {"$type": "KKGGBIEDPKJ", "GMPGDEINODK": "PierceCost"},
                ctx.clone(param_strings=("PierceCost",)),
            )
        )

        # 9. BodyPart & 表现/UI 预览谓词
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByIsBodyPart", "TargetType": {"Alias": "ParamEntity"}}, ctx))
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByIsBodyPartClientOnly", "TargetType": {"Alias": "ParamEntity"}}, ctx))
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByIsBodyPartOwner", "TargetType": {"Alias": "ParamEntity"}}, ctx))
        enemy.is_body_part = True  # type: ignore[attr-defined]
        enemy.is_body_part_owner = True  # type: ignore[attr-defined]
        self.assertTrue(ex.eval_predicate({"$type": "RPG.GameCore.ByIsBodyPart", "TargetType": {"Alias": "ParamEntity"}}, ctx))
        self.assertTrue(ex.eval_predicate({"$type": "RPG.GameCore.ByIsBodyPartOwner", "TargetType": {"Alias": "ParamEntity"}}, ctx))
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByCompareTeamFormationWidth"}, ctx))
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByAnimatorParam"}, ctx))
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByPreShowStanceBreak"}, ctx))


    def test_global_remaining_predicates_for_be_and_monster(self) -> None:
        """验证 BattleEvent 与 Monster 清零补齐的 26 个 Predicate 语义。"""
        sim, rt, ally, enemy = _make_sim_with_vm()
        ex = rt.executor
        ctx = ExecutionContext(
            runtime=rt,
            caster_id=ally.name,
            modifier_owner_id=ally.name,
            param_entity_id=enemy.name,
            ability_target_ids=(enemy.name,),
            ability_name="TestStep3",
            current_skill_type="BPSkill",
        )

        # 1. ByCompareAliveEnemyNumber & ByCheckDarkTeamDestroy
        self.assertTrue(
            ex.eval_predicate(
                {
                    "$type": "RPG.GameCore.ByCompareAliveEnemyNumber",
                    "CompareType": "Equal",
                    "CompareValue": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                },
                ctx,
            )
        )
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByCheckDarkTeamDestroy"}, ctx))
        enemy.current_hp = 0.0
        self.assertTrue(ex.eval_predicate({"$type": "RPG.GameCore.ByCheckDarkTeamDestroy"}, ctx))
        enemy.current_hp = 100_000.0

        # 2. ByCompareStanceRatio & ByTargetIsStanceWeakForCurrentHit
        enemy.max_toughness = 100.0
        enemy.current_toughness = 50.0
        self.assertTrue(
            ex.eval_predicate(
                {
                    "$type": "RPG.GameCore.ByCompareStanceRatio",
                    "TargetType": {"Alias": "ParamEntity"},
                    "CompareType": "Equal",
                    "CompareValue": {"IsDynamic": False, "FixedValue": {"Value": 0.5}},
                },
                ctx,
            )
        )
        self.assertTrue(
            ex.eval_predicate(
                {
                    "$type": "RPG.GameCore.ByTargetIsStanceWeakForCurrentHit",
                    "TargetType": {"Alias": "ParamEntity"},
                },
                ctx.clone(damage_data={"Element": "Ice"}),
            )
        )
        self.assertFalse(
            ex.eval_predicate(
                {
                    "$type": "RPG.GameCore.ByTargetIsStanceWeakForCurrentHit",
                    "TargetType": {"Alias": "ParamEntity"},
                },
                ctx.clone(damage_data={"Element": "Fire"}),
            )
        )

        # 3. ByTargetLockHP & ByIsEntityActionState & ByCompareTeamFormationRowIndex
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByTargetLockHP", "TargetType": {"Alias": "ParamEntity"}}, ctx))
        enemy._locked_hp_thresholds = {"LockA": 1.0}  # type: ignore[attr-defined]
        self.assertTrue(ex.eval_predicate({"$type": "RPG.GameCore.ByTargetLockHP", "TargetType": {"Alias": "ParamEntity"}, "LockKey": "LockA"}, ctx))
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByTargetLockHP", "TargetType": {"Alias": "ParamEntity"}, "LockKey": "LockB"}, ctx))

        self.assertTrue(ex.eval_predicate({"$type": "RPG.GameCore.ByIsEntityActionState", "TargetType": {"Alias": "ParamEntity"}}, ctx))
        enemy._action_state_false_keys = {"FreezeState"}  # type: ignore[attr-defined]
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByIsEntityActionState", "TargetType": {"Alias": "ParamEntity"}}, ctx))

        self.assertTrue(
            ex.eval_predicate(
                {
                    "$type": "RPG.GameCore.ByCompareTeamFormationRowIndex",
                    "TargetType": {"Alias": "Caster"},
                    "CompareType": "Equal",
                    "CompareValue": {"IsDynamic": False, "FixedValue": {"Value": 0}},
                },
                ctx,
            )
        )

        # 4. ByHeroGender & ByIsIndirectDamage & ByCompareResistChance
        self.assertTrue(ex.eval_predicate({"$type": "RPG.GameCore.ByHeroGender", "Gender": "GENDER_MAN"}, ctx))
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByHeroGender", "Gender": "GENDER_WOMAN"}, ctx))
        self.assertTrue(ex.eval_predicate({"$type": "RPG.GameCore.ByIsIndirectDamage"}, ctx.clone(damage_data={"IsIndirect": True})))
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByIsIndirectDamage"}, ctx.clone(damage_data={"IsIndirect": False})))
        enemy.base_effect_res = 0.3
        self.assertTrue(
            ex.eval_predicate(
                {
                    "$type": "RPG.GameCore.ByCompareResistChance",
                    "TargetType": {"Alias": "ParamEntity"},
                    "CompareType": "LessEqual",
                    "CompareValue": {"IsDynamic": False, "FixedValue": {"Value": 0.5}},
                },
                ctx,
            )
        )

        # 5. SkillEffect / InsertQueue / Turn / Limbo / DeathSource / SpecialAvatar / BPPreview / Stubs
        rt._current_skill_effect = "Blast"  # type: ignore[attr-defined]
        self.assertTrue(ex.eval_predicate({"$type": "RPG.GameCore.ByAttackSkillEffect", "SkillEffects": ["AoEAttack", "Blast"]}, ctx))
        self.assertTrue(ex.eval_predicate({"$type": "RPG.GameCore.ByCurrentSkillEffect", "SkillEffectList": ["Blast"]}, ctx))
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByCompareSelectSkillEffect", "SkillEffectList": ["SingleAttack"]}, ctx))

        self.assertTrue(
            ex.eval_predicate(
                {
                    "$type": "RPG.GameCore.ByCompareUnusedInsertAbilityCount",
                    "CompareType": "Equal",
                    "CompareValue": {"IsDynamic": False, "FixedValue": {"Value": 0}},
                },
                ctx,
            )
        )
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByHasInsertAbilityPending"}, ctx))
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByHaveInsertUltraWait"}, ctx))
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByTurnOwnerHasActionInTurn"}, ctx))
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByCheckIsLimboRevivable", "TargetType": {"Alias": "ParamEntity"}}, ctx))
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByCheckModifierDeathSource", "DeathSource": "CasterDead"}, ctx))
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByCompareSpecialAvatarType", "TargetType": {"Alias": "Caster"}, "CompareType": "TYPE_TRIAL"}, ctx))
        self.assertTrue(
            ex.eval_predicate(
                {
                    "$type": "RPG.GameCore.ByCompareSkillBPChangePreview",
                    "CompareType": "Equal",
                    "CompareValue": {"IsDynamic": False, "FixedValue": {"Value": 0}},
                },
                ctx,
            )
        )
        self.assertFalse(ex.eval_predicate({"$type": "IMNNDJAAKBC"}, ctx))
        self.assertTrue(ex.eval_predicate({"$type": "RPG.GameCore.ByBattleMissionTalkFinish"}, ctx))
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByAnimStateLogicType"}, ctx))
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByIsFirstChallengeBattle"}, ctx))
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByCheckCharacterFly"}, ctx))


    def test_five_star_avatar_remaining_tasks_and_target_selectors(self) -> None:
        """验证 5StarAvatar 补齐的机械 Task 与 TargetSequence 选择器语义。"""
        sim, rt, ally, enemy = _make_sim_with_vm()
        ally.shield = 1500.0
        enemy.weaknesses = ["Ice", "Quantum", "Fire"]
        ctx = ExecutionContext(
            runtime=rt,
            caster_id=ally.name,
            modifier_owner_id=ally.name,
            param_entity_id=enemy.name,
            ability_target_ids=(enemy.name,),
            ability_name="TestStep4",
            damage_data={"FinalDamage": 12345.0},
        )

        # 1. Dynamic ops: weakness count, shield, break base damage, attack dmg, world level, wave, dynamic string, elation point
        rt.elation_points = 7.0
        rt.execute_tasks(
            [
                {"$type": "RPG.GameCore.SetDynamicValueByWeaknessCount", "TargetType": {"Alias": "ParamEntity"}, "DynamicKey": "_weak_cnt"},
                {"$type": "RPG.GameCore.SetDynamicValueByShield", "TargetType": {"Alias": "Caster"}, "DynamicKey": "_self_shd"},
                {"$type": "RPG.GameCore.SetDynamicValueByShield", "TargetType": {"Alias": "Caster"}, "DynamicKey": "_team_shd", "ValueType": "Team"},
                {"$type": "RPG.GameCore.SetDynamicValueByBreakBaseDamage", "ReadTargetType": {"Alias": "Caster"}, "DynamicKey": "_brk_base"},
                {"$type": "RPG.GameCore.SetDynamicValueByAttackDamageData", "DynamicKey": "_atk_dmg"},
                {"$type": "RPG.GameCore.SetDynamicValueByWorldLevel", "DynamicKey": "_wlv"},
                {"$type": "RPG.GameCore.SetDynamicValueByWaveStageCount", "WriteToKey": "_wave_cnt"},
                {"$type": "RPG.GameCore.DefineDynamicString", "DynamicKey": {"Value": "TestDynStr"}, "ResetValue": {"Value": "GroupA"}},
                {"$type": "GBNPHKMEIHA", "FHLJGDGMMHK": "_orig_elation"},
            ],
            ctx,
        )
        self.assertAlmostEqual(rt.get_dynamic_value(enemy.name, dotnet_hash("_weak_cnt")), 3.0)
        self.assertAlmostEqual(rt.get_dynamic_value(ally.name, dotnet_hash("_self_shd")), 1500.0)
        self.assertAlmostEqual(rt.get_dynamic_value(ally.name, dotnet_hash("_team_shd")), 1500.0)
        self.assertGreater(rt.get_dynamic_value(ally.name, dotnet_hash("_brk_base")), 3000.0)
        self.assertAlmostEqual(rt.get_dynamic_value(ally.name, dotnet_hash("_atk_dmg")), 12345.0)
        self.assertAlmostEqual(rt.get_dynamic_value(ally.name, dotnet_hash("_wlv")), 6.0)
        self.assertAlmostEqual(rt.get_dynamic_value(ally.name, dotnet_hash("_wave_cnt")), 1.0)
        self.assertEqual(ctx.custom_strings.get("TestDynStr"), "GroupA")
        self.assertAlmostEqual(rt.get_dynamic_value(ally.name, dotnet_hash("_orig_elation")), 7.0)

        # 2. Modifier/ActionDelay ops: RegardAsAttackType, SetActionDelayNearTarget, InfectModifier, LoopTargetList
        rt.loader._global_mod_by_name["MSynth_Infect"] = {"StatusType": "Debuff"}
        try:
            rt.modifier_engine.add_modifier(owner_id=ally.name, caster_id=ally.name, mod_name="MSynth_Infect", ability_name="TestStep4")
            enemy.distance_remaining = 2000.0
            rt.execute_tasks(
                [
                    {"$type": "RPG.GameCore.AddRegardAsAttackType", "UniqueName": "U1", "TargetType": {"Alias": "Caster"}, "OriginalAttackType": "Insert", "RegardAttackType": "Ultra"},
                    {"$type": "RPG.GameCore.SetActionDelayNearTarget", "TargetType": {"Alias": "Caster"}, "NearTargetType": {"Alias": "ParamEntity"}},
                    {"$type": "RPG.GameCore.InfectModifier", "SourceType": {"Alias": "Caster"}, "TargetType": {"Alias": "ParamEntity"}, "ModifierName": "MSynth_Infect"},
                    {
                        "$type": "RPG.GameCore.LoopTargetList",
                        "TargetType": {"Alias": "AllDarkTeam"},
                        "TaskList": [
                            {"$type": "RPG.GameCore.GoNextTargetInList"},
                            {"$type": "RPG.GameCore.SetDynamicValueByAddValue", "TargetType": {"Alias": "Caster"}, "Key": {"Value": "_loop_hits"}, "AddValue": {"IsDynamic": False, "FixedValue": {"Value": 1}}},
                        ],
                    },
                ],
                ctx,
            )
            self.assertEqual(getattr(rt, "_regard_as_attack_types", {}).get((ally.name, "Insert", "U1")), "Ultra")
            self.assertTrue(rt.modifier_engine.has_modifier(enemy.name, "MSynth_Infect"))
            self.assertAlmostEqual(rt.get_dynamic_value(ally.name, dotnet_hash("_loop_hits")), 1.0)

            rt.execute_tasks(
                [{"$type": "RPG.GameCore.ClearRegardAsAttackType", "UniqueName": "U1", "TargetType": {"Alias": "Caster"}, "OriginalAttackType": "Insert"}],
                ctx,
            )
            self.assertNotIn((ally.name, "Insert", "U1"), getattr(rt, "_regard_as_attack_types", {}))
        finally:
            rt.loader._global_mod_by_name.pop("MSynth_Infect", None)

        # 3. TargetSequence new steps: TargetFilterAliveState & TargetFetchRelationGroupMember
        rt.hp_shared_groups[enemy.name] = ally.name
        sub_res = rt.executor._resolve_targets(
            {
                "$type": "RPG.GameCore.TargetSequence",
                "Sequence": [
                    {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
                    {"$type": "RPG.GameCore.TargetFetchRelationGroupMember", "Relation": "HPShare", "MemberType": "Sub"},
                    {"$type": "RPG.GameCore.TargetFilterAliveState", "Mask": "Mask_AliveOnly"},
                ],
            },
            ctx,
        )
        self.assertEqual(sub_res, [enemy.name])


    def test_p0_fixes_scheduler_queues_infect_loop_delay_unselectable_and_consumers(self) -> None:
        """回归验证 6 项 P0 修复及 AddRegardAsAttackType / RedirectActionDelayChange 消费端闭环。"""
        from simulator.actions import ActionScheduleCategory

        sim, rt, ally, enemy = _make_sim_with_vm()
        ex = rt.executor
        ctx = ExecutionContext(
            runtime=rt,
            caster_id=ally.name,
            modifier_owner_id=ally.name,
            param_entity_id=enemy.name,
            ability_target_ids=(enemy.name,),
            ability_name="TestP0",
            current_attack_type="Insert",
        )

        # 1. 4 个调度队列谓词读取真实 5 条队列
        sim.scheduler.enqueue(
            ally.name,
            lambda: None,
            name="TestFUA",
            category=ActionScheduleCategory.FOLLOW_UP,
        )
        self.assertTrue(ex.eval_predicate({"$type": "RPG.GameCore.ByHasInsertAbilityPending"}, ctx))
        self.assertTrue(
            ex.eval_predicate(
                {
                    "$type": "RPG.GameCore.ByCompareUnusedInsertAbilityCount",
                    "CompareType": "Equal",
                    "CompareValue": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                },
                ctx,
            )
        )
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByHaveInsertUltraWait"}, ctx))
        sim.scheduler.enqueue(
            ally.name,
            lambda: None,
            name="TestUlt",
            category=ActionScheduleCategory.ULTIMATE,
            action_kind=ActionKind.ULTIMATE,
        )
        self.assertTrue(ex.eval_predicate({"$type": "RPG.GameCore.ByHaveInsertUltraWait"}, ctx))

        # 2. InfectModifier 支持 UseParamModifierToInfect，不泄漏其他被动
        rt.loader._global_mod_by_name["MSynth_InfA"] = {"StatusType": "Buff"}
        rt.loader._global_mod_by_name["MSynth_InfB"] = {"StatusType": "Buff"}
        rt.loader._global_mod_by_name["MSynth_Unselect"] = {}
        try:
            m_a = rt.modifier_engine.add_modifier(owner_id=ally.name, caster_id=ally.name, mod_name="MSynth_InfA", ability_name="TestP0")
            rt.modifier_engine.add_modifier(owner_id=ally.name, caster_id=ally.name, mod_name="MSynth_InfB", ability_name="TestP0")
            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.InfectModifier",
                        "TargetType": {"Alias": "ParamEntity"},
                        "UseParamModifierToInfect": True,
                        "InfectType": "Override",
                    }
                ],
                ctx.clone(callback_modifier_instance=m_a),
            )
            self.assertTrue(rt.modifier_engine.has_modifier(enemy.name, "MSynth_InfA"))
            self.assertFalse(rt.modifier_engine.has_modifier(enemy.name, "MSynth_InfB"))

            # 3. StackCustomUnselectable 绑定 _attached_unselectable，移除 Modifier 自动恢复可选中
            m_u = rt.modifier_engine.add_modifier(owner_id=enemy.name, caster_id=ally.name, mod_name="MSynth_Unselect", ability_name="TestP0")
            rt.execute_tasks(
                [{"$type": "RPG.GameCore.StackCustomUnselectable", "TargetType": {"Alias": "ParamEntity"}}],
                ctx.clone(modifier_instance=m_u),
            )
            self.assertTrue(enemy.is_unselectable)
            assert m_u is not None
            rt.modifier_engine.destroy_modifier(m_u)
            self.assertFalse(enemy.is_unselectable)
        finally:
            for k in ("MSynth_InfA", "MSynth_InfB", "MSynth_Unselect"):
                rt.loader._global_mod_by_name.pop(k, None)

        # 4. LoopTargetList 同时更新 AbilityTargetEntity；PerformDelayExecute 传递 TargetType -> ParamEntity
        rt.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.LoopTargetList",
                    "TargetType": {"Alias": "AllDarkTeam"},
                    "TaskList": [
                        {"$type": "RPG.GameCore.GoNextTargetInList"},
                        {
                            "$type": "RPG.GameCore.SetDynamicValue",
                            "TargetType": {"Alias": "AbilityTargetEntity"},
                            "DynamicKey": "_loop_seen_ab_tgt",
                            "Value": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                        },
                    ],
                },
                {
                    "$type": "RPG.GameCore.PerformDelayExecute",
                    "TargetType": {"Alias": "ParamEntity"},
                    "PerformTaskList": [
                        {
                            "$type": "RPG.GameCore.SetDynamicValue",
                            "TargetType": {"Alias": "ParamEntity"},
                            "DynamicKey": "_delay_seen_param",
                            "Value": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                        }
                    ],
                },
            ],
            ctx.clone(ability_target_ids=(ally.name,)),
        )
        self.assertAlmostEqual(rt.get_dynamic_value(enemy.name, dotnet_hash("_loop_seen_ab_tgt")), 1.0)
        self.assertAlmostEqual(rt.get_dynamic_value(enemy.name, dotnet_hash("_delay_seen_param")), 1.0)

        # 5. SetActionDelayNearTarget 支持 NearType="After" 在就绪队列中排在主目标之后
        ally.distance_remaining = 0.0
        enemy.distance_remaining = 5000.0
        sim._ready_queue = [ally.name]
        rt.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.SetActionDelayNearTarget",
                    "TargetType": {"Alias": "ParamEntity"},
                    "NearTargetType": {"Alias": "Caster"},
                    "NearType": "After",
                }
            ],
            ctx,
        )
        self.assertEqual(sim._ready_queue, [ally.name, enemy.name])

        # 6. AddRegardAsAttackType 接通 ByAttackType；RedirectActionDelayChange 接通 ModifyActionDelay；IgnoreConvert 生效
        self.assertFalse(ex.eval_predicate({"$type": "RPG.GameCore.ByAttackType", "AttackType": "Ultra"}, ctx))
        rt.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.AddRegardAsAttackType",
                    "UniqueName": "U_Test",
                    "TargetType": {"Alias": "Caster"},
                    "OriginalAttackType": "Insert",
                    "RegardAttackType": "Ultra",
                },
                {
                    "$type": "RPG.GameCore.RedirectActionDelayChange",
                    "FromTargetType": {"Alias": "Caster"},
                    "ToTargetType": {"Alias": "ParamEntity"},
                },
            ],
            ctx,
        )
        self.assertTrue(ex.eval_predicate({"$type": "RPG.GameCore.ByAttackType", "AttackType": "Ultra"}, ctx))
        enemy.distance_remaining = 5000.0
        rt.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.ModifyActionDelay",
                    "TargetType": {"Alias": "Caster"},
                    "AddNormalizedValue": {"IsDynamic": False, "FixedValue": {"Value": -0.2}},
                },
                {
                    "$type": "RPG.GameCore.SetDynamicValueByAttackDamageData",
                    "DynamicKey": "_ignore_conv",
                    "SumAlgorithm": "IgnoreConvert",
                },
            ],
            ctx.clone(damage_data={"FinalDamage": 9999.0, "IsConvertDamage": True}),
        )
        self.assertLess(enemy.distance_remaining, 5000.0)
        self.assertAlmostEqual(rt.get_dynamic_value(ally.name, dotnet_hash("_ignore_conv")), 0.0)

    def test_review_fixes_remodifier_cancel_regard_insert_first_and_team_unselectable(self) -> None:
        """覆盖 Remodifier 过滤、Redirect 取消、AddRegard 跨监听与 ByAttackType、插队首顺位及分阵营不可选中回收。"""
        from simulator.actions import ActionScheduleCategory

        ally = Entity(
            name="主攻手",
            base_speed=100.0,
            base_atk=1200.0,
            max_hp=5000.0,
            current_hp=5000.0,
            base_crit_rate=0.5,
            base_crit_dmg=1.5,
        )
        teammate = Entity(
            name="辅助队友",
            base_speed=110.0,
            base_atk=1000.0,
            max_hp=4000.0,
            current_hp=4000.0,
        )
        enemy = Entity(
            name="测试敌人",
            base_speed=90.0,
            base_atk=800.0,
            max_hp=100_000.0,
            current_hp=100_000.0,
            is_enemy=True,
            weaknesses=["Physical"],
        )
        sim = TurnSimulator(entities=[ally, teammate, enemy], use_techniques=False, auto_ult=False)
        rt = VMRuntime(sim)
        sim.vm_runtime = rt
        ex = rt.executor
        ctx = ExecutionContext(
            runtime=rt,
            caster_id=ally.name,
            modifier_owner_id=ally.name,
            param_entity_id=enemy.name,
            ability_target_ids=(enemy.name,),
            ability_name="TestReview",
        )

        # 1. Remodifier(ModifierName=...) + InfectModifier(UseParamModifierToInfect=True) 仅传染指定 Modifier
        rt.loader._global_mod_by_name["MSynth_InfA"] = {"StatusType": "Buff"}
        rt.loader._global_mod_by_name["MSynth_InfB"] = {"StatusType": "Buff"}
        rt.loader._global_mod_by_name["MSynth_SupBuff"] = {
            "_CallbackList": [
                {
                    "Event": "OnBeforeHitAll",
                    "CallbackConfig": [
                        {
                            "$type": "RPG.GameCore.PredicateTaskList",
                            "Predicate": {"$type": "RPG.GameCore.ByAttackType", "AttackType": "Insert"},
                            "SuccessTaskList": [
                                {
                                    "$type": "RPG.GameCore.SetDynamicValue",
                                    "TargetType": {"Alias": "Caster"},
                                    "DynamicKey": "_hit_all_matched",
                                    "Value": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                                }
                            ],
                        }
                    ],
                }
            ]
        }
        rt.loader._global_mod_by_name["MSynth_TeamListen"] = {
            "_CallbackList": [
                {
                    "Event": "OnListenBeforeHitAll",
                    "CallbackConfig": [
                        {
                            "$type": "RPG.GameCore.PredicateTaskList",
                            "Predicate": {"$type": "RPG.GameCore.ByAttackType", "AttackType": "Insert"},
                            "SuccessTaskList": [
                                {
                                    "$type": "RPG.GameCore.SetDynamicValue",
                                    "TargetType": {"Alias": "Caster"},
                                    "DynamicKey": "_listen_hit_matched",
                                    "Value": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                                }
                            ],
                        }
                    ],
                },
                {
                    "Event": "OnListenAfterAttack",
                    "CallbackConfig": [
                        {
                            "$type": "RPG.GameCore.PredicateTaskList",
                            "Predicate": {"$type": "RPG.GameCore.ByAttackType", "AttackType": "Insert"},
                            "SuccessTaskList": [
                                {
                                    "$type": "RPG.GameCore.SetDynamicValue",
                                    "TargetType": {"Alias": "Caster"},
                                    "DynamicKey": "_listen_after_matched",
                                    "Value": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                                }
                            ],
                        }
                    ],
                },
            ]
        }
        rt.loader._global_mod_by_name["MSynth_EnemyDebuff"] = {
            "_CallbackList": [
                {
                    "Event": "OnBeforeBeingHitAll",
                    "CallbackConfig": [
                        {
                            "$type": "RPG.GameCore.PredicateTaskList",
                            "Predicate": {"$type": "RPG.GameCore.ByAttackType", "AttackType": "Insert"},
                            "SuccessTaskList": [
                                {
                                    "$type": "RPG.GameCore.SetDynamicValue",
                                    "TargetType": {"Alias": "Caster"},
                                    "DynamicKey": "_being_hit_matched",
                                    "Value": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                                }
                            ],
                        }
                    ],
                }
            ]
        }
        rt.loader._global_mod_by_name["MSynth_TeamUnsel"] = {}
        try:
            rt.modifier_engine.add_modifier(owner_id=ally.name, caster_id=ally.name, mod_name="MSynth_InfA", ability_name="TestReview")
            rt.modifier_engine.add_modifier(owner_id=ally.name, caster_id=ally.name, mod_name="MSynth_InfB", ability_name="TestReview")
            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.Remodifier",
                        "TargetType": {"Alias": "Caster"},
                        "ModifierName": "MSynth_InfA",
                        "TaskList": [
                            {
                                "$type": "RPG.GameCore.InfectModifier",
                                "TargetType": {"Alias": "AllDarkTeam"},
                                "InfectType": "Override",
                                "UseParamModifierToInfect": True,
                            }
                        ],
                    }
                ],
                ctx,
            )
            self.assertTrue(rt.modifier_engine.has_modifier(enemy.name, "MSynth_InfA"))
            self.assertFalse(rt.modifier_engine.has_modifier(enemy.name, "MSynth_InfB"))

            # 2. RedirectActionDelayChange(IsCancel=True) 即使带非空 ToTargetType 也取消重定向
            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.RedirectActionDelayChange",
                        "FromTargetType": {"Alias": "Caster"},
                        "ToTargetType": {"Alias": "ParamEntity"},
                    },
                    {
                        "$type": "RPG.GameCore.RedirectActionDelayChange",
                        "FromTargetType": {"Alias": "Caster"},
                        "ToTargetType": {"Alias": "ParamEntity"},
                        "IsCancel": True,
                    },
                ],
                ctx,
            )
            ally.distance_remaining = 5000.0
            enemy.distance_remaining = 5000.0
            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.ModifyActionDelay",
                        "TargetType": {"Alias": "Caster"},
                        "AddNormalizedValue": {"IsDynamic": False, "FixedValue": {"Value": -0.2}},
                    }
                ],
                ctx,
            )
            self.assertLess(ally.distance_remaining, 5000.0)
            self.assertAlmostEqual(enemy.distance_remaining, 5000.0)

            # 3. AddRegardAsAttackType 在支援 Buff / 队友监听 / 敌方受击监听的 ByAttackType 中均可识别真实攻击者
            rt.modifier_engine.add_modifier(owner_id=ally.name, caster_id=teammate.name, mod_name="MSynth_SupBuff", ability_name="TestReview")
            rt.modifier_engine.add_modifier(owner_id=teammate.name, caster_id=teammate.name, mod_name="MSynth_TeamListen", ability_name="TestReview")
            rt.modifier_engine.add_modifier(owner_id=enemy.name, caster_id=teammate.name, mod_name="MSynth_EnemyDebuff", ability_name="TestReview")
            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.AddRegardAsAttackType",
                        "UniqueName": "U_NormalAsInsert",
                        "TargetType": {"Alias": "Caster"},
                        "OriginalAttackType": "Normal",
                        "RegardAttackType": "Insert",
                    },
                    {
                        "$type": "RPG.GameCore.DamageByAttackProperty",
                        "TargetType": {"Alias": "ParamEntity"},
                        "AttackProperty": {
                            "DamageType": "Physical",
                            "AttackType": "Normal",
                            "DamagePercentage": {"IsDynamic": False, "FixedValue": {"Value": 1.0}},
                        },
                    },
                ],
                ctx,
            )
            self.assertAlmostEqual(rt.get_dynamic_value(teammate.name, dotnet_hash("_hit_all_matched")), 1.0)
            self.assertAlmostEqual(rt.get_dynamic_value(teammate.name, dotnet_hash("_listen_hit_matched")), 1.0)
            self.assertAlmostEqual(rt.get_dynamic_value(teammate.name, dotnet_hash("_listen_after_matched")), 1.0)
            self.assertAlmostEqual(rt.get_dynamic_value(teammate.name, dotnet_hash("_being_hit_matched")), 1.0)

            # 4. ByIsFirstInsertAbilityInQueue：连续两个插队回调，第 1 个为 True、第 2 个为 False
            results: list[bool] = []
            sim.scheduler.enqueue(
                ally.name,
                lambda: results.append(ex.eval_predicate({"$type": "RPG.GameCore.ByIsFirstInsertAbilityInQueue"}, ctx)),
                name="Insert1",
                category=ActionScheduleCategory.FOLLOW_UP,
            )
            sim.scheduler.enqueue(
                ally.name,
                lambda: results.append(ex.eval_predicate({"$type": "RPG.GameCore.ByIsFirstInsertAbilityInQueue"}, ctx)),
                name="Insert2",
                category=ActionScheduleCategory.FOLLOW_UP,
            )
            with sim.scheduler.drain_window():
                sim.scheduler.drain()
            self.assertEqual(results, [True, False])

            # 5. StackCustomUnselectable 分阵营（TeamDark 对敌不可选、对友可选）及跨目标全局挂载销毁恢复
            m_team = rt.modifier_engine.add_modifier(owner_id=ally.name, caster_id=ally.name, mod_name="MSynth_TeamUnsel", ability_name="TestReview")
            rt.execute_tasks(
                [{"$type": "RPG.GameCore.StackCustomUnselectable", "TeamTypes": "TeamDark"}],
                ctx.clone(modifier_instance=m_team),
            )
            self.assertFalse(getattr(ally, "is_unselectable", False))
            enemy_ctx = ctx.clone(caster_id=enemy.name, modifier_owner_id=enemy.name)
            ally_ctx = ctx.clone(caster_id=teammate.name, modifier_owner_id=teammate.name)
            self.assertNotIn(ally.name, ex._resolve_targets({"Alias": "AllLightTeam"}, enemy_ctx))
            self.assertIn(ally.name, ex._resolve_targets({"Alias": "AllLightTeam"}, ally_ctx))
            self.assertNotIn(
                ally.name,
                ex._resolve_targets({"Alias": "AllLightTeamWithAllLightTeamUnselectable.RemoveUnselectable"}, enemy_ctx),
            )
            self.assertIn(
                ally.name,
                ex._resolve_targets({"Alias": "AllLightTeamWithAllLightTeamUnselectable.RemoveUnselectable"}, ally_ctx),
            )
            assert m_team is not None
            rt.modifier_engine.destroy_modifier(m_team)
            self.assertIn(ally.name, ex._resolve_targets({"Alias": "AllLightTeam"}, enemy_ctx))

            m_cross = rt.modifier_engine.add_modifier(owner_id=ally.name, caster_id=ally.name, mod_name="MSynth_TeamUnsel", ability_name="TestReview")
            rt.execute_tasks(
                [{"$type": "RPG.GameCore.StackCustomUnselectable", "TargetType": {"Alias": "ParamEntity"}}],
                ctx.clone(modifier_instance=m_cross),
            )
            self.assertTrue(enemy.is_unselectable)
            assert m_cross is not None
            rt.modifier_engine.destroy_modifier(m_cross)
            self.assertFalse(enemy.is_unselectable)
        finally:
            for k in (
                "MSynth_InfA",
                "MSynth_InfB",
                "MSynth_SupBuff",
                "MSynth_TeamListen",
                "MSynth_EnemyDebuff",
                "MSynth_TeamUnsel",
            ):
                rt.loader._global_mod_by_name.pop(k, None)

    def test_retarget_by_random_without_param_dependency_skips_provider(self) -> None:
        """Retarget(ByRandom=True, MaxNumber=1) 若 TaskList 不依赖 ParamEntity（如仅 Caster 自身 TurnInsertAction），不得消耗随机选敌真值。"""
        sim, rt, ally, enemy1 = _make_sim_with_vm()
        enemy2 = Entity(
            name="测试木桩2",
            base_speed=90.0,
            base_atk=800.0,
            max_hp=100_000.0,
            current_hp=100_000.0,
            is_enemy=True,
            weaknesses=["Ice", "Quantum"],
        )
        sim.add_entity(enemy2, trigger_battle_start=False)

        provider_calls: list[str] = []

        def _fake_enemy_retarget_provider(caster, candidates):
            provider_calls.append(getattr(caster, "name", ""))
            return candidates[-1] if candidates else None

        sim.enemy_retarget_provider = _fake_enemy_retarget_provider  # type: ignore[attr-defined]
        ctx = ExecutionContext(
            runtime=rt,
            caster_id=ally.name,
            modifier_owner_id=ally.name,
            ability_name="TestRetargetNoParam",
        )
        # 1. 不依赖 ParamEntity 的守卫型 Retarget -> 不消费 enemy_retarget_provider，仍入队 1 次
        rt.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.Retarget",
                    "TargetType": {"Alias": "AllEnemy"},
                    "ByRandom": True,
                    "MaxNumber": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                    "TaskList": [
                        {
                            "$type": "RPG.GameCore.TurnInsertAction",
                            "InsertActionPriority": "Character_ChainSkill",
                            "CustomTags": [{"Value": "TestChainTag"}],
                        }
                    ],
                }
            ],
            ctx,
        )
        self.assertEqual(provider_calls, [])
        self.assertEqual(sim.scheduler.count_pending_actions(ally.name, "TestChainTag"), 1)

        # 2. 依赖 ParamEntity 的 Retarget -> 正常调用 enemy_retarget_provider
        rt.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.Retarget",
                    "TargetType": {"Alias": "AllEnemy"},
                    "ByRandom": True,
                    "MaxNumber": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                    "TaskList": [
                        {
                            "$type": "RPG.GameCore.DefineDynamicValue",
                            "TargetType": {"Alias": "ParamEntity"},
                            "DynamicKey": {"Value": "_marked_by_retarget"},
                            "ResetValue": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                        }
                    ],
                }
            ],
            ctx,
        )
        self.assertEqual(provider_calls, [ally.name])
        self.assertAlmostEqual(rt.get_dynamic_value(enemy2.name, dotnet_hash("_marked_by_retarget")), 1.0)

    def test_stacking_retain_global_latest_unique_and_prolong(self) -> None:
        """验证 RetainGlobalLatestUnique / RetainGlobalLatest / Prolong 三种官方 Stacking 语义且无 RuntimeWarning。"""
        import warnings

        ally_a = Entity(name="角色A", base_speed=100.0, base_atk=1000.0, max_hp=3000.0, current_hp=3000.0)
        ally_b = Entity(name="角色B", base_speed=100.0, base_atk=1000.0, max_hp=3000.0, current_hp=3000.0)
        enemy_a = Entity(name="木桩A", base_speed=90.0, base_atk=800.0, max_hp=10000.0, current_hp=10000.0, is_enemy=True)
        enemy_b = Entity(name="木桩B", base_speed=90.0, base_atk=800.0, max_hp=10000.0, current_hp=10000.0, is_enemy=True)
        sim = TurnSimulator(entities=[ally_a, ally_b, enemy_a, enemy_b], use_techniques=False, auto_ult=False)
        rt = VMRuntime(sim)
        sim.vm_runtime = rt
        me = rt.modifier_engine

        mod_names = (
            "MSynth_RGLU_Caster",
            "MSynth_RGLU_Halo",
            "MSynth_RGL",
            "MSynth_Prolong",
        )
        rt.loader._global_mod_by_name["MSynth_RGLU_Caster"] = {
            "Stacking": "RetainGlobalLatestUnique",
            "AdditionConfig": {
                "SubModifierList": [
                    {
                        "Name": "MSynth_RGLU_Halo",
                        "TargetType": {"Alias": "AllTeamMemberWithUnselectable"},
                        "IsHaloStatus": True,
                    }
                ]
            },
        }
        rt.loader._global_mod_by_name["MSynth_RGLU_Halo"] = {
            "_CallbackList": [
                {
                    "Event": "OnStack",
                    "CallbackConfig": [
                        {
                            "$type": "RPG.GameCore.StackProperty",
                            "Property": "AllDamageTypeAddedRatio",
                            "Value": {"IsDynamic": False, "FixedValue": {"Value": 0.25}},
                        }
                    ],
                }
            ]
        }
        rt.loader._global_mod_by_name["MSynth_RGL"] = {
            "Stacking": "RetainGlobalLatest",
            "_CallbackList": [
                {
                    "Event": "OnStack",
                    "CallbackConfig": [
                        {
                            "$type": "RPG.GameCore.SetDynamicValueByAddValue",
                            "TargetType": {"Alias": "ModifierOwnerEntity"},
                            "DynamicKey": {"Value": "_rgl_stacks"},
                            "AddValue": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                        }
                    ],
                }
            ],
        }
        rt.loader._global_mod_by_name["MSynth_Prolong"] = {
            "Stacking": "Prolong",
            "LifeStepMoment": "TurnEnd",
        }

        try:
            with warnings.catch_warnings(record=True) as caught:
                warnings.simplefilter("always", RuntimeWarning)

                # 1. RetainGlobalLatestUnique：同目标幂等不叠加，跨目标替换销毁旧实例及子光环
                m1 = me.add_modifier(owner_id="角色A", caster_id="角色A", mod_name="MSynth_RGLU_Caster")
                m2 = me.add_modifier(owner_id="角色A", caster_id="角色A", mod_name="MSynth_RGLU_Caster")
                self.assertIsNotNone(m1)
                self.assertIs(m1, m2)
                self.assertEqual(len(me.get_modifiers("角色A", "MSynth_RGLU_Halo")), 1)
                self.assertEqual(len(me.get_modifiers("角色B", "MSynth_RGLU_Halo")), 1)

                m3 = me.add_modifier(owner_id="角色B", caster_id="角色B", mod_name="MSynth_RGLU_Caster")
                self.assertIsNotNone(m3)
                self.assertNotEqual(m1.uid, m3.uid)  # type: ignore[union-attr]
                self.assertEqual(me.get_modifiers("角色A", "MSynth_RGLU_Caster"), [])
                self.assertEqual(len(me.get_modifiers("角色B", "MSynth_RGLU_Caster")), 1)
                self.assertEqual(len(me.get_modifiers("角色A", "MSynth_RGLU_Halo")), 1)
                self.assertEqual(len(me.get_modifiers("角色B", "MSynth_RGLU_Halo")), 1)

                # 2. RetainGlobalLatest：同目标刷新，跨目标保留最新并销毁旧实体实例
                r1 = me.add_modifier(owner_id="木桩A", caster_id="角色A", mod_name="MSynth_RGL", life_time=2.0, dynamic_values={"MDF_Val": 10.0})
                r2 = me.add_modifier(owner_id="木桩A", caster_id="角色A", mod_name="MSynth_RGL", life_time=3.0, dynamic_values={"MDF_Val": 20.0})
                self.assertIsNotNone(r1)
                self.assertIs(r1, r2)
                self.assertEqual(r2.life_time, 3.0)  # type: ignore[union-attr]
                self.assertEqual(r2.dynamic_values[dotnet_hash("MDF_Val")], 20.0)  # type: ignore[union-attr]
                self.assertEqual(rt.get_dynamic_value("木桩A", dotnet_hash("_rgl_stacks")), 2.0)

                r3 = me.add_modifier(owner_id="木桩B", caster_id="角色A", mod_name="MSynth_RGL", life_time=4.0, dynamic_values={"MDF_Val": 30.0})
                self.assertIsNotNone(r3)
                self.assertEqual(me.get_modifiers("木桩A", "MSynth_RGL"), [])
                self.assertEqual(len(me.get_modifiers("木桩B", "MSynth_RGL")), 1)
                self.assertEqual(r3.life_time, 4.0)  # type: ignore[union-attr]

                # 3. Prolong：重复挂载累加 life_time，且持有者自身回合续期不重复加入 _skip_turn_end_uids
                p1 = me.add_modifier(owner_id="木桩A", caster_id="角色A", mod_name="MSynth_Prolong", life_time=2.0)
                p2 = me.add_modifier(owner_id="木桩A", caster_id="角色A", mod_name="MSynth_Prolong", life_time=2.0)
                self.assertIsNotNone(p1)
                self.assertIs(p1, p2)
                self.assertEqual(len(me.get_modifiers("木桩A", "MSynth_Prolong")), 1)
                self.assertAlmostEqual(p2.life_time, 4.0)  # type: ignore[union-attr]

                sim._current_turn_entity = enemy_a
                p3 = me.add_modifier(owner_id="木桩A", caster_id="角色A", mod_name="MSynth_Prolong", life_time=1.0)
                self.assertAlmostEqual(p3.life_time, 5.0)  # type: ignore[union-attr]
                skip_uids = getattr(me, "_skip_turn_end_uids", set())
                self.assertNotIn(p3.uid, skip_uids)  # type: ignore[union-attr]

            rt_warns = [w for w in caught if issubclass(w.category, RuntimeWarning)]
            self.assertEqual(rt_warns, [])
        finally:
            sim._current_turn_entity = None
            for nm in mod_names:
                rt.loader._global_mod_by_name.pop(nm, None)

    def test_milestone_1b_target_selectors_and_param_stack(self) -> None:
        """验证 TargetFetchMonsterByID / TargetFetchParamEntityByIndex / TargetMapAllTeamMember / TargetMapDynamicEntityParam / TargetMapActionBarAdjoinEntityList。"""
        ally_a = Entity(name="我方A", base_speed=150.0, base_atk=1000.0, max_hp=4000.0, current_hp=4000.0)
        ally_dead = Entity(name="我方阵亡", base_speed=110.0, base_atk=1000.0, max_hp=4000.0, current_hp=0.0)
        enemy_boss = Entity(name="首领1", base_speed=120.0, base_atk=800.0, max_hp=50000.0, current_hp=50000.0, is_enemy=True)
        enemy_boss.monster_id = 900101  # type: ignore[attr-defined]
        enemy_mob = Entity(name="小怪2", base_speed=100.0, base_atk=600.0, max_hp=20000.0, current_hp=20000.0, is_enemy=True)
        enemy_mob.monster_id = 900102  # type: ignore[attr-defined]
        enemy_mob2 = Entity(name="小怪3", base_speed=95.0, base_atk=600.0, max_hp=20000.0, current_hp=20000.0, is_enemy=True)
        enemy_mob2.monster_id = 900102  # type: ignore[attr-defined]

        sim = TurnSimulator(
            entities=[ally_a, ally_dead, enemy_boss, enemy_mob, enemy_mob2],
            use_techniques=False,
            auto_ult=False,
        )
        rt = VMRuntime(sim)
        sim.vm_runtime = rt
        ex = rt.executor
        ctx = ExecutionContext(
            runtime=rt,
            caster_id=ally_a.name,
            modifier_owner_id=ally_a.name,
            param_entity_id=enemy_boss.name,
            ability_name="Test1BSelectors",
        )

        # 1. TargetFetchMonsterByID (含 AliveOnly True/False)
        self.assertEqual(
            ex._resolve_targets({"$type": "RPG.GameCore.TargetFetchMonsterByID", "MonsterID": 900102}, ctx),
            [enemy_mob.name, enemy_mob2.name],
        )
        enemy_mob.current_hp = 0.0
        self.assertEqual(
            ex._resolve_targets({"$type": "RPG.GameCore.TargetFetchMonsterByID", "MonsterID": 900102}, ctx),
            [enemy_mob2.name],
        )
        self.assertEqual(
            ex._resolve_targets(
                {"$type": "RPG.GameCore.TargetFetchMonsterByID", "MonsterID": 900102, "AliveOnly": False},
                ctx,
            ),
            [enemy_mob.name, enemy_mob2.name],
        )
        enemy_mob.current_hp = 20000.0

        # 2. TargetFetchParamEntityByIndex + ExecutionContext.param_entity_stack (保留外层 ParamEntity)
        filtered = ex._resolve_targets(
            {
                "$type": "RPG.GameCore.TargetSequence",
                "Sequence": [
                    {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllDarkTeam"},
                    {
                        "$type": "RPG.GameCore.TargetFilter",
                        "Predicate": {
                            "$type": "RPG.GameCore.ByNot",
                            "Predicate": {
                                "$type": "RPG.GameCore.ByTargetListIntersects",
                                "FirstTargetType": {"$type": "RPG.GameCore.TargetFetchParamEntityByIndex", "Index": 1},
                                "FirstTargetAliveOnly": False,
                                "SecondTargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "ParamEntity"},
                                "SecondTargetAliveOnly": False,
                            },
                        },
                    },
                ],
            },
            ctx,
        )
        self.assertEqual(filtered, [enemy_mob.name, enemy_mob2.name])

        # 3. TargetMapAllTeamMember + TargetFilterAliveState("Mask_DiedButNotDispose")
        died_allies = ex._resolve_targets(
            {
                "$type": "RPG.GameCore.TargetSequence",
                "Sequence": [
                    {"$type": "RPG.GameCore.TargetAlias", "Alias": "LightTeamEntity"},
                    {"$type": "RPG.GameCore.TargetMapAllTeamMember"},
                    {"$type": "RPG.GameCore.TargetFilterAliveState", "Mask": "Mask_DiedButNotDispose"},
                ],
            },
            ctx,
        )
        self.assertEqual(died_allies, [ally_dead.name])

        # 4. TargetMapDynamicEntityParam
        rt.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.SetDynamicEntityParam",
                    "ReadTargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
                    "DynamicKey": "MissileTargets",
                    "ParamTargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllDarkTeam"},
                }
            ],
            ctx,
        )
        self.assertEqual(
            ex._resolve_targets(
                {
                    "$type": "RPG.GameCore.TargetSequence",
                    "Sequence": [
                        {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
                        {"$type": "RPG.GameCore.TargetMapDynamicEntityParam", "DynamicKey": "MissileTargets"},
                    ],
                },
                ctx,
            ),
            [enemy_boss.name, enemy_mob.name, enemy_mob2.name],
        )

        # 5. TargetMapActionBarAdjoinEntityList: action order is [ally_a(150), boss(120), mob(100), mob2(95)]
        adjoin_dark = ex._resolve_targets(
            {
                "$type": "RPG.GameCore.TargetSequence",
                "Sequence": [
                    {"$type": "RPG.GameCore.TargetAlias", "Alias": "ParamEntity"},
                    {
                        "$type": "RPG.GameCore.TargetMapActionBarAdjoinEntityList",
                        "LoopCondition": {
                            "$type": "RPG.GameCore.ByTargetTeam",
                            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "ParamEntity"},
                            "Team": "TeamDark",
                        },
                        "ContainsSource": False,
                        "LessMaxCount": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                        "GreaterMaxCount": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                    },
                ],
            },
            ctx,
        )
        # Before boss is ally_a (fails TeamDark LoopCondition), after boss is mob (passes TeamDark)
        self.assertEqual(adjoin_dark, [enemy_mob.name])

        adjoin_with_src = ex._resolve_targets(
            {
                "$type": "RPG.GameCore.TargetSequence",
                "Sequence": [
                    {"$type": "RPG.GameCore.TargetAlias", "Alias": "ParamEntity"},
                    {
                        "$type": "RPG.GameCore.TargetMapActionBarAdjoinEntityList",
                        "ContainsSource": True,
                        "LessMaxCount": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                        "GreaterMaxCount": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                    },
                ],
            },
            ctx,
        )
        self.assertEqual(adjoin_with_src, [ally_a.name, enemy_boss.name, enemy_mob.name])

    def test_milestone_1b_mechanical_opcodes_and_unwinds(self) -> None:
        """验证 Milestone 1B 14 个新注册 Task 算子语义与 Modifier 销毁回退闭环。"""
        ally_a = Entity(
            name="角色A",
            base_speed=150.0,
            base_atk=1200.0,
            max_hp=5000.0,
            current_hp=5000.0,
            max_energy=100.0,
            energy=20.0,
            element="Quantum",
        )
        ally_b = Entity(
            name="角色B",
            base_speed=100.0,
            base_atk=1000.0,
            max_hp=4000.0,
            current_hp=4000.0,
            max_energy=100.0,
            energy=10.0,
        )
        enemy_a = Entity(
            name="木桩A",
            base_speed=120.0,
            base_atk=800.0,
            max_hp=30000.0,
            current_hp=30000.0,
            max_toughness=60.0,
            current_toughness=60.0,
            weaknesses=["Fire"],
            is_enemy=True,
        )
        enemy_a.monster_id = 88001  # type: ignore[attr-defined]
        enemy_a.phase_max_hps = (30000.0, 45000.0)  # type: ignore[attr-defined]
        enemy_b = Entity(
            name="木桩B",
            base_speed=90.0,
            base_atk=700.0,
            max_hp=20000.0,
            current_hp=20000.0,
            max_toughness=30.0,
            current_toughness=30.0,
            weaknesses=["Ice"],
            is_enemy=True,
        )
        enemy_b.monster_id = 88002  # type: ignore[attr-defined]

        sim = TurnSimulator(
            entities=[ally_a, ally_b, enemy_a, enemy_b],
            use_techniques=False,
            auto_ult=False,
        )
        rt = VMRuntime(sim)
        sim.vm_runtime = rt
        me = rt.modifier_engine
        ex = rt.executor
        ctx = ExecutionContext(
            runtime=rt,
            caster_id=ally_a.name,
            modifier_owner_id=ally_a.name,
            param_entity_id=enemy_a.name,
            ability_target_ids=(enemy_a.name,),
            ability_name="Test1BOps",
        )

        rt.loader._global_mod_by_name.update(
            {
                "MSynth_CtrlImmune": {
                    "_CallbackList": [
                        {
                            "Event": "OnStack",
                            "CallbackConfig": [
                                {
                                    "$type": "RPG.GameCore.StackStatusResistance",
                                    "TargetType": {"Alias": "ModifierOwnerEntity"},
                                    "BehaviorFlag": "STAT_CTRL",
                                    "Resistance": {"IsDynamic": False, "FixedValue": {"Value": 1.0}},
                                }
                            ],
                        }
                    ]
                },
                "MSynth_FreezeDebuff": {"BehaviorFlagList": ["STAT_CTRL"]},
                "MSynth_Depart": {
                    "_CallbackList": [
                        {
                            "Event": "OnStack",
                            "CallbackConfig": [{"$type": "RPG.GameCore.AttachEntityDeparted"}],
                        }
                    ]
                },
                "MSynth_BlockSP": {
                    "_CallbackList": [
                        {
                            "Event": "OnStack",
                            "CallbackConfig": [
                                {
                                    "$type": "RPG.GameCore.SwitchByCommandType",
                                    "TargetType": {"Alias": "ModifierOwnerEntity"},
                                }
                            ],
                        }
                    ]
                },
                "MSynth_WeakPlusRes": {
                    "_CallbackList": [
                        {
                            "Event": "OnStack",
                            "CallbackConfig": [
                                {
                                    "$type": "RPG.GameCore.AddWeakness",
                                    "TargetType": {"Alias": "ModifierOwnerEntity"},
                                    "DamageType": "Quantum",
                                    "ResistanceDeltaValue": {"IsDynamic": False, "FixedValue": {"Value": -0.2}},
                                }
                            ],
                        }
                    ]
                },
                "MSynth_StageTemp": {"StatusType": "Buff"},
            }
        )
        try:
            # 1. StackStatusResistance + AddModifier STAT_CTRL 免疫与卸载回退
            imm_mod = me.add_modifier(owner_id=enemy_a.name, caster_id=enemy_a.name, mod_name="MSynth_CtrlImmune")
            self.assertIsNotNone(imm_mod)
            self.assertAlmostEqual(enemy_a.debuff_resist.get("STAT_CTRL", 0.0), 1.0)
            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.AddModifier",
                        "TargetType": {"Alias": "ParamEntity"},
                        "ModifierName": "MSynth_FreezeDebuff",
                        "Chance": {"IsDynamic": False, "FixedValue": {"Value": 1.0}},
                    }
                ],
                ctx,
            )
            self.assertFalse(me.has_modifier(enemy_a.name, "MSynth_FreezeDebuff"))
            me.destroy_modifier(imm_mod)  # type: ignore[arg-type]
            self.assertAlmostEqual(enemy_a.debuff_resist.get("STAT_CTRL", 0.0), 0.0)
            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.AddModifier",
                        "TargetType": {"Alias": "ParamEntity"},
                        "ModifierName": "MSynth_FreezeDebuff",
                        "Chance": {"IsDynamic": False, "FixedValue": {"Value": 1.0}},
                    }
                ],
                ctx,
            )
            self.assertTrue(me.has_modifier(enemy_a.name, "MSynth_FreezeDebuff"))
            me.remove_modifier(enemy_a.name, "MSynth_FreezeDebuff")

            # 2. AttachEntityDeparted: 不可选中 + 冻结跑道，销毁时恢复原距离与可选中
            dep_mod = me.add_modifier(owner_id=ally_b.name, caster_id=ally_a.name, mod_name="MSynth_Depart")
            self.assertTrue(ally_b.is_departed)  # type: ignore[attr-defined]
            self.assertNotIn(ally_b.name, ex._resolve_targets({"Alias": "AllLightTeam"}, ctx))
            saved_dist_b = ally_b.distance_remaining
            sim.advance_clock(10.0)
            self.assertAlmostEqual(ally_b.distance_remaining, saved_dist_b)
            me.destroy_modifier(dep_mod)  # type: ignore[arg-type]
            self.assertFalse(ally_b.is_departed)  # type: ignore[attr-defined]
            self.assertAlmostEqual(ally_b.distance_remaining, saved_dist_b)
            self.assertIn(ally_b.name, ex._resolve_targets({"Alias": "AllLightTeam"}, ctx))

            # 3. LockTargetActionDelay: 冻结/恢复行动条
            dist_eb_before = enemy_b.distance_remaining
            rt.execute_tasks(
                [{"$type": "RPG.GameCore.LockTargetActionDelay", "TargetType": {"Alias": enemy_b.name}, "Lock": True}],
                ctx,
            )
            sim.advance_clock(5.0)
            self.assertAlmostEqual(enemy_b.distance_remaining, dist_eb_before)
            rt.execute_tasks(
                [{"$type": "RPG.GameCore.LockTargetActionDelay", "TargetType": {"Alias": enemy_b.name}, "Lock": False}],
                ctx,
            )
            sim.advance_clock(5.0)
            self.assertAlmostEqual(enemy_b.distance_remaining, dist_eb_before - enemy_b.speed * 5.0)

            # 4. SetStanceCount & TriggerBreak (尊重锁定并支持 IgnoreMuteBreak)
            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.SetStanceCount",
                        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "ParamEntity"},
                        "StanceCount": 3,
                    }
                ],
                ctx,
            )
            self.assertEqual(enemy_a.current_stance_count, 3)  # type: ignore[attr-defined]
            rt.execute_tasks(
                [{"$type": "RPG.GameCore.SetStanceCount", "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "ParamEntity"}}],
                ctx,
            )
            self.assertEqual(enemy_a.current_stance_count, 3)  # type: ignore[attr-defined]

            enemy_b.toughness_locked = True
            rt.execute_tasks(
                [{"$type": "RPG.GameCore.TriggerBreak", "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": enemy_b.name}}],
                ctx,
            )
            self.assertFalse(enemy_b.is_broken)
            breaks: list[WeaknessBreakEvent] = []
            sim.event_bus.subscribe(WeaknessBreakEvent, lambda e: breaks.append(e))
            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.TriggerBreak",
                        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": enemy_b.name},
                        "IgnoreMuteBreak": True,
                    }
                ],
                ctx,
            )
            self.assertTrue(enemy_b.is_broken)
            self.assertGreaterEqual(len(breaks), 1)
            self.assertTrue(enemy_b.toughness_locked)

            # 5. AddWeakness (+ ResistanceDeltaValue 与 destroy_modifier 回退)
            w_mod = me.add_modifier(owner_id=enemy_a.name, caster_id=ally_a.name, mod_name="MSynth_WeakPlusRes")
            self.assertIn("Quantum", enemy_a.weaknesses)
            self.assertAlmostEqual(enemy_a.damage_res.get("Quantum", 0.0), -0.2)
            me.destroy_modifier(w_mod)  # type: ignore[arg-type]
            self.assertNotIn("Quantum", enemy_a.weaknesses)
            self.assertAlmostEqual(enemy_a.damage_res.get("Quantum", 0.0), 0.0)

            # 6. SetEntityRelationGroup / RemoveEntityFromRelationGroup ("HPParentChild")
            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.SetEntityRelationGroup",
                        "Relation": "HPParentChild",
                        "MainTargets": {"$type": "RPG.GameCore.TargetAlias", "Alias": enemy_a.name},
                        "SubTargets": {"$type": "RPG.GameCore.TargetAlias", "Alias": enemy_b.name},
                    }
                ],
                ctx,
            )
            self.assertTrue(
                ex.eval_predicate({"$type": "RPG.GameCore.ByRelationGroupType", "Relation": "HPParentChild"}, ctx)
            )
            self.assertTrue(
                ex.eval_predicate(
                    {
                        "$type": "RPG.GameCore.ByTargetRelationGroupMemberType",
                        "Relation": "HPParentChild",
                        "MemberType": "Sub",
                        "Target": {"$type": "RPG.GameCore.TargetAlias", "Alias": enemy_b.name},
                    },
                    ctx,
                )
            )
            self.assertEqual(
                ex._resolve_targets(
                    {"$type": "RPG.GameCore.TargetFetchRelationGroupMember", "Relation": "HPParentChild", "MemberType": "Sub"},
                    ctx.clone(modifier_owner_id=enemy_a.name),
                ),
                [enemy_b.name],
            )
            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.RemoveEntityFromRelationGroup",
                        "Relation": "HPParentChild",
                        "Target": {"$type": "RPG.GameCore.TargetAlias", "Alias": enemy_b.name},
                    }
                ],
                ctx,
            )
            self.assertFalse(
                ex.eval_predicate({"$type": "RPG.GameCore.ByRelationGroupType", "Relation": "HPParentChild"}, ctx)
            )

            # 7. TriggerCustomString & RemoveStageAbilityByName
            class _FakeRunner:
                def __init__(self) -> None:
                    self.events: list[str] = []
                    self.state = type("_St", (), {"stage_abilities": ["SynthStageAb"]})()

                def emit_custom_event(self, ev: str) -> None:
                    self.events.append(ev)

            fake_runner = _FakeRunner()
            sim._stage_runner = fake_runner  # type: ignore[attr-defined]
            rt._added_abilities.add(("__LEVEL__", "SynthStageAb"))
            rt.equip_dynamics[("__LEVEL__", "SynthStageAb")] = {123: 1.0}
            me.add_modifier(owner_id="__LEVEL__", caster_id="__LEVEL__", mod_name="MSynth_StageTemp", ability_name="SynthStageAb")
            rt.execute_tasks(
                [
                    {"$type": "RPG.GameCore.TriggerCustomString", "CustomString": {"Value": "CustomWaveDone"}},
                    {"$type": "RPG.GameCore.RemoveStageAbilityByName", "StageAbilityName": {"Value": "SynthStageAb"}},
                ],
                ctx,
            )
            self.assertIn("CustomWaveDone", rt.triggered_custom_strings)
            self.assertEqual(fake_runner.events, ["CustomWaveDone"])
            self.assertNotIn(("__LEVEL__", "SynthStageAb"), rt._added_abilities)
            self.assertNotIn(("__LEVEL__", "SynthStageAb"), rt.equip_dynamics)
            self.assertEqual(me.get_modifiers("__LEVEL__", "MSynth_StageTemp"), [])
            self.assertEqual(fake_runner.state.stage_abilities, [])

            # 8. SwitchByCommandType: 屏蔽常规充能，放行 IgnoreBlock=True，卸载后恢复充能
            blk_mod = me.add_modifier(owner_id=ally_a.name, caster_id=ally_a.name, mod_name="MSynth_BlockSP")
            e_before = ally_a.energy
            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.ModifySP",
                        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
                        "ModifyFunction": "Add",
                        "ModifyValue": {"IsDynamic": False, "FixedValue": {"Value": 15}},
                    },
                    {
                        "$type": "RPG.GameCore.ModifySPNew",
                        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
                        "AddValue": {"IsDynamic": False, "FixedValue": {"Value": 15}},
                    },
                ],
                ctx,
            )
            self.assertAlmostEqual(ally_a.energy, e_before)
            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.ModifySP",
                        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
                        "ModifyFunction": "Set",
                        "ModifyValue": {"IsDynamic": False, "FixedValue": {"Value": 0}},
                        "IgnoreBlock": True,
                    }
                ],
                ctx,
            )
            self.assertAlmostEqual(ally_a.energy, 0.0)
            me.destroy_modifier(blk_mod)  # type: ignore[arg-type]
            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.ModifySP",
                        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
                        "ModifyFunction": "Add",
                        "ModifyValue": {"IsDynamic": False, "FixedValue": {"Value": 15}},
                    }
                ],
                ctx,
            )
            self.assertAlmostEqual(ally_a.energy, 15.0)

            # 9. SetupActionDelayLink: IsInit=True 同步及 Owner ModifyActionDelay 联动跟随
            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.SetupActionDelayLink",
                        "LinkOwner": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
                        "Follower": {"$type": "RPG.GameCore.TargetAlias", "Alias": ally_b.name},
                        "OrderInLink": -1,
                        "IsInit": True,
                    }
                ],
                ctx,
            )
            self.assertLess(ally_b.remaining_av, ally_a.remaining_av)
            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.ModifyActionDelay",
                        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
                        "AddNormalizedValue": {"IsDynamic": False, "FixedValue": {"Value": 0.3}},
                    }
                ],
                ctx,
            )
            self.assertLess(ally_b.remaining_av, ally_a.remaining_av)
            self.assertAlmostEqual(ally_b.remaining_av, ally_a.remaining_av - 1e-4, places=3)

            # 10. SetDynamicValueByTotalHPFromMonsterID (跨多管 phase_max_hps 求和)
            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.SetDynamicValueByTotalHPFromMonsterID",
                        "DynamicKey": "SummonMonsterTotalHP",
                        "MonsterID": {"IsDynamic": False, "FixedValue": {"Value": 88001}},
                    }
                ],
                ctx,
            )
            self.assertAlmostEqual(
                rt.get_dynamic_value(ally_a.name, dotnet_hash("SummonMonsterTotalHP")),
                75000.0,
            )

            # 11. TriggerAnimStateWithMove 按 NormalizedTime 排序执行嵌套 TaskList
            rt.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.TriggerAnimStateWithMove",
                        "EventList": [
                            {
                                "NormalizedTime": {"IsDynamic": False, "FixedValue": {"Value": 0.6}},
                                "TaskList": [
                                    {
                                        "$type": "RPG.GameCore.SetDynamicValue",
                                        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
                                        "DynamicKey": "_anim_order",
                                        "Value": {"IsDynamic": False, "FixedValue": {"Value": 20}},
                                    }
                                ],
                            },
                            {
                                "NormalizedTime": {"IsDynamic": False, "FixedValue": {"Value": 0.2}},
                                "TaskList": [
                                    {
                                        "$type": "RPG.GameCore.SetDynamicValue",
                                        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
                                        "DynamicKey": "_anim_first",
                                        "Value": {"IsDynamic": False, "FixedValue": {"Value": 10}},
                                    },
                                    {
                                        "$type": "RPG.GameCore.SetDynamicValue",
                                        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
                                        "DynamicKey": "_anim_order",
                                        "Value": {"IsDynamic": False, "FixedValue": {"Value": 10}},
                                    },
                                ],
                            },
                        ],
                    }
                ],
                ctx,
            )
            self.assertAlmostEqual(rt.get_dynamic_value(ally_a.name, dotnet_hash("_anim_first")), 10.0)
            self.assertAlmostEqual(rt.get_dynamic_value(ally_a.name, dotnet_hash("_anim_order")), 20.0)
        finally:
            sim._stage_runner = None  # type: ignore[attr-defined]
            for nm in (
                "MSynth_CtrlImmune",
                "MSynth_FreezeDebuff",
                "MSynth_Depart",
                "MSynth_BlockSP",
                "MSynth_WeakPlusRes",
                "MSynth_StageTemp",
            ):
                rt.loader._global_mod_by_name.pop(nm, None)

    def test_break_effect_symmetric_snap(self) -> None:
        """验证 snap_break_effect 在 0.1% 网格 ±1e-4 内对称吸附，超出阈值保持原值。"""
        from simulator.status import snap_break_effect

        # 向上吸附到 0.001 倍数
        self.assertAlmostEqual(snap_break_effect(1.35596), 1.356, places=12)
        self.assertAlmostEqual(snap_break_effect(5.993934), 5.994, places=12)
        self.assertAlmostEqual(snap_break_effect(2.6289904), 2.629, places=12)
        # 向下吸附到 0.001 倍数
        self.assertAlmostEqual(snap_break_effect(3.1810644), 3.181, places=12)
        # 超出 1e-4 阈值不吸附
        self.assertAlmostEqual(snap_break_effect(2.71412), 2.71412, places=12)
        self.assertAlmostEqual(snap_break_effect(3.540134), 3.540134, places=12)
        self.assertAlmostEqual(snap_break_effect(5.0155504), 5.0155504, places=12)

    def test_calculate_stat_break_effect_snap_and_transfer_isolation(self) -> None:
        """验证 BREAK_EFFECT 最终读数吸附，EXCLUDED 转化基准与非 BE 属性均不吸附。"""
        from simulator.status import StatType, StatusTag

        sim, _, ally, _ = _make_sim_with_vm()
        ally.base_break_effect = 1.35596
        ally.base_atk = 1000.0
        ally.base_white_atk = 1000.0
        ally.base_crit_rate = 0.2184800032991916

        # 1) 最终 BREAK_EFFECT 读取吸附为 1.356
        self.assertAlmostEqual(
            sim.status_mgr.calculate_stat(ally.name, ally.base_break_effect, StatType.BREAK_EFFECT),
            1.356,
            places=12,
        )
        # 2) EXCLUDE_FROM_STAT_TRANSFERS (对应 BreakDamageAddedRatioBase) 保留原始值
        self.assertAlmostEqual(
            sim.status_mgr.calculate_stat(
                ally.name,
                ally.base_break_effect,
                StatType.BREAK_EFFECT,
                exclude_tags=(StatusTag.EXCLUDE_FROM_STAT_TRANSFERS,),
            ),
            1.35596,
            places=12,
        )
        # 3) 非 BREAK_EFFECT 属性不触发 0.001 吸附 (4e-5 / 8e-5 均保留)
        self.assertAlmostEqual(
            sim.status_mgr.calculate_stat(ally.name, 0.20304, StatType.ATK_PERCENT),
            0.20304,
            places=12,
        )
        self.assertAlmostEqual(
            sim.status_mgr.calculate_stat(ally.name, ally.base_crit_rate, StatType.CRIT_RATE),
            0.2184800032991916,
            places=12,
        )

    def test_apply_pre_battle_panel_prefers_raw_break_effect_base(self) -> None:
        """验证战前面板同时含吸附展示值与未吸附 Base 时，优先加载未吸附原值，缺失或超差时安全回退。"""
        from simulator.vm.factory import apply_pre_battle_panel

        ent = Entity(name="大丽花", base_speed=96.0)
        # 情况 1: 实机录制panel_stats中 BreakDamageAddedRatio 已吸附(1.356)，而 Base 保留原值(1.3559600173030049)
        apply_pre_battle_panel(
            ent,
            {
                "level": 80,
                "rank": 0,
                "break_effect": 1.3559999999124557,
                "panel_stats": {
                    "MaxHP": 3740.0,
                    "Attack": 2304.0,
                    "Defence": 1490.0,
                    "Speed": 174.372,
                    "BreakDamageAddedRatio": 1.3559999999124557,
                    "BreakDamageAddedRatioBase": 1.3559600173030049,
                },
            },
        )
        self.assertAlmostEqual(ent.base_break_effect, 1.3559600173030049, places=12)

        # 情况 2: 缺少 BreakDamageAddedRatioBase 时回退 BreakDamageAddedRatio / top-level break_effect
        ent_no_base = Entity(name="忘归人", base_speed=102.0)
        apply_pre_battle_panel(
            ent_no_base,
            {
                "level": 80,
                "break_effect": 1.3463200151454657,
                "panel_stats": {
                    "MaxHP": 5066.0,
                    "Attack": 1689.0,
                    "Defence": 1153.0,
                    "Speed": 176.452,
                    "BreakDamageAddedRatio": 1.3463200151454657,
                },
            },
        )
        self.assertAlmostEqual(ent_no_base.base_break_effect, 1.3463200151454657, places=12)

        # 情况 3: Base 与展示值差 >= 1e-3（如战外其它加算未计入 Base）时安全回退展示值
        ent_diff = Entity(name="流萤", base_speed=104.0)
        apply_pre_battle_panel(
            ent_diff,
            {
                "level": 80,
                "break_effect": 2.71412,
                "panel_stats": {
                    "MaxHP": 3209.0,
                    "Attack": 2475.0,
                    "Defence": 1495.0,
                    "Speed": 162.172,
                    "BreakDamageAddedRatio": 2.71412,
                    "BreakDamageAddedRatioBase": 2.55412,
                },
            },
        )
        self.assertAlmostEqual(ent_diff.base_break_effect, 2.71412, places=12)

    def test_reduce_toughness_subtracts_before_hit_before_snapping(self) -> None:
        """验证击破伤害先按 snap=False 汇总并扣除 before_hit 区间增量，再执行 snap_break_effect。"""
        # 场景 A: base=1.75500 + before_hit 临时 +0.00096 (=1.75596，若提前吸附会变成 1.756)，扣除后再吸附应严格等于 1.75500
        sim_a, rt_a, ally_a, enemy_a = _make_sim_with_vm()
        ally_a.base_break_effect = 1.75500
        enemy_a.weaknesses = ["Fire"]
        enemy_a.max_toughness = 30.0
        enemy_a.current_toughness = 10.0
        rt_a.loader._global_mod_by_name["MSynth_TempHitBE"] = {"Stacking": "Multiple"}
        try:
            ctx_a = ExecutionContext(
                runtime=rt_a,
                caster_id=ally_a.name,
                ability_name="TestSynth",
                ability_target_ids=(enemy_a.name,),
            )
            mod_inst = rt_a.modifier_engine.add_modifier(
                owner_id=ally_a.name,
                caster_id=ally_a.name,
                mod_name="MSynth_TempHitBE",
                ability_name="TestSynth",
                ctx=ctx_a,
            )
            self.assertIsNotNone(mod_inst)
            mod_inst.properties["BreakDamageAddedRatio"] = 0.00096
            rt_a.modifier_engine._active_before_hit_order_span = (
                mod_inst._spawn_order,
                mod_inst._spawn_order + 1,
            )
            sim_a.resolver.enqueue(
                ReduceToughnessEffect(
                    attacker=ally_a,
                    target=enemy_a,
                    amount=20.0,
                    element="Fire",
                )
            )
            sim_a.resolver.resolve_all()
        finally:
            rt_a.modifier_engine._active_before_hit_order_span = None
            rt_a.loader._global_mod_by_name.pop("MSynth_TempHitBE", None)
        dmg_a = 100_000.0 - enemy_a.current_hp

        # 场景 B: 纯 base=1.75500 对照组
        sim_b, _, ally_b, enemy_b = _make_sim_with_vm()
        ally_b.base_break_effect = 1.75500
        enemy_b.weaknesses = ["Fire"]
        enemy_b.max_toughness = 30.0
        enemy_b.current_toughness = 10.0
        sim_b.resolver.enqueue(
            ReduceToughnessEffect(attacker=ally_b, target=enemy_b, amount=20.0, element="Fire")
        )
        sim_b.resolver.resolve_all()
        dmg_b = 100_000.0 - enemy_b.current_hp
        self.assertAlmostEqual(dmg_a, dmg_b, places=9)

        # 场景 C: 无 before_hit 时 1.75596 向上吸附为 1.756，伤害严格高于 1.755 对照组
        sim_c, _, ally_c, enemy_c = _make_sim_with_vm()
        ally_c.base_break_effect = 1.75596
        enemy_c.weaknesses = ["Fire"]
        enemy_c.max_toughness = 30.0
        enemy_c.current_toughness = 10.0
        sim_c.resolver.enqueue(
            ReduceToughnessEffect(attacker=ally_c, target=enemy_c, amount=20.0, element="Fire")
        )
        sim_c.resolver.resolve_all()
        dmg_c = 100_000.0 - enemy_c.current_hp
        self.assertGreater(dmg_c, dmg_b)
        self.assertAlmostEqual(dmg_c / dmg_b, (1.0 + 1.756) / (1.0 + 1.755), places=9)


    def test_milestone_1c_node_classification_and_unresolved_trace(self) -> None:
        """Milestone 1C：五项机械占位定性归位、StackCrazyAIBehavior 执行/回退、缺口 fail-fast 与互斥。"""
        from simulator.vm.loader import PRUNABLE_PRESENTATION_TYPES
        from simulator.vm.node_classification import (
            DOCUMENTED_UNIMPLEMENTED_TASK_TYPES,
            KNOWN_NOOP_TASK_TYPES,
            MECHANICAL_GAP_TASK_TYPES,
            NodeCategory,
            UNRESOLVED_OBFUSCATED_TASK_TYPES,
            classify_task_type,
        )

        dispatch = set(TaskExecutor._TASK_DISPATCH.keys())
        gap_keys = set(MECHANICAL_GAP_TASK_TYPES.keys())

        # 1. 非战斗/纯表现归位，且 StackCrazyAIBehavior 转正为真实执行器不裁剪。
        self.assertEqual(IGNORED_MECHANICAL_TASK_STUBS, set())
        self.assertEqual(len(UNRESOLVED_OBFUSCATED_TASK_TYPES), 26)
        self.assertTrue(IGNORED_OBFUSCATED_TASK_STUBS.issubset(UNRESOLVED_OBFUSCATED_TASK_TYPES))
        for promoted in (
            "RPG.GameCore.CharacterChangePhase",
            "RPG.GameCore.SetMonsterEnergyBarState",
            "RPG.GameCore.SummonPartner",
            "PBEMMHIOJBO",
            "OFNAKNBLMHH",
            "OHONOHOIOJA",
            "NGLKHNKNBDC",
            "BALFAPGPFGA",
        ):
            cls = classify_task_type(promoted, dispatch_keys=dispatch)
            self.assertEqual(cls.category, NodeCategory.PRESENTATION, promoted)
            self.assertIn(promoted, PRUNABLE_PRESENTATION_TYPES)

        crazy_cls = classify_task_type("RPG.GameCore.StackCrazyAIBehavior", dispatch_keys=dispatch)
        self.assertEqual(crazy_cls.category, NodeCategory.MECHANICAL_DISPATCH)
        self.assertNotIn("RPG.GameCore.StackCrazyAIBehavior", PRUNABLE_PRESENTATION_TYPES)

        # 1b. StackCrazyAIBehavior 运行时叠加与 Modifier 销毁自动回退。
        _, rt, ally, _ = _make_sim_with_vm()
        rt.loader._global_mod_by_name["MSynth_CrazyAI"] = {
            "_CallbackList": [
                {
                    "Event": "OnStack",
                    "CallbackConfig": [
                        {
                            "$type": "RPG.GameCore.StackCrazyAIBehavior",
                            "CrazyAIBehaviorPriority": "NoUltra",
                            "ValidTypes": ["Normal", "Skill"],
                        }
                    ],
                }
            ]
        }
        try:
            mod = rt.modifier_engine.add_modifier(
                owner_id=ally.name,
                caster_id=ally.name,
                mod_name="MSynth_CrazyAI",
                ability_name="Test1CCrazy",
            )
            self.assertEqual(
                getattr(ally, "_crazy_ai_behaviors", []),
                [("NoUltra", ("Normal", "Skill"))],
            )
            rt.modifier_engine.destroy_modifier(mod)
            self.assertEqual(getattr(ally, "_crazy_ai_behaviors", []), [])
        finally:
            rt.loader._global_mod_by_name.pop("MSynth_CrazyAI", None)

        # 2. 机械缺口已于 Batch 2 全部转正；保留 MECHANICAL_GAP_TASK_TYPES + strict=True fail-fast 门禁。
        self.assertEqual(MECHANICAL_GAP_TASK_TYPES, {})
        for promoted_gap in ("RPG.GameCore.ChangeCharacterRowData", "RPG.GameCore.ConstructBodyPart"):
            cls_gap = classify_task_type(promoted_gap, dispatch_keys=dispatch)
            self.assertEqual(cls_gap.category, NodeCategory.MECHANICAL_DISPATCH)
            self.assertIn(promoted_gap, dispatch)
            self.assertNotIn(promoted_gap, PRUNABLE_PRESENTATION_TYPES)

        ctx = ExecutionContext(runtime=rt, caster_id=ally.name, ability_name="Test1CGap")
        synth_gap = "RPG.GameCore._SyntheticGapForTest"
        MECHANICAL_GAP_TASK_TYPES[synth_gap] = "synthetic gap for strict fail-fast check"
        try:
            with self.assertRaisesRegex(NotImplementedError, "已知机械缺口"):
                rt.execute_tasks([{"$type": synth_gap}], ctx)
            prev_strict = rt.executor.strict
            rt.executor.strict = False
            try:
                rt.execute_tasks([{"$type": synth_gap}], ctx)
            finally:
                rt.executor.strict = prev_strict
        finally:
            MECHANICAL_GAP_TASK_TYPES.pop(synth_gap, None)

        # 3. 未定性混淆节点必须是显式 no-op，绝不进入表现层裁剪表。
        for unresolved in ("NKLOMENKLHK", "MBFDBNPKBBM", "NIDNKHHNCDD"):
            self.assertIn(unresolved, UNRESOLVED_OBFUSCATED_TASK_TYPES)
            self.assertEqual(
                classify_task_type(unresolved, dispatch_keys=dispatch).category,
                NodeCategory.UNRESOLVED_OBFUSCATED,
            )
            self.assertNotIn(unresolved, PRUNABLE_PRESENTATION_TYPES)
            self.assertNotIn(unresolved, dispatch)

        # 4. 全集合严格互斥校验。
        self.assertEqual(KNOWN_NOOP_TASK_TYPES, UNRESOLVED_OBFUSCATED_TASK_TYPES)
        self.assertEqual(DOCUMENTED_UNIMPLEMENTED_TASK_TYPES, gap_keys | UNRESOLVED_OBFUSCATED_TASK_TYPES)
        self.assertEqual(gap_keys & PRUNABLE_PRESENTATION_TYPES, set())
        self.assertEqual(gap_keys & ALL_SAFE_PRUNABLE_TYPES, set())
        self.assertEqual(gap_keys & UNRESOLVED_OBFUSCATED_TASK_TYPES, set())
        self.assertEqual(UNRESOLVED_OBFUSCATED_TASK_TYPES & ALL_SAFE_PRUNABLE_TYPES, set())
        self.assertEqual(KNOWN_NOOP_TASK_TYPES & dispatch, set())
        self.assertEqual(DOCUMENTED_UNIMPLEMENTED_TASK_TYPES & dispatch, set())
        self.assertEqual(
            classify_task_type("RPG.GameCore.NonExistentTestTask", dispatch_keys=dispatch).category,
            NodeCategory.UNKNOWN,
        )

        # 5. 纯表现节点加载期裁剪，机械节点（含 StackCrazyAIBehavior）保留。
        pruned = prune_task_list(
            [
                {"$type": "RPG.GameCore.CharacterChangePhase", "PhaseName": "Phase2"},
                {"$type": "PBEMMHIOJBO", "ECNKCCNJNPJ": "Gilgamesh_PowerUp"},
                {"$type": "RPG.GameCore.StackCrazyAIBehavior", "CrazyAIBehaviorPriority": "NoUltra"},
                {"$type": "RPG.GameCore.SetMonsterPhase"},
            ]
        )
        self.assertEqual(
            [t["$type"] for t in pruned],
            ["RPG.GameCore.StackCrazyAIBehavior", "RPG.GameCore.SetMonsterPhase"],
        )

    def test_milestone_1c_batch2_change_character_row_data_and_construct_body_part(self) -> None:
        """Milestone 1C Batch 2：ChangeCharacterRowData 行覆盖/重播 与 ConstructBodyPart/PartEntity{n}/TargetMapPartEntity。"""
        sim, rt, ally, enemy = _make_sim_with_vm()
        rt.loader.ensure_ability_index()
        h_p0 = dotnet_hash("Skill03_Param0")
        h_p4 = dotnet_hash("Skill03_Param4")
        spec = CompiledCharacterSpec(
            unit_id=1407,
            is_servant=False,
            config={
                "DynamicValues": {
                    "Floats": {
                        str(h_p0): {"ReadInfo": {"Type": "SkillParam", "TriggerKey": "Skill03", "Index": 0}},
                        str(h_p4): {"ReadInfo": {"Type": "SkillParam", "TriggerKey": "Skill03", "Index": 4}},
                    }
                }
            },
            abilities={},
            global_modifiers={},
            global_templates={},
            skill_levels={140703: 10},
            dynamic_floats={h_p0: 100.0, h_p4: 0.0},
        )
        rt.register_character(ally.name, spec)
        ctx = ExecutionContext(runtime=rt, caster_id=ally.name, ability_name="TestRowData")

        # 1. ChangeCharacterRowData: SPNeedSet + 1-based ParamList ("1" -> 0, "5" -> 4)
        rt.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.ChangeCharacterRowData",
                    "TargetType": {"Alias": "Caster"},
                    "SPNeedSet": {"IsDynamic": False, "FixedValue": {"Value": 12}},
                    "Skills": [
                        {
                            "TriggerKey": "Skill03",
                            "SPNeedSet": {"IsDynamic": False, "FixedValue": {"Value": 12}},
                            "ParamList": {
                                "1": {"IsDynamic": False, "FixedValue": {"Value": 222.0}},
                                "5": {"IsDynamic": False, "FixedValue": {"Value": 0.34}},
                            },
                        }
                    ],
                },
                {
                    "$type": "RPG.GameCore.SetDynamicValueBySkillProperty",
                    "ReadTargetType": {"Alias": "Caster"},
                    "SkillTriggerKey": "Skill03",
                    "PropertyType": "SPNeed",
                    "DynamicKey": "_row_sp_need",
                },
            ],
            ctx,
        )
        self.assertAlmostEqual(ally.max_energy, 12.0)
        self.assertAlmostEqual(rt.get_dynamic_value(ally.name, h_p0), 222.0)
        self.assertAlmostEqual(rt.get_dynamic_value(ally.name, h_p4), 0.34)
        self.assertAlmostEqual(rt.get_dynamic_value(ally.name, dotnet_hash("_row_sp_need")), 12.0)

        # AddBattleExtraPropertyAddition 重算技能等级后，ChangeCharacterRowData 覆盖仍保持生效
        rt.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.AddBattleExtraPropertyAddition",
                    "PropertyAdditionList": [
                        {
                            "PropertyName": "AvatarExtraSkillLevel",
                            "Value": {"IsDynamic": False, "FixedValue": {"Value": -1}},
                            "CharacterConfigIDFilter": [1407],
                            "SkillTriggerKeyList": ["Skill03"],
                        }
                    ],
                }
            ],
            ctx,
        )
        self.assertAlmostEqual(rt.get_dynamic_value(ally.name, h_p0), 222.0)
        self.assertAlmostEqual(rt.get_dynamic_value(ally.name, h_p4), 0.34)

        # 2. ConstructBodyPart + PartEntity0/1/2/3 + AllPartEntity + TargetMapPartEntity + RemovePartReplaceWithOwner
        ctx_e = ExecutionContext(runtime=rt, caster_id=enemy.name, ability_name="TestBodyParts")
        rt.execute_tasks(
            [
                {"$type": "RPG.GameCore.ConstructBodyPart", "PartName": "R_Hand", "MonsterID": {"IsDynamic": False, "FixedValue": {"Value": 0}}, "TeamLocationOffset": -3},
                {"$type": "RPG.GameCore.ConstructBodyPart", "PartName": "Middle", "MonsterID": {"IsDynamic": False, "FixedValue": {"Value": 0}}, "IdentifyType": 2, "TeamLocationOffset": -2},
                {"$type": "RPG.GameCore.ConstructBodyPart", "PartName": "L_Hand", "MonsterID": {"IsDynamic": False, "FixedValue": {"Value": 0}}, "IdentifyType": 3, "TeamLocationOffset": -1},
            ],
            ctx_e,
        )
        ex = rt.executor
        self.assertTrue(ex.eval_predicate({"$type": "RPG.GameCore.ByIsBodyPartOwner", "TargetType": {"Alias": "Caster"}}, ctx_e))
        self.assertEqual(ex._resolve_targets({"$type": "RPG.GameCore.TargetAlias", "Alias": "PartEntity0"}, ctx_e), [enemy.name])
        p1 = ex._resolve_targets({"$type": "RPG.GameCore.TargetAlias", "Alias": "PartEntity1"}, ctx_e)
        p2 = ex._resolve_targets({"$type": "RPG.GameCore.TargetAlias", "Alias": "PartEntity2"}, ctx_e)
        p3 = ex._resolve_targets({"$type": "RPG.GameCore.TargetAlias", "Alias": "PartEntity3"}, ctx_e)
        self.assertEqual(len(p1), 1)
        self.assertEqual(len(p2), 1)
        self.assertEqual(len(p3), 1)
        self.assertNotEqual(p1[0], p2[0])
        self.assertNotEqual(p2[0], p3[0])
        for pa in ("PartEntity1", "PartEntity2", "PartEntity3"):
            self.assertTrue(ex.eval_predicate({"$type": "RPG.GameCore.ByIsBodyPart", "TargetType": {"Alias": pa}}, ctx_e))
        self.assertEqual(
            ex._resolve_targets({"$type": "RPG.GameCore.TargetAlias", "Alias": "AllPartEntity"}, ctx_e),
            [p1[0], p2[0], p3[0]],
        )
        self.assertEqual(
            ex._resolve_targets(
                {
                    "$type": "RPG.GameCore.TargetSequence",
                    "Sequence": [
                        {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
                        {"$type": "RPG.GameCore.TargetMapPartEntity", "PartID": 2},
                    ],
                },
                ctx_e,
            ),
            p2,
        )
        self.assertEqual(
            ex._resolve_targets(
                {
                    "$type": "RPG.GameCore.TargetAlias",
                    "Alias": "AllPartEntity.RemovePartReplaceWithOwner",
                },
                ctx_e,
            ),
            [enemy.name],
        )
        enemy_order = [e.name for e in sim.entities if e.is_enemy]
        self.assertEqual(enemy_order, [p1[0], p2[0], p3[0], enemy.name])

    def test_damage_tag_crit_damage_split_reduce_and_by_defence(self) -> None:
        """验证 OnAttackerPrepareDamageData / DamageTag / Attacker_CriticalDamage / 友方分摊减伤 / ExtraFormulaType ByDefence。"""
        from simulator.events import DamageAppliedEvent

        # 1. OnAttackerPrepareDamageData + ByCompareDamageTag + Attacker_CriticalDamage
        sim, rt, ally, enemy = _make_sim_with_vm()
        rt.loader.ensure_ability_index()
        ally.base_crit_rate = 1.0
        dmgs = []
        sim.event_bus.subscribe(DamageAppliedEvent, lambda e: dmgs.append(e))
        rt.loader._global_mod_by_name["MSynth_TagCritBuff"] = {
            "_CallbackList": [
                {
                    "Event": "OnAttackerPrepareDamageData",
                    "CallbackConfig": [
                        {
                            "$type": "RPG.GameCore.PredicateTaskList",
                            "Predicate": {"$type": "RPG.GameCore.ByCompareDamageTag", "DamageTagList": [34]},
                            "SuccessTaskList": [
                                {
                                    "$type": "RPG.GameCore.SetDynamicValue",
                                    "TargetType": {"Alias": "Caster"},
                                    "DynamicKey": "_prep_tag_seen",
                                    "Value": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                                }
                            ],
                        }
                    ],
                },
                {
                    "Event": "OnBeforeHit",
                    "CallbackConfig": [
                        {
                            "$type": "RPG.GameCore.PredicateTaskList",
                            "Predicate": {"$type": "RPG.GameCore.ByCompareDamageTag", "DamageTagList": [34]},
                            "SuccessTaskList": [
                                {
                                    "$type": "RPG.GameCore.ModifyDamageData",
                                    "Attacker_CriticalDamage": {"IsDynamic": False, "FixedValue": {"Value": 1.0}},
                                }
                            ],
                        }
                    ],
                },
            ]
        }
        try:
            ctx = ExecutionContext(runtime=rt, caster_id=ally.name, ability_name="TestTagCrit", ability_target_ids=(enemy.name,))
            atk_task = {
                "$type": "RPG.GameCore.DamageByAttackProperty",
                "TargetType": {"Alias": "AbilityTargetEntity"},
                "AttackProperty": {
                    "DamageType": {"DamageType": "Physical"},
                    "DamagePercentage": {"IsDynamic": False, "FixedValue": {"Value": 1.0}},
                    "DamageTag": [34],
                    "AttackType": "Pursued",
                },
            }
            rt.execute_tasks([atk_task], ctx)
            base_crit_dmg = dmgs[-1].damage
            rt.modifier_engine.add_modifier(owner_id=ally.name, caster_id=ally.name, mod_name="MSynth_TagCritBuff", ability_name="TestTagCrit", ctx=ctx)
            rt.execute_tasks([atk_task], ctx)
            buffed_crit_dmg = dmgs[-1].damage
            self.assertAlmostEqual(rt.get_dynamic_value(ally.name, dotnet_hash("_prep_tag_seen")), 1.0)
            self.assertAlmostEqual(buffed_crit_dmg / base_crit_dmg, 3.5 / 2.5, places=9)
        finally:
            rt.loader._global_mod_by_name.pop("MSynth_TagCritBuff", None)

        # 2. Ally OnBeforeBeingHitAll + HitDamageSplit + split target AllDamageReduce
        ally_b = Entity(name="队友B", base_speed=100.0, base_atk=1000.0, base_def=ally.base_def, max_hp=5000.0, current_hp=5000.0)
        sim2 = TurnSimulator(entities=[ally, ally_b, enemy], use_techniques=False, auto_ult=False)
        rt2 = VMRuntime(sim2)
        sim2.vm_runtime = rt2
        ally.current_hp = 5000.0
        ally.base_crit_rate = 0.0
        rt2.loader._global_mod_by_name["MSynth_AllySplit"] = {
            "_CallbackList": [
                {
                    "Event": "OnBeforeBeingHitAll",
                    "CallbackConfig": [
                        {
                            "$type": "RPG.GameCore.HitDamageSplit",
                            "SplitTarget": {"Alias": ally_b.name},
                            "SelfSplitRatio": {"IsDynamic": False, "FixedValue": {"Value": 0.6}},
                            "TargetSplitRatio": {"IsDynamic": False, "FixedValue": {"Value": 0.4}},
                        }
                    ],
                }
            ]
        }
        rt2.loader._global_mod_by_name["MSynth_DmgRed"] = {"_CallbackList": [{"Event": "OnStack", "CallbackConfig": [{"$type": "RPG.GameCore.StackProperty", "TargetType": {"Alias": "ModifierOwnerEntity"}, "Property": "AllDamageReduce", "PropertyValue": {"IsDynamic": False, "FixedValue": {"Value": 0.2}}}]}]}
        try:
            ctx2 = ExecutionContext(runtime=rt2, caster_id=ally.name, ability_name="TestSplit")
            rt2.modifier_engine.add_modifier(owner_id=ally.name, caster_id=ally.name, mod_name="MSynth_AllySplit", ability_name="TestSplit", ctx=ctx2)
            rt2.modifier_engine.add_modifier(owner_id=ally_b.name, caster_id=ally_b.name, mod_name="MSynth_DmgRed", ability_name="TestSplit", ctx=ctx2)
            ctx_e2 = ExecutionContext(runtime=rt2, caster_id=enemy.name, ability_name="EnemyHit", ability_target_ids=(ally.name,))
            rt2.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.DamageByAttackProperty",
                        "TargetType": {"Alias": "AbilityTargetEntity"},
                        "AttackProperty": {"DamageType": {"DamageType": "Fire"}, "DamagePercentage": {"IsDynamic": False, "FixedValue": {"Value": 1.0}}, "AttackType": "Normal"},
                    }
                ],
                ctx_e2,
            )
            lost_a = 5000.0 - ally.current_hp
            lost_b = 5000.0 - ally_b.current_hp
            self.assertGreater(lost_a, 0.0)
            self.assertAlmostEqual(lost_b / lost_a, (0.4 * 0.8) / 0.6, places=9)
        finally:
            rt2.loader._global_mod_by_name.pop("MSynth_AllySplit", None)
            rt2.loader._global_mod_by_name.pop("MSynth_DmgRed", None)

        # 3. ExtraFormulaType: "ByDefence"
        sim3, rt3, ally3, enemy3 = _make_sim_with_vm()
        ally3.base_crit_rate = 0.0
        ally3.base_def = 2000.0
        ally3.base_atk = 1000.0
        dmgs3 = []
        sim3.event_bus.subscribe(DamageAppliedEvent, lambda e: dmgs3.append(e))
        ctx3 = ExecutionContext(runtime=rt3, caster_id=ally3.name, ability_name="TestByDef", ability_target_ids=(enemy3.name,))
        rt3.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.DamageByAttackProperty",
                    "TargetType": {"Alias": "AbilityTargetEntity"},
                    "AttackProperty": {
                        "DamageType": {"DamageType": "Ice"},
                        "DamagePercentage": {"IsDynamic": False, "FixedValue": {"Value": 0.5}},
                        "ExtraFormulaType": "ByDefence",
                        "ExtraDamagePercentage": {"IsDynamic": False, "FixedValue": {"Value": 1.0}},
                        "AttackType": "Normal",
                    },
                }
            ],
            ctx3,
        )
        # Base = 1000*0.5 + 2000*1.0 = 2500
        self.assertAlmostEqual(dmgs3[-1].breakdown.base_dmg, 2500.0, places=6)

    def test_frozen_phase1_convert_refresh_turn_end_and_disabled_traces(self) -> None:
        """验证 Frozen Phase1 冻结附加直伤/0.5 行动延迟、*Convert 非递归刷新、TurnEnd 过期不漏跳过、SetActionDelay 叠加、敌方自伤后置以及 disabled_traces。"""
        from simulator.damage import DamageType
        from simulator.events import DamageAppliedEvent, TurnBeginEvent

        # 1. MCommon_CTRL_Frozen OnPhase1: non-crit Additional damage + default 0.5 ModifyCurrentSkillDelayCost
        sim, rt, ally, enemy = _make_sim_with_vm()
        rt.loader.ensure_ability_index()
        ally.base_crit_rate = 1.0
        dmgs = []
        sim.event_bus.subscribe(DamageAppliedEvent, lambda e: dmgs.append(e))
        ctx_frz = ExecutionContext(runtime=rt, caster_id=ally.name, ability_name="TestFreeze")
        mod_frz = rt.modifier_engine.add_modifier(
            owner_id=enemy.name,
            caster_id=ally.name,
            mod_name="MCommon_CTRL_Frozen",
            ability_name="TestFreeze",
            life_time=1,
            resolved_dynamics={1847111574: 0.5, 1136577993: 0.0},
            ctx=ctx_frz,
        )
        self.assertIsNotNone(mod_frz)
        sim._current_turn_entity = enemy
        rt.on_turn_begin(TurnBeginEvent(av=50.0, cycle=0, actor_id=enemy.name, actor_name=enemy.name, turn_id=1, speed=enemy.speed))
        self.assertEqual(len(dmgs), 1)
        self.assertFalse(dmgs[0].is_crit)
        self.assertEqual(dmgs[0].damage_type, DamageType.ADDITIONAL)
        self.assertAlmostEqual(sim._pending_turn_reset_distance, 5000.0, places=6)

        # 2. *Convert (HPConvert) OnStack refresh uses deferred snapshot (no recursive self-conversion)
        rt.loader._global_mod_by_name["MSynth_HPConv"] = {
            "Stacking": "ReplaceByCaster",
            "_CallbackList": [
                {
                    "Event": "OnStack",
                    "CallbackConfig": [
                        {"$type": "RPG.GameCore.SetDynamicValueByProperty", "DynamicKey": "_mh", "ReadTargetType": {"Alias": "Caster"}, "Value": "MaxHP"},
                        {"$type": "RPG.GameCore.SetDynamicValueByProperty", "DynamicKey": "_hc", "ReadTargetType": {"Alias": "Caster"}, "Value": "HPConvert"},
                        {
                            "$type": "RPG.GameCore.StackProperty",
                            "TargetType": {"Alias": "ModifierOwnerEntity"},
                            "Property": "HPConvert",
                            "PropertyValue": {
                                "IsDynamic": True,
                                "PostfixExpr": {
                                    "OpCodes": base64.b64encode(bytes([1, 0, 1, 1, 3, 0, 0, 4, 17])).decode("ascii"),
                                    "FixedValues": [{"Value": 0.1}],
                                    "DynamicHashes": [dotnet_hash("_mh"), dotnet_hash("_hc")],
                                },
                            },
                        },
                    ],
                }
            ],
        }
        try:
            ctx_hc = ExecutionContext(runtime=rt, caster_id=ally.name, ability_name="TestHPConv")
            rt.modifier_engine.add_modifier(owner_id=ally.name, caster_id=ally.name, mod_name="MSynth_HPConv", ability_name="TestHPConv", ctx=ctx_hc)
            self.assertAlmostEqual(rt.modifier_engine.get_entity_property(ally.name, "HPConvert"), 500.0, places=6)
            rt.modifier_engine.add_modifier(owner_id=ally.name, caster_id=ally.name, mod_name="MSynth_HPConv", ability_name="TestHPConv", ctx=ctx_hc)
            self.assertAlmostEqual(rt.modifier_engine.get_entity_property(ally.name, "HPConvert"), 500.0, places=6)
        finally:
            rt.loader._global_mod_by_name.pop("MSynth_HPConv", None)

        # 3. TurnEnd expiry callback adding a 1-turn TurnEnd modifier does not leak into _skip_turn_end_uids + SetActionDelay stacks with TurnEnd reset
        sim2, rt2, ally2, enemy2 = _make_sim_with_vm()
        rt2.loader._global_mod_by_name["MSynth_PostExpiry"] = {"Stacking": "Replace"}
        rt2.loader._global_mod_by_name["MSynth_ExpiringTrigger"] = {
            "_CallbackList": [
                {
                    "Event": "OnDestroy",
                    "CallbackConfig": [
                        {"$type": "RPG.GameCore.AddModifier", "TargetType": {"Alias": "ModifierOwnerEntity"}, "ModifierName": "MSynth_PostExpiry", "LifeTime": {"IsDynamic": False, "FixedValue": {"Value": 1}}}
                    ],
                }
            ]
        }
        try:
            ctx_t = ExecutionContext(runtime=rt2, caster_id=ally2.name, ability_name="TestTurnEnd")
            rt2.modifier_engine.add_modifier(owner_id=enemy2.name, caster_id=ally2.name, mod_name="MSynth_ExpiringTrigger", ability_name="TestTurnEnd", life_time=1, ctx=ctx_t)
            sim2._current_turn_entity = enemy2
            sim2._turn_id = 5
            rt2.modifier_engine.tick_life_step("TurnEnd", enemy2.name)
            self.assertTrue(rt2.modifier_engine.has_modifier(enemy2.name, "MSynth_PostExpiry"))
            sim2._turn_id = 6
            rt2.modifier_engine.tick_life_step("TurnEnd", enemy2.name)
            self.assertFalse(rt2.modifier_engine.has_modifier(enemy2.name, "MSynth_PostExpiry"))

            enemy2.distance_remaining = 0.0
            sim2._current_turn_entity = enemy2
            rt2.execute_tasks(
                [{"$type": "RPG.GameCore.SetActionDelay", "TargetType": {"Alias": "Caster"}, "NormalizedValue": {"IsDynamic": False, "FixedValue": {"Value": 1.0}}}],
                ExecutionContext(runtime=rt2, caster_id=enemy2.name, ability_name="TestSetDelay"),
            )
            sim2._end_current_turn(enemy2)
            self.assertAlmostEqual(enemy2.distance_remaining, 20000.0, places=6)
        finally:
            rt2.loader._global_mod_by_name.pop("MSynth_PostExpiry", None)
            rt2.loader._global_mod_by_name.pop("MSynth_ExpiringTrigger", None)

        # 4. is_enemy_self_base_dmg dispatches OnAfterBeingAttacked
        sim3, rt3, _, enemy3 = _make_sim_with_vm()
        rt3.loader._global_mod_by_name["MSynth_EnemyHitCount"] = {
            "_CallbackList": [
                {
                    "Event": "OnAfterBeingAttacked",
                    "CallbackConfig": [
                        {"$type": "RPG.GameCore.SetDynamicValueByAddValue", "TargetType": {"Alias": "ModifierOwnerEntity"}, "Key": "_self_base_hits", "AddValue": {"IsDynamic": False, "FixedValue": {"Value": 1}}}
                    ],
                }
            ]
        }
        try:
            ctx_e3 = ExecutionContext(runtime=rt3, caster_id=enemy3.name, ability_name="TestSelfBaseDmg")
            mod_e3 = rt3.modifier_engine.add_modifier(owner_id=enemy3.name, caster_id=enemy3.name, mod_name="MSynth_EnemyHitCount", ability_name="TestSelfBaseDmg", ctx=ctx_e3)
            rt3.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.DamageByAttackProperty",
                        "TargetType": {"Alias": "Caster"},
                        "AttackProperty": {
                            "DamageType": {"DamageType": "Fire"},
                            "FormulaType": "ByMaxHP",
                            "DamagePercentage": {"IsDynamic": False, "FixedValue": {"Value": 0.1}},
                            "FinalFormulaType": "ByBaseDamage",
                            "AttackType": "Normal",
                        },
                    }
                ],
                ctx_e3,
            )
            self.assertAlmostEqual(rt3.get_dynamic_value(enemy3.name, dotnet_hash("_self_base_hits")), 1.0, places=6)
            ctx_e3_mod = ExecutionContext(runtime=rt3, caster_id=enemy3.name, ability_name="TestSelfBaseDmgMod", modifier_instance=mod_e3)
            rt3.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.DamageByAttackProperty",
                        "TargetType": {"Alias": "Caster"},
                        "AttackProperty": {
                            "DamageType": {"DamageType": "Fire"},
                            "FormulaType": "ByMaxHP",
                            "DamagePercentage": {"IsDynamic": False, "FixedValue": {"Value": 0.1}},
                            "FinalFormulaType": "ByBaseDamage",
                            "AttackType": "Pursued",
                        },
                    }
                ],
                ctx_e3_mod,
            )
            self.assertAlmostEqual(rt3.get_dynamic_value(enemy3.name, dotnet_hash("_self_base_hits")), 1.0, places=6)
        finally:
            rt3.loader._global_mod_by_name.pop("MSynth_EnemyHitCount", None)

        # 5. disabled_traces + BySkillPointActivated + resolve_avatar_dynamic_floats
        sim4, rt4, ally4, _ = _make_sim_with_vm()
        rt4.loader.ensure_ability_index()
        spec_dt = CompiledCharacterSpec(
            unit_id=1104,
            is_servant=False,
            config={},
            abilities={},
            global_modifiers={},
            global_templates={},
            skill_levels={},
            dynamic_floats={},
            disabled_traces=frozenset({"PointB3"}),
        )
        rt4.register_character(ally4.name, spec_dt)
        ctx_dt = ExecutionContext(runtime=rt4, caster_id=ally4.name, ability_name="TestDisabledTrace")
        self.assertFalse(rt4.executor.eval_predicate({"$type": "RPG.GameCore.BySkillPointActivated", "PointTriggerKey": "PointB3"}, ctx_dt))
        self.assertTrue(rt4.executor.eval_predicate({"$type": "RPG.GameCore.BySkillPointActivated", "PointTriggerKey": "PointB2"}, ctx_dt))
        h_b3 = dotnet_hash("PointB3_Val")
        cfg_b3 = {"DynamicValues": {"Floats": {str(h_b3): {"ReadInfo": {"Type": "SkillTreeParam", "TriggerKey": "PointB3", "Index": 0}}}}}
        floats_enabled = rt4.loader.resolve_avatar_dynamic_floats(1104, cfg_b3)
        floats_disabled = rt4.loader.resolve_avatar_dynamic_floats(1104, cfg_b3, disabled_traces=("PointB3",))
        self.assertGreater(floats_enabled[h_b3], 0.0)
        self.assertEqual(floats_disabled[h_b3], 0.0)

    def test_shield_stack_team_weakness_offpath_lc_and_callback_order(self) -> None:
        """验证 StackShield、AddWeakByTeamAttackType/AbilityAttackTargetList、跨命途光锥拦截、OnListenBeforeAttack 与行迹优先挂载。"""
        # 1. InitShield / StackShield / RemoveShield 受 ShieldAddedRatio 缩放与显式 TargetType 控制
        _, rt1, ally1, _ = _make_sim_with_vm()
        rt1.loader._global_mod_by_name["MSynth_ShieldAdded"] = {
            "_CallbackList": [
                {
                    "Event": "OnStack",
                    "CallbackConfig": [
                        {
                            "$type": "RPG.GameCore.StackProperty",
                            "TargetType": {"Alias": "ModifierOwnerEntity"},
                            "Property": "ShieldAddedRatio",
                            "PropertyValue": {"IsDynamic": False, "FixedValue": {"Value": 0.25}},
                        }
                    ],
                }
            ]
        }
        rt1.loader._global_mod_by_name["MSynth_StackShieldMod"] = {
            "_CallbackList": [
                {
                    "Event": "OnCreate",
                    "CallbackConfig": [
                        {
                            "$type": "RPG.GameCore.InitShield",
                            "TargetType": {"Alias": "ModifierOwnerEntity"},
                            "ShieldValue": {"IsDynamic": False, "FixedValue": {"Value": 100.0}},
                        }
                    ],
                }
            ]
        }
        try:
            ctx1 = ExecutionContext(runtime=rt1, caster_id=ally1.name, ability_name="TestShield")
            rt1.modifier_engine.add_modifier(owner_id=ally1.name, caster_id=ally1.name, mod_name="MSynth_ShieldAdded", ability_name="TestShield", ctx=ctx1)
            mod1 = rt1.modifier_engine.add_modifier(owner_id=ally1.name, caster_id=ally1.name, mod_name="MSynth_StackShieldMod", ability_name="TestShield", ctx=ctx1)
            self.assertAlmostEqual(ally1.shield, 125.0, places=6)
            ctx1_mod = ExecutionContext(
                runtime=rt1,
                caster_id=ally1.name,
                ability_name="TestShield",
                modifier_owner_id=ally1.name,
                modifier_instance=mod1,
            )
            rt1.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.StackShield",
                        "TargetType": {"Alias": "ModifierOwnerEntity"},
                        "StackValue": {"IsDynamic": False, "FixedValue": {"Value": 80.0}},
                        "MaxStack": {"IsDynamic": False, "FixedValue": {"Value": 140.0}},
                    }
                ],
                ctx1_mod,
            )
            # 125 + 80*1.25 = 225 -> capped at 140*1.25 = 175
            self.assertAlmostEqual(ally1.shield, 175.0, places=6)
            rt1.execute_tasks(
                [{"$type": "RPG.GameCore.RemoveShield", "TargetType": {"Alias": "ModifierOwnerEntity"}}],
                ctx1_mod,
            )
            self.assertAlmostEqual(ally1.shield, 0.0, places=6)
        finally:
            rt1.loader._global_mod_by_name.pop("MSynth_ShieldAdded", None)
            rt1.loader._global_mod_by_name.pop("MSynth_StackShieldMod", None)

        # 2. AddWeakByTeamAttackType + AbilityAttackTargetList
        _, rt2, ally2, enemy2 = _make_sim_with_vm()
        ally2.element = "Imaginary"
        rt2.loader._global_mod_by_name["MSynth_TeamWeak"] = {
            "_CallbackList": [
                {
                    "Event": "OnCreate",
                    "CallbackConfig": [
                        {
                            "$type": "RPG.GameCore.AddWeakByTeamAttackType",
                            "TargetType": {"Alias": "ModifierOwnerEntity"},
                            "AddWeakCountMax": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                            "ResistanceDeltaValue": {"IsDynamic": False, "FixedValue": {"Value": -0.2}},
                            "ReturnWeakType": ["_added_weak_mask"],
                        }
                    ],
                }
            ]
        }
        try:
            ctx2 = ExecutionContext(runtime=rt2, caster_id=ally2.name, ability_name="TestTeamWeak", attack_target_ids=(enemy2.name,))
            self.assertEqual(rt2.executor._resolve_targets({"Alias": "AbilityAttackTargetList"}, ctx2), [enemy2.name])
            rt2.modifier_engine.add_modifier(owner_id=enemy2.name, caster_id=ally2.name, mod_name="MSynth_TeamWeak", ability_name="TestTeamWeak", ctx=ctx2)
            self.assertIn("Imaginary", enemy2.weaknesses)
            self.assertGreater(rt2.get_dynamic_value(ally2.name, dotnet_hash("_added_weak_mask")), 0.0)
        finally:
            rt2.loader._global_mod_by_name.pop("MSynth_TeamWeak", None)

        # 3. Off-path Light Cone guard (AvatarBaseType mismatch skips mounting LC ability)
        _, rt_lc, ally_lc, _ = _make_sim_with_vm()
        rt_lc.loader.ensure_ability_index()
        rt_lc.register_character(
            ally_lc.name,
            CompiledCharacterSpec(
                unit_id=1004,
                is_servant=False,
                config={},
                abilities={},
                global_modifiers={},
                global_templates={},
                skill_levels={},
                dynamic_floats={},
            ),
        )
        lc_mismatch = ConfigAbilityLightConeAdapter(ally_lc.name, 23002, port=rt_lc.sim.port, superimposition=1)
        lc_mismatch.on_battle_start()
        self.assertNotIn((ally_lc.name, "Ability23002"), rt_lc.equip_dynamics)
        lc_match = ConfigAbilityLightConeAdapter(ally_lc.name, 23004, port=rt_lc.sim.port, superimposition=1)
        lc_match.on_battle_start()
        self.assertIn((ally_lc.name, "Ability23004"), rt_lc.equip_dynamics)

        # 4. OnListenBeforeAttack param_entity2_id + pre-stack hit-0 DMG% snapshot + 6. is_modifier_pursued recursion guard
        from simulator.damage import DamageType

        ally4 = Entity(name="攻击方", base_speed=100.0, base_atk=1000.0, max_hp=5000.0, current_hp=5000.0, base_crit_rate=0.0, base_crit_dmg=0.50)
        enemy4a = Entity(name="木桩甲", base_speed=90.0, base_atk=500.0, max_hp=100_000.0, current_hp=100_000.0, level=80, is_enemy=True, weaknesses=["Physical"])
        enemy4b = Entity(name="木桩乙", base_speed=90.0, base_atk=500.0, max_hp=100_000.0, current_hp=100_000.0, level=80, is_enemy=True, weaknesses=["Physical"])
        sim4 = TurnSimulator(entities=[ally4, enemy4a, enemy4b], use_techniques=False, auto_ult=False)
        rt4 = VMRuntime(sim4)
        sim4.vm_runtime = rt4
        dmgs4 = []
        sim4.event_bus.subscribe(DamageAppliedEvent, dmgs4.append)
        rt4.loader._global_mod_by_name["MSynth_LBA_AttackerBoost"] = {
            "_CallbackList": [
                {
                    "Event": "OnStack",
                    "CallbackConfig": [
                        {"$type": "RPG.GameCore.StackProperty", "TargetType": {"Alias": "ModifierOwnerEntity"}, "Property": "AllDamageTypeAddedRatio", "PropertyValue": {"IsDynamic": False, "FixedValue": {"Value": 0.5}}}
                    ],
                }
            ]
        }
        rt4.loader._global_mod_by_name["MSynth_LBADefender"] = {
            "_CallbackList": [
                {
                    "Event": "OnListenBeforeAttack",
                    "CallbackConfig": [
                        {"$type": "RPG.GameCore.AddModifier", "TargetType": {"Alias": "ParamEntity"}, "ModifierName": {"Value": "MSynth_LBA_AttackerBoost"}},
                        {"$type": "RPG.GameCore.SetDynamicValue", "TargetType": {"Alias": "ParamEntity2"}, "DynamicKey": {"Value": "_lba_hit"}, "Value": {"IsDynamic": False, "FixedValue": {"Value": 1}}},
                    ],
                }
            ]
        }
        rt4.loader._global_mod_by_name["MSynth_PursuedOnce"] = {
            "_CallbackList": [
                {
                    "Event": "OnAfterHit",
                    "CallbackConfig": [
                        {
                            "$type": "RPG.GameCore.DamageByAttackProperty",
                            "TargetType": {"Alias": "DamageDefenderEntity"},
                            "AttackProperty": {
                                "$type": "RPG.GameCore.AttackData",
                                "DamageType": {"DamageType": "Physical"},
                                "DamagePercentage": {"IsDynamic": False, "FixedValue": {"Value": 0.2}},
                                "AttackType": "Pursued",
                            },
                        }
                    ],
                }
            ]
        }
        try:
            ctx4 = ExecutionContext(runtime=rt4, caster_id=ally4.name, ability_name="TestLBA")
            ctx4_p = ExecutionContext(runtime=rt4, caster_id=ally4.name, ability_name="TestPursued")
            rt4.modifier_engine.add_modifier(owner_id=enemy4a.name, caster_id=enemy4a.name, mod_name="MSynth_LBADefender", ability_name="TestLBA", ctx=ctx4)
            rt4.modifier_engine.add_modifier(owner_id=ally4.name, caster_id=ally4.name, mod_name="MSynth_PursuedOnce", ability_name="TestPursued", ctx=ctx4_p)
            sim4._action_seq = 1
            rt4.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.DamageByAttackProperty",
                        "TargetType": {"Alias": "AllEnemy"},
                        "AttackProperty": {
                            "$type": "RPG.GameCore.AttackData",
                            "DamageType": {"DamageType": "Physical"},
                            "DamagePercentage": {"IsDynamic": False, "FixedValue": {"Value": 1.0}},
                            "AttackType": "Normal",
                        },
                    }
                ],
                ctx4,
            )
            self.assertEqual(rt4.get_dynamic_value(enemy4a.name, dotnet_hash("_lba_hit")), 1.0)
            norm_hits = [d for d in dmgs4 if d.damage_type == DamageType.BASIC]
            pursued_hits = [d for d in dmgs4 if d.damage_type == DamageType.ADDITIONAL]
            # hit-0 uses pre-stack DMG% (1.0x), hit-1 uses post-stack DMG% (1.5x); Pursued fires once per target without recursing
            self.assertAlmostEqual(norm_hits[1].damage / norm_hits[0].damage, 1.5, places=6)
            self.assertEqual(len(pursued_hits), 2)
        finally:
            rt4.loader._global_mod_by_name.pop("MSynth_LBA_AttackerBoost", None)
            rt4.loader._global_mod_by_name.pop("MSynth_LBADefender", None)
            rt4.loader._global_mod_by_name.pop("MSynth_PursuedOnce", None)

        # 5. extra_passive_abilities mounts before SkillP* so equal-priority OnAfterHit preserves ability_use_id order
        sim5, rt5, ally5, _ = _make_sim_with_vm()
        rt5.loader.ensure_ability_index()
        ab_trace = {
            "Name": "Ab_SynthTrace",
            "OnStart": [{"$type": "RPG.GameCore.AddModifier", "TargetType": {"Alias": "Caster"}, "ModifierName": {"Value": "MSynth_OrderTrace"}}],
            "Modifiers": {
                "MSynth_OrderTrace": {
                    "_CallbackList": [
                        {
                            "Event": "OnAfterHit",
                            "CallbackConfig": [{"$type": "RPG.GameCore.SetDynamicValue", "TargetType": {"Alias": "Caster"}, "DynamicKey": {"Value": "_order_seq"}, "Value": {"IsDynamic": False, "FixedValue": {"Value": 1}}}],
                        }
                    ]
                }
            },
        }
        ab_passive = {
            "Name": "Ab_SynthPassive",
            "OnStart": [{"$type": "RPG.GameCore.AddModifier", "TargetType": {"Alias": "Caster"}, "ModifierName": {"Value": "MSynth_OrderPassive"}}],
            "Modifiers": {
                "MSynth_OrderPassive": {
                    "_CallbackList": [
                        {
                            "Event": "OnAfterHit",
                            "CallbackConfig": [{"$type": "RPG.GameCore.SetDynamicValue", "TargetType": {"Alias": "Caster"}, "DynamicKey": {"Value": "_order_seq"}, "Value": {"IsDynamic": False, "FixedValue": {"Value": 2}}}],
                        }
                    ]
                }
            },
        }
        rt5.loader._ability_by_name["Ab_SynthTrace"] = ab_trace
        rt5.loader._ability_by_name["Ab_SynthPassive"] = ab_passive
        try:
            spec5 = CompiledCharacterSpec(
                unit_id=999999,
                is_servant=False,
                config={
                    "AbilityList": [],
                    "SkillAbilityList": [{"Skill": "SkillP01", "AbilityList": ["Ab_SynthPassive"]}],
                    "SkillList": [{"Name": "SkillP01", "SkillType": "Passive", "UseType": "Passive", "EntryAbility": "Ab_SynthPassive"}],
                },
                abilities={"Ab_SynthTrace": ab_trace, "Ab_SynthPassive": ab_passive},
                global_modifiers=rt5.loader._global_mod_by_name,
                global_templates=rt5.loader._global_tpl_by_name,
                skill_levels={},
                dynamic_floats={},
                extra_passive_abilities=("Ab_SynthTrace",),
            )
            kit5 = object.__new__(ConfigAbilityKitAdapter)
            kit5.owner_id = ally5.name
            kit5.port = sim5.port
            kit5.unit_id = 999999
            kit5.is_servant = False
            kit5.enhanced = False
            kit5._runtime = rt5
            kit5._loader = rt5.loader
            kit5.spec = spec5
            kit5._skill_abilities = {"SkillP01": ["Ab_SynthPassive"]}
            kit5._skill_entries = {"SkillP01": "Ab_SynthPassive"}
            kit5._skill_target_infos = {}
            kit5._hold_turn_skills = set()
            kit5._registered = False
            kit5._passives_triggered = False
            kit5._ensure_registered()
            mods5 = {m.name: m for m in rt5.modifier_engine.get_modifiers(ally5.name)}
            m_trace = mods5.get("MSynth_OrderTrace")
            m_pass = mods5.get("MSynth_OrderPassive")
            self.assertIsNotNone(m_trace)
            self.assertIsNotNone(m_pass)
            self.assertLess(m_trace._spawn_order, m_pass._spawn_order)
            rt5.modifier_engine.dispatch_event("OnAfterHit", owner_id=ally5.name)
            self.assertEqual(rt5.get_dynamic_value(ally5.name, dotnet_hash("_order_seq")), 2.0)
        finally:
            rt5.loader._ability_by_name.pop("Ab_SynthTrace", None)
            rt5.loader._ability_by_name.pop("Ab_SynthPassive", None)

    def test_probe3_servant_alias_heal_base_pursued_parallel_and_be_hit_all(self) -> None:
        """验证 AbilityTargetServantOrSummoner、HealByBaseValue、Pursued 映射、ParallelCount 与 OnBeforeBeingHitAll 暴伤注入。"""
        from simulator.damage import DamageType
        from simulator.vm.target_alias import resolve_target_alias

        # 1. AbilityTargetServantOrSummoner：宿主 <-> 忆灵双向解析
        ally1 = Entity(name="召唤师", base_speed=100.0, max_hp=5000.0, current_hp=5000.0)
        servant1 = Entity(
            name="忆灵",
            base_speed=120.0,
            max_hp=3000.0,
            current_hp=3000.0,
            is_memosprite=True,
            master_name="召唤师",
        )
        enemy1 = Entity(name="木桩1", base_speed=90.0, max_hp=100_000.0, current_hp=100_000.0, is_enemy=True)
        sim1 = TurnSimulator(entities=[ally1, servant1, enemy1], use_techniques=False, auto_ult=False)
        rt1 = VMRuntime(sim1)
        sim1.vm_runtime = rt1
        self.assertEqual(
            resolve_target_alias(
                "AbilityTargetEntity + AbilityTargetServantOrSummoner",
                ExecutionContext(runtime=rt1, caster_id=ally1.name, ability_target_ids=(ally1.name,)),
            ),
            ["召唤师", "忆灵"],
        )
        self.assertEqual(
            resolve_target_alias(
                "AbilityTargetEntity + AbilityTargetServantOrSummoner",
                ExecutionContext(runtime=rt1, caster_id=ally1.name, ability_target_ids=(servant1.name,)),
            ),
            ["忆灵", "召唤师"],
        )

        # 2. HealByBaseValue 不乘治疗者 HealRatio，HealByHealerMaxHP 正常乘 HealRatio
        healer2 = Entity(
            name="治疗者",
            base_speed=100.0,
            max_hp=1000.0,
            current_hp=1000.0,
            base_outgoing_healing=0.24,
        )
        patient2 = Entity(name="伤员", base_speed=90.0, max_hp=5000.0, current_hp=1000.0)
        enemy2 = Entity(name="木桩2", base_speed=90.0, max_hp=100_000.0, current_hp=100_000.0, is_enemy=True)
        sim2 = TurnSimulator(entities=[healer2, patient2, enemy2], use_techniques=False, auto_ult=False)
        rt2 = VMRuntime(sim2)
        sim2.vm_runtime = rt2
        ctx2 = ExecutionContext(runtime=rt2, caster_id=healer2.name, ability_target_ids=(patient2.name,))
        rt2.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.HealHP",
                    "TargetType": {"Alias": "AbilityTargetEntity"},
                    "FormulaType": "HealByBaseValue",
                    "ModifyValue": {"IsDynamic": False, "FixedValue": {"Value": 500.0}},
                }
            ],
            ctx2,
        )
        self.assertAlmostEqual(patient2.current_hp, 1500.0, places=6)
        rt2.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.HealHP",
                    "TargetType": {"Alias": "AbilityTargetEntity"},
                    "FormulaType": "HealByHealerMaxHP",
                    "HealPercentage": {"IsDynamic": False, "FixedValue": {"Value": 0.5}},
                }
            ],
            ctx2,
        )
        self.assertAlmostEqual(patient2.current_hp, 2120.0, places=6)

        # 3. 顶层 AttackType == "Pursued" 无条件映射为 DamageType.ADDITIONAL
        sim3, rt3, ally3, enemy3 = _make_sim_with_vm()
        dmgs3: list[DamageAppliedEvent] = []
        sim3.event_bus.subscribe(DamageAppliedEvent, dmgs3.append)
        sim3._action_seq = 1
        rt3.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.DamageByAttackProperty",
                    "TargetType": {"Alias": "AbilityTargetEntity"},
                    "AttackProperty": {
                        "$type": "RPG.GameCore.AttackData",
                        "DamageType": {"DamageType": "Physical"},
                        "DamagePercentage": {"IsDynamic": False, "FixedValue": {"Value": 0.5}},
                        "AttackType": "Pursued",
                    },
                }
            ],
            ExecutionContext(runtime=rt3, caster_id=ally3.name, ability_name="Ab_TopPursued", ability_target_ids=(enemy3.name,)),
        )
        self.assertEqual(len(dmgs3), 1)
        self.assertEqual(dmgs3[0].damage_type, DamageType.ADDITIONAL)

        # 4. TriggerParallelTaskListTemplate 按 ParallelCount 重复执行
        sim4, rt4, ally4, _ = _make_sim_with_vm()
        rt4.loader.ensure_ability_index()
        rt4.loader._global_mod_by_name["MSynth_ParallelStack"] = {"MaxLayer": 5, "Stacking": "Multiple"}
        rt4.loader._global_tpl_by_name["Synth_ParallelInc"] = [
            {
                "$type": "RPG.GameCore.AddModifier",
                "TargetType": {"Alias": "Caster"},
                "ModifierName": {"Value": "MSynth_ParallelStack"},
                "Count": {"IsDynamic": False, "FixedValue": {"Value": 1}},
            }
        ]
        try:
            rt4.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.TriggerParallelTaskListTemplate",
                        "Templates": [
                            {
                                "Name": "Synth_ParallelInc",
                                "ParallelCount": {"IsDynamic": False, "FixedValue": {"Value": 3}},
                            }
                        ],
                    }
                ],
                ExecutionContext(runtime=rt4, caster_id=ally4.name, ability_name="Ab_ParallelTest"),
            )
            mods4 = rt4.modifier_engine.get_modifiers(ally4.name, "MSynth_ParallelStack")
            self.assertEqual(len(mods4), 3)
            self.assertEqual(sum(m.layer for m in mods4), 3)
        finally:
            rt4.loader._global_mod_by_name.pop("MSynth_ParallelStack", None)
            rt4.loader._global_tpl_by_name.pop("Synth_ParallelInc", None)

        # 5. OnBeforeBeingHitAll ModifyDamageData 注入 Attacker_CriticalDamage
        sim5, rt5, ally5, enemy5 = _make_sim_with_vm()
        ally5.base_crit_rate = 1.0
        ally5.base_crit_dmg = 0.5
        rt5.loader.ensure_ability_index()
        rt5.loader._global_mod_by_name["MSynth_BeHitCritDmg"] = {
            "_CallbackList": [
                {
                    "Event": "OnBeforeBeingHitAll",
                    "CallbackConfig": [
                        {
                            "$type": "RPG.GameCore.ModifyDamageData",
                            "Attacker_CriticalDamage": {"IsDynamic": False, "FixedValue": {"Value": 1.0}},
                        }
                    ],
                }
            ]
        }
        dmgs5: list[DamageAppliedEvent] = []
        sim5.event_bus.subscribe(DamageAppliedEvent, dmgs5.append)
        atk_task5 = [
            {
                "$type": "RPG.GameCore.DamageByAttackProperty",
                "TargetType": {"Alias": "AbilityTargetEntity"},
                "AttackProperty": {
                    "$type": "RPG.GameCore.AttackData",
                    "DamageType": {"DamageType": "Physical"},
                    "DamagePercentage": {"IsDynamic": False, "FixedValue": {"Value": 1.0}},
                    "AttackType": "Normal",
                },
            }
        ]
        ctx5 = ExecutionContext(runtime=rt5, caster_id=ally5.name, ability_name="Ab_BeHitAllCrit", ability_target_ids=(enemy5.name,))
        try:
            sim5._action_seq = 1
            rt5.execute_tasks(atk_task5, ctx5)
            base_dmg = dmgs5[-1].damage
            rt5.modifier_engine.add_modifier(
                owner_id=enemy5.name,
                caster_id=enemy5.name,
                mod_name="MSynth_BeHitCritDmg",
                ability_name="Ab_BeHitAllCrit",
                ctx=ctx5,
            )
            sim5._action_seq = 2
            rt5.execute_tasks(atk_task5, ctx5)
            boosted_dmg = dmgs5[-1].damage
            self.assertAlmostEqual(boosted_dmg / base_dmg, 2.5 / 1.5, places=6)
        finally:
            rt5.loader._global_mod_by_name.pop("MSynth_BeHitCritDmg", None)

    def test_bootstrap_pre_tech_relic_isolation_pre_battle_halos_and_partial_aa_pre_rq_order(self) -> None:
        """验证开局预热三项隔离：部分拉条保留先就绪队首顺位、战前召唤挂光环、关卡 OnListenCharacterCreate 不误触角色遗器。"""
        # (a) 先单体 -25% 拉条让 a1 就绪，再群体 -24% 拉条让 a2 就绪：a1 须保持在 a2 前；-100% 仍保 LIFO
        a1 = Entity(name="先就绪", base_speed=100.0, base_atk=1000.0, max_hp=5000.0, current_hp=5000.0, distance_remaining=2500.0)
        a2 = Entity(name="后就绪", base_speed=100.0, base_atk=1000.0, max_hp=5000.0, current_hp=5000.0, distance_remaining=2400.0)
        enemy = Entity(name="木桩", base_speed=10.0, base_atk=500.0, max_hp=50000.0, current_hp=50000.0, is_enemy=True)
        sim = TurnSimulator(entities=[a1, a2, enemy], use_techniques=False, auto_ult=False)
        rt = VMRuntime(sim)
        sim.vm_runtime = rt
        ctx_a1 = ExecutionContext(runtime=rt, caster_id=a1.name, ability_name="SynthAA1")
        rt.execute_tasks(
            [{"$type": "RPG.GameCore.ModifyActionDelay", "TargetType": {"Alias": "Caster"}, "AddNormalizedValue": {"IsDynamic": False, "FixedValue": {"Value": -0.25}}}],
            ctx_a1,
        )
        self.assertEqual(sim._ready_queue, [a1.name])

        ctx_team = ExecutionContext(runtime=rt, caster_id=a1.name, ability_name="SynthAATeam")
        rt.execute_tasks(
            [{"$type": "RPG.GameCore.ModifyActionDelay", "TargetType": {"Alias": "AllLightTeam"}, "AddNormalizedValue": {"IsDynamic": False, "FixedValue": {"Value": -0.24}}}],
            ctx_team,
        )
        self.assertEqual(sim._ready_queue, [a1.name, a2.name])

        sim._ready_queue.clear()
        sim._natural_due_names.clear()
        a1.distance_remaining = 500.0
        a2.distance_remaining = 4000.0
        rt.execute_tasks(
            [{"$type": "RPG.GameCore.ModifyActionDelay", "TargetType": {"Alias": "AllLightTeam"}, "AddNormalizedValue": {"IsDynamic": False, "FixedValue": {"Value": -1.0}}}],
            ctx_team,
        )
        self.assertEqual(sim._ready_queue, [a2.name, a1.name])

        # (b) 战前 _activate_spawned_enemies 为新生成部位/敌方补挂我方已挂载的 IsHaloStatus 子光环
        # (c) 仅向 __LEVEL__ 预挂载修饰符派发 OnListenCharacterCreate 时不误触已挂载角色遗器监听
        class _DummyKit:
            def _ensure_registered(self, trigger_passives: bool = False) -> None:
                return None

            def on_battle_start(self) -> None:
                return None

            def on_event(self, _evt: object) -> None:
                return None

        ally_b = Entity(name="光环宿主", base_speed=120.0, base_atk=1000.0, max_hp=5000.0, current_hp=5000.0, element="Quantum", kit=_DummyKit())
        sim_d, director = build_data_driven_stage(30325041, [ally_b], technique_users=[], auto_ult=False)
        rt_d = sim_d.vm_runtime
        self.assertIsNotNone(rt_d)
        assert rt_d is not None
        rt_d.loader._global_mod_by_name["MSynth_PreBattleHaloHost"] = {
            "AdditionConfig": {
                "SubModifierList": [
                    {
                        "Name": "MSynth_PreBattleBodyPartHalo",
                        "TargetType": {"Alias": "AllEnemy"},
                        "IsHaloStatus": True,
                    }
                ]
            }
        }
        rt_d.loader._global_mod_by_name["MSynth_PreBattleBodyPartHalo"] = {}
        rt_d.loader._global_mod_by_name["MSynth_LevelCharCreate"] = {
            "_CallbackList": [
                {
                    "Event": "OnListenCharacterCreate",
                    "CallbackConfig": [
                        {
                            "$type": "RPG.GameCore.SetDynamicValueByAddValue",
                            "TargetType": {"Alias": "Caster"},
                            "DynamicKey": {"Value": "_synth_level_create_cnt"},
                            "AddValue": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                        }
                    ],
                }
            ]
        }
        rt_d.loader._global_mod_by_name["MSynth_AllyRelicOnCreate"] = {
            "_CallbackList": [
                {
                    "Event": "OnListenCharacterCreate",
                    "CallbackConfig": [
                        {
                            "$type": "RPG.GameCore.SetDynamicValueByAddValue",
                            "TargetType": {"Alias": "Caster"},
                            "DynamicKey": {"Value": "_synth_ally_relic_cnt"},
                            "AddValue": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                        }
                    ],
                }
            ]
        }
        try:
            rt_d.modifier_engine.add_modifier(
                owner_id=ally_b.name,
                mod_name="MSynth_PreBattleHaloHost",
                caster_id=ally_b.name,
                ability_name="SynthHalo",
            )
            rt_d.modifier_engine.add_modifier(
                owner_id=ally_b.name,
                mod_name="MSynth_AllyRelicOnCreate",
                caster_id=ally_b.name,
                ability_name="SynthRelic",
            )
            rt_d.modifier_engine.add_modifier(
                owner_id="__LEVEL__",
                mod_name="MSynth_LevelCharCreate",
                caster_id="__LEVEL__",
                ability_name="SynthLevel",
            )
            rt_d.modifier_engine.dispatch_event(
                "OnListenCharacterCreate",
                param_entity_id=ally_b.name,
            )
            self.assertAlmostEqual(rt_d.get_dynamic_value("__LEVEL__", dotnet_hash("_synth_level_create_cnt")), 1.0)
            self.assertAlmostEqual(rt_d.get_dynamic_value(ally_b.name, dotnet_hash("_synth_ally_relic_cnt")), 0.0)

            sim_d.battle_started = False
            body_part = Entity(name="SynthBodyPart", base_speed=100.0, base_atk=500.0, max_hp=10000.0, current_hp=10000.0, is_enemy=True)
            director._activate_spawned_enemies([body_part])
            self.assertTrue(rt_d.modifier_engine.has_modifier("SynthBodyPart", "MSynth_PreBattleBodyPartHalo"))
            self.assertAlmostEqual(rt_d.get_dynamic_value(ally_b.name, dotnet_hash("_synth_ally_relic_cnt")), 1.0)
        finally:
            for k in (
                "MSynth_PreBattleHaloHost",
                "MSynth_PreBattleBodyPartHalo",
                "MSynth_LevelCharCreate",
                "MSynth_AllyRelicOnCreate",
            ):
                rt_d.loader._global_mod_by_name.pop(k, None)

    def test_by_contain_behavior_flag_caster_filter_alive_and_deathrattle(self) -> None:
        """验证 ByContainBehaviorFlag 正确过滤 CasterFilter（包含存活态及亡语剥离后的 OnListenCharacterDie 阶段）。"""
        ally_a = Entity(name="我方A", base_speed=100.0, base_atk=1000.0, max_hp=5000.0, current_hp=5000.0)
        ally_b = Entity(name="我方B", base_speed=100.0, base_atk=1000.0, max_hp=5000.0, current_hp=5000.0)
        enemy = Entity(name="敌方怪", base_speed=100.0, base_atk=500.0, max_hp=5000.0, current_hp=5000.0, is_enemy=True)
        sim = TurnSimulator(entities=[ally_a, ally_b, enemy], use_techniques=False, auto_ult=False)
        rt = VMRuntime(sim)
        sim.vm_runtime = rt
        rt.loader._global_mod_by_name["MSynth_BurnDot"] = {"BehaviorFlagList": ["STAT_DOT"]}
        rt.loader._global_mod_by_name["MSynth_ListenDotKill"] = {
            "_CallbackList": [
                {
                    "Event": "OnListenCharacterDie",
                    "CallbackConfig": [
                        {
                            "$type": "RPG.GameCore.PredicateTaskList",
                            "Predicate": {
                                "$type": "RPG.GameCore.ByContainBehaviorFlag",
                                "TargetType": {"Alias": "ParamEntity"},
                                "Flag": "STAT_DOT",
                                "CasterFilter": {"Alias": "ModifierOwnerEntity"},
                            },
                            "SuccessTaskList": [
                                {
                                    "$type": "RPG.GameCore.SetDynamicValueByAddValue",
                                    "TargetType": {"Alias": "ModifierOwnerEntity"},
                                    "DynamicKey": {"Value": "_synth_dot_kill_cnt"},
                                    "AddValue": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                                }
                            ],
                        }
                    ],
                }
            ]
        }
        try:
            rt.modifier_engine.add_modifier(
                owner_id=enemy.name,
                caster_id=ally_a.name,
                mod_name="MSynth_BurnDot",
                ability_name="SynthDot",
            )
            mod_a = rt.modifier_engine.add_modifier(
                owner_id=ally_a.name,
                caster_id=ally_a.name,
                mod_name="MSynth_ListenDotKill",
                ability_name="SynthEquipA",
            )
            mod_b = rt.modifier_engine.add_modifier(
                owner_id=ally_b.name,
                caster_id=ally_b.name,
                mod_name="MSynth_ListenDotKill",
                ability_name="SynthEquipB",
            )
            pred_filtered = {
                "$type": "RPG.GameCore.ByContainBehaviorFlag",
                "TargetType": {"Alias": "ParamEntity"},
                "Flag": "STAT_DOT",
                "CasterFilter": {"Alias": "ModifierOwnerEntity"},
            }
            pred_unfiltered = {
                "$type": "RPG.GameCore.ByContainBehaviorFlag",
                "TargetType": {"Alias": "ParamEntity"},
                "Flag": "STAT_DOT",
            }
            ctx_a = ExecutionContext(runtime=rt, caster_id=ally_a.name, param_entity_id=enemy.name, modifier_instance=mod_a)
            ctx_b = ExecutionContext(runtime=rt, caster_id=ally_b.name, param_entity_id=enemy.name, modifier_instance=mod_b)
            self.assertTrue(rt.executor.eval_predicate(pred_filtered, ctx_a))
            self.assertFalse(rt.executor.eval_predicate(pred_filtered, ctx_b))
            self.assertTrue(rt.executor.eval_predicate(pred_unfiltered, ctx_b))

            # 模拟敌方进入亡语悬停态并剥离 Modifier 后派发 OnListenCharacterDie
            enemy.current_hp = 0.0
            setattr(enemy, "_in_deathrattle_limbo", True)
            setattr(enemy, "_deferred_die", True)
            setattr(enemy, "_deferred_defeat_killer", ally_a.name)
            rt.lifecycle.process_single_dying_entity(enemy.name, killer_id=ally_a.name)

            key_hash = dotnet_hash("_synth_dot_kill_cnt")
            self.assertAlmostEqual(rt.get_dynamic_value(ally_a.name, key_hash), 1.0)
            self.assertAlmostEqual(rt.get_dynamic_value(ally_b.name, key_hash), 0.0)
        finally:
            rt.loader._global_mod_by_name.pop("MSynth_BurnDot", None)
            rt.loader._global_mod_by_name.pop("MSynth_ListenDotKill", None)


if __name__ == "__main__":
    unittest.main()
