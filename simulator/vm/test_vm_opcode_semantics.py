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
from simulator.events import ActionEndEvent, HealAppliedEvent, WeaknessBreakEvent
from simulator.lifecycle import AbilityFrameSpec
from simulator.vm.executor import (
    ExecutionContext,
    IGNORED_MECHANICAL_TASK_STUBS,
    IGNORED_OBFUSCATED_TASK_STUBS,
    TaskExecutor,
)
from simulator.vm.expr import dotnet_hash
from simulator.vm.loader import CompiledCharacterSpec, GameDataLoader, prune_task_list
from simulator.vm.runtime import ConfigAbilityKitAdapter, VMRuntime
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

        dispatch_keys = set(dispatch.keys())
        self.assertEqual(dispatch_keys & ALL_SAFE_PRUNABLE_TYPES, set())
        self.assertEqual(dispatch_keys & IGNORED_MECHANICAL_TASK_STUBS, set())
        self.assertEqual(dispatch_keys & IGNORED_OBFUSCATED_TASK_STUBS, set())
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


if __name__ == "__main__":
    unittest.main()
