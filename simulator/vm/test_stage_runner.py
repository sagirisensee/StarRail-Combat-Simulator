"""Unit tests for ``simulator.vm.stage_prunable_types`` and ``simulator.vm.stage_runner``.

Verifies pure data-driven stage execution on official configs for:
- Stage 30126122 (MoC: Wave 1 Pegasus + Griffin -> SummonMonster Eagle -> Wave 2 Apoli
  LockHP / SetMonsterPhase Phase 1->2 / SummonMonster Sprout / ExitBreakState / ResetStance /
  BattleEvent 30149)
- Stage 30510021 (Pure Fiction / Challenge Peak: InfiniteEliteGroup 368->374 wave
  transition, infinite slot refill, BattleEvent 30503 CountDown & SummonMonsterInfinite)
"""

from __future__ import annotations

import math
import unittest

from simulator.actions import DamageType
from simulator.core import Entity
from simulator.events import DamageAppliedEvent
from simulator.vm._test_stage_30126122_refs import (
    APOLI_PHASE1_HP,
    APOLI_PHASE2_HP,
    EAGLE_HP,
    GRIFFIN_HP,
    PEGASUS_HP,
    SPROUT_HP,
)
from simulator.vm.executor import IGNORED_MECHANICAL_TASK_STUBS
from simulator.vm.expr import dotnet_hash
from simulator.vm.loader import GameDataLoader
from simulator.vm.stage_prunable_types import (
    ALL_SAFE_PRUNABLE_TYPES,
    STAGE_MECHANICAL_PREDICATE_TYPES,
    STAGE_MECHANICAL_TASK_TYPES,
    STAGE_PRUNABLE_PRESENTATION_TYPES,
    classify_node_type,
    is_safe_prunable_type,
    prune_stage_task_list,
)
from simulator.vm.stage_director import build_data_driven_stage
from simulator.vm.stage_runner import StageRunner
from simulator.vm.target_alias import ExecutionContext


class TestStagePrunableTypes(unittest.TestCase):
    def test_classification_and_disjointness(self) -> None:
        from simulator.vm.node_classification import (
            MECHANICAL_GAP_TASK_TYPES,
            UNRESOLVED_OBFUSCATED_TASK_TYPES,
        )

        # Prunable presentation/meta nodes must never overlap with mechanical/gap/unresolved nodes
        self.assertEqual(ALL_SAFE_PRUNABLE_TYPES & STAGE_MECHANICAL_TASK_TYPES, set())
        self.assertEqual(ALL_SAFE_PRUNABLE_TYPES & STAGE_MECHANICAL_PREDICATE_TYPES, set())
        self.assertEqual(IGNORED_MECHANICAL_TASK_STUBS & ALL_SAFE_PRUNABLE_TYPES, set())
        self.assertEqual(set(MECHANICAL_GAP_TASK_TYPES.keys()) & ALL_SAFE_PRUNABLE_TYPES, set())
        self.assertEqual(UNRESOLVED_OBFUSCATED_TASK_TYPES & ALL_SAFE_PRUNABLE_TYPES, set())

        self.assertEqual(classify_node_type("RPG.GameCore.AnimSetParameter"), "prunable_presentation")
        self.assertEqual(classify_node_type("RPG.GameCore.ShowBossInfoBar"), "prunable_presentation")
        self.assertEqual(classify_node_type("RPG.GameCore.SetBattleAchievement"), "prunable_presentation")
        self.assertEqual(classify_node_type("RPG.GameCore.SetBattleScoringItem"), "prunable_presentation")
        self.assertEqual(classify_node_type("RPG.GameCore.SummonMonster"), "mechanical_task")
        self.assertEqual(classify_node_type("RPG.GameCore.ByCompareMonsterPhase"), "mechanical_predicate")
        # Milestone 1C：目标选择器与机械 Task 分列，不再混入 STAGE_MECHANICAL_TASK_TYPES。
        self.assertEqual(classify_node_type("RPG.GameCore.TargetFetchPartner"), "target_selector")
        self.assertNotIn("RPG.GameCore.TargetFetchPartner", STAGE_MECHANICAL_TASK_TYPES)
        self.assertNotIn("RPG.GameCore.TargetFetchUniqueNameEntity", STAGE_MECHANICAL_TASK_TYPES)
        self.assertTrue(is_safe_prunable_type("RPG.GameCore.SkillExecutionStart"))
        self.assertFalse(is_safe_prunable_type("RPG.GameCore.LockHP"))

    def test_prune_stage_task_list_keeps_mechanical_nodes(self) -> None:
        raw = [
            {"$type": "RPG.GameCore.ShowBossInfoBar", "IsShow": True},
            {"$type": "RPG.GameCore.SetBattleAchievement", "AchievementID": 1},
            {
                "$type": "RPG.GameCore.PredicateTaskList",
                "Predicate": {"$type": "RPG.GameCore.ByCompareMonsterPhase"},
                "SuccessTaskList": [
                    {"$type": "RPG.GameCore.AnimSetParameter"},
                    {"$type": "RPG.GameCore.SetMonsterPhase", "SetMode": "Inc"},
                ],
            },
        ]
        pruned = prune_stage_task_list(raw)
        self.assertEqual(len(pruned), 1)
        self.assertEqual(pruned[0]["$type"], "RPG.GameCore.PredicateTaskList")
        self.assertEqual(
            [t["$type"] for t in pruned[0]["SuccessTaskList"]],
            ["RPG.GameCore.SetMonsterPhase"],
        )


class _DummyVMKit:
    def _ensure_registered(self, trigger_passives: bool = False) -> None:
        return None

    def on_battle_start(self) -> None:
        return None

    def on_event(self, _evt: object) -> None:
        return None


def _make_dummy_vm_ally(name: str, element: str) -> Entity:
    return Entity(
        name=name,
        base_speed=120.0,
        base_atk=1000.0,
        max_hp=5000.0,
        current_hp=5000.0,
        element=element,
        kit=_DummyVMKit(),
    )


class TestStageRunner(unittest.TestCase):
    game_loader: GameDataLoader

    @classmethod
    def setUpClass(cls) -> None:
        cls.game_loader = GameDataLoader()
        cls.game_loader.ensure_ability_index()

    def test_stage_30126122_full_data_driven_lifecycle(self) -> None:
        runner = StageRunner(30126122)
        w1 = runner.start_stage()
        self.assertEqual([e.name for e in w1], ["月夜天马", "正阳狮鹫"])
        self.assertTrue(math.isclose(w1[0].max_hp, PEGASUS_HP, rel_tol=1e-7))
        self.assertTrue(math.isclose(w1[1].max_hp, GRIFFIN_HP, rel_tol=1e-7))
        self.assertIn(30149, runner.state.battle_events)

        # Stage predicates evaluated purely from CompiledStageSpec
        self.assertTrue(
            runner.eval_stage_predicate(
                {
                    "$type": "RPG.GameCore.ByCompareStageID",
                    "CompareType": "Equal",
                    "StageID": {"IsDynamic": False, "FixedValue": {"Value": 30126122}},
                }
            )
        )
        self.assertTrue(
            runner.eval_stage_predicate(
                {"$type": "RPG.GameCore.ByCompareStageType", "CurrentStageType": "Challenge"}
            )
        )
        self.assertTrue(
            runner.eval_stage_predicate(
                {
                    "$type": "RPG.GameCore.ByCompareBattleEventID",
                    "TargetBattleEventID": {"IsDynamic": False, "FixedValue": {"Value": 30149}},
                }
            )
        )

        # Griffin summons MeteorEagle via official SummonMonster task format
        from simulator.vm.expr import dotnet_hash

        summon_task = {
            "$type": "RPG.GameCore.SummonMonster",
            "SummonMonsterDataList": [
                {
                    "MonsterID": {
                        "IsDynamic": True,
                        "PostfixExpr": {
                            "OpCodes": "AQAR",
                            "FixedValues": [],
                            "DynamicHashes": [dotnet_hash("SummonID01")],
                        },
                    },
                    "LocationType": "KeepOnEdge",
                }
            ],
            "DelayRatio": {"IsDynamic": False, "FixedValue": {"Value": 0.5}},
        }
        spawned_eagles = runner.execute_summon_monster("正阳狮鹫", summon_task)
        self.assertEqual(len(spawned_eagles), 1)
        self.assertTrue(math.isclose(spawned_eagles[0].max_hp, EAGLE_HP, rel_tol=1e-7))
        self.assertTrue(math.isclose(spawned_eagles[0].distance_remaining, 5000.0, rel_tol=1e-9))

        # Defeat Wave 1 -> Advance to Wave 2 (ApoliBoss)
        for ent in runner.living_enemies():
            ent.current_hp = 0.0
        w2 = runner.advance_wave_if_cleared()
        self.assertIsNotNone(w2)
        assert w2 is not None
        self.assertEqual([e.name for e in w2], ["堕神之血•亚婆离"])
        apoli = w2[0]
        self.assertTrue(math.isclose(apoli.max_hp, APOLI_PHASE1_HP, rel_tol=1e-7))

        # Verify Apoli Phase 1 -> LockHP -> SetMonsterPhase -> Phase 2
        self.assertTrue(
            runner.eval_stage_predicate(
                {
                    "$type": "RPG.GameCore.ByCompareMonsterPhase",
                    "CompareType": "Equal",
                    "CompareValue": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                },
                caster_name="堕神之血•亚婆离",
            )
        )
        runner.execute_stage_task(
            {"$type": "RPG.GameCore.LockHP", "Threshold": {"IsDynamic": False, "FixedValue": {"Value": 0.3}}},
            caster_name="堕神之血•亚婆离",
        )
        apoli.current_hp = 1.0
        clamped = runner.enforce_lock_hp("堕神之血•亚婆离")
        self.assertTrue(math.isclose(clamped, APOLI_PHASE1_HP * 0.3, rel_tol=1e-7))

        # Break & reset stance via ExitBreakState / ResetStance
        apoli.current_toughness = 0.0
        apoli.is_broken = True
        runner.execute_stage_task({"$type": "RPG.GameCore.ExitBreakState"}, caster_name="堕神之血•亚婆离")
        self.assertFalse(apoli.is_broken)
        runner.execute_stage_task({"$type": "RPG.GameCore.ResetStance"}, caster_name="堕神之血•亚婆离")
        self.assertTrue(math.isclose(apoli.current_toughness, apoli.max_toughness, rel_tol=1e-9))

        # Phase transition via official SetMonsterPhase task
        runner.execute_stage_task(
            {"$type": "RPG.GameCore.SetMonsterPhase", "SetMode": "Inc"},
            caster_name="堕神之血•亚婆离",
        )
        self.assertEqual(runner.get_enemy_state("堕神之血•亚婆离").phase, 2)
        self.assertTrue(math.isclose(apoli.max_hp, APOLI_PHASE2_HP, rel_tol=1e-7))
        self.assertTrue(math.isclose(apoli.current_hp, APOLI_PHASE2_HP, rel_tol=1e-7))

        # Apoli summons BeastSprout using real Monster_W5_Fallen_00_Ability SummonMonster task
        fallen_ab = self.game_loader.get_ability("BattleEventAbility_Monster_W5_Fallen_00_SummonMonster")
        self.assertIsNotNone(fallen_ab)
        # Extract the first SummonMonster task from Phase 2 branch
        summon_tasks: list[dict] = []

        def _find_summons(obj):
            if isinstance(obj, list):
                for x in obj:
                    _find_summons(x)
            elif isinstance(obj, dict):
                if obj.get("$type") == "RPG.GameCore.SummonMonster":
                    summon_tasks.append(obj)
                for v in obj.values():
                    _find_summons(v)

        _find_summons(fallen_ab)
        self.assertGreater(len(summon_tasks), 0)
        sprouts = runner.execute_summon_monster("堕神之血•亚婆离", summon_tasks[0])
        self.assertEqual(len(sprouts), 1)
        self.assertTrue(math.isclose(sprouts[0].max_hp, SPROUT_HP, rel_tol=1e-7))

    def test_stage_30510021_infinite_waves_and_battle_event(self) -> None:
        runner = StageRunner(30510021)
        w1 = runner.start_stage()
        self.assertEqual(len(w1), 2)
        self.assertIn(30503, runner.state.battle_events)

        # Wave 0 has 1 wave left -> ByInfiniteMonsterWaveLeft > 0 is True
        self.assertTrue(
            runner.eval_stage_predicate(
                {
                    "$type": "RPG.GameCore.ByInfiniteMonsterWaveLeft",
                    "CompareType": "Greater",
                    "CompareValue": {"IsDynamic": False, "FixedValue": {"Value": 0}},
                }
            )
        )

        # Execute official BattleEventAbility_SummonMonsterInfinite OnStack tasks
        be_inf = self.game_loader.get_ability("BattleEventAbility_SummonMonsterInfinite")
        self.assertIsNotNone(be_inf)
        assert be_inf is not None
        on_stack = be_inf["Modifiers"]["BattleEventAbility_SummonMonsterInfinite_Modifier"]["_CallbackList"][0]["CallbackConfig"]
        for task in on_stack:
            if task.get("$type") in ("RPG.GameCore.OwnerEntityAddAbility",) or is_safe_prunable_type(task.get("$type", "")):
                handled = runner.execute_stage_task(task)
                self.assertTrue(handled)
        self.assertIn("BattleEventAbility_SummonMonsterInfinite_Insert", runner.state.stage_abilities)

        # Infinite slot refill in Wave 0 (MaxMonsterCount=2 -> kill 1, refill 1)
        w1[0].current_hp = 0.0
        refilled = runner.refill_infinite_wave_slot()
        self.assertEqual(len(refilled), 1)
        self.assertEqual(len(runner.living_enemies()), 2)

        # Clear Wave 0 -> advance to Wave 1 (InfiniteEliteGroup 374, Apoli Lv.100)
        for ent in runner.living_enemies():
            ent.current_hp = 0.0
        w2 = runner.advance_wave_if_cleared()
        self.assertIsNotNone(w2)
        assert w2 is not None
        self.assertEqual(len(w2), 1)
        self.assertTrue(math.isclose(w2[0].max_hp, 6389558.5, rel_tol=1e-5))
        self.assertFalse(
            runner.eval_stage_predicate(
                {
                    "$type": "RPG.GameCore.ByInfiniteMonsterWaveLeft",
                    "CompareType": "Greater",
                    "CompareValue": {"IsDynamic": False, "FixedValue": {"Value": 0}},
                }
            )
        )

    def test_custom_event_bus_boundaries_weakness_and_predicates(self) -> None:
        # 1. TriggerCustomString event bus & Level_SpecialWin / Level_ManualLose
        runner = StageRunner(30126122)
        w1 = runner.start_stage()
        received: list[str] = []
        runner.subscribe_custom_event("PhaseTrigger", lambda name, _st: received.append(name))
        runner.execute_stage_task(
            {"$type": "RPG.GameCore.TriggerCustomString", "CustomString": "PhaseTrigger"}
        )
        self.assertEqual(received, ["PhaseTrigger"])
        runner.execute_stage_task(
            {"$type": "RPG.GameCore.TriggerCustomString", "CustomString": "Level_SpecialWin"}
        )
        self.assertEqual(runner.state.special_outcome, "win")

        # 2. Unique name registration & TargetFetchUniqueNameEntity + AddStageAbilityByName
        pegasus = w1[0]
        runner.execute_stage_task(
            {"$type": "RPG.GameCore.SetTargetUniqueName", "UniqueName": "BossMain"},
            caster_name=pegasus.name,
        )
        self.assertTrue(
            runner.execute_stage_task(
                {"$type": "RPG.GameCore.TargetFetchUniqueNameEntity", "UniqueName": "BossMain"}
            )
        )
        runner.execute_stage_task(
            {"$type": "RPG.GameCore.AddStageAbilityByName", "AbilityName": "TestFetchedAbility"}
        )
        self.assertIn("TestFetchedAbility", runner.state.stage_abilities)
        self.assertEqual([e.name for e in runner.resolve_unique_name_entities("BossMain")], [pegasus.name])

        # 3. StackWeakness (Add / Remove Thunder -> Lightning)
        self.assertNotIn("Lightning", pegasus.weaknesses)
        base_lightning_res = pegasus.damage_res.get("Lightning", 0.2)
        runner.execute_stage_task(
            {"$type": "RPG.GameCore.StackWeakness", "OPType": "Add", "WeakList": ["Thunder"]},
            caster_name=pegasus.name,
        )
        self.assertIn("Lightning", pegasus.weaknesses)
        # HSR 挂弱点 (StackWeakness) 仅赋予弱点属性以便削韧，不改变基础属性抗性
        self.assertTrue(math.isclose(pegasus.damage_res["Lightning"], base_lightning_res, abs_tol=1e-9))
        runner.execute_stage_task(
            {"$type": "RPG.GameCore.StackWeakness", "OPType": "Remove", "WeakList": ["Thunder"]},
            caster_name=pegasus.name,
        )
        self.assertNotIn("Lightning", pegasus.weaknesses)
        self.assertTrue(math.isclose(pegasus.damage_res["Lightning"], base_lightning_res, abs_tol=1e-9))

        # 4. High-frequency predicates: ByIsTurnActionEntity, ByIsTargetAbleToAction,
        # ByIsDamageType, ByCompareHP, ByCurrentSkillName
        runner.on_turn_begin(pegasus.name, current_av=100.0)
        self.assertTrue(
            runner.eval_stage_predicate(
                {"$type": "RPG.GameCore.ByIsTurnActionEntity"},
                caster_name=pegasus.name,
            )
        )
        self.assertTrue(
            runner.eval_stage_predicate(
                {"$type": "RPG.GameCore.ByIsTargetAbleToAction"},
                caster_name=pegasus.name,
            )
        )
        pegasus.is_broken = True
        self.assertFalse(
            runner.eval_stage_predicate(
                {"$type": "RPG.GameCore.ByIsTargetAbleToAction"},
                caster_name=pegasus.name,
            )
        )
        self.assertTrue(
            runner.eval_stage_predicate(
                {"$type": "RPG.GameCore.ByIsTargetAbleToAction", "Inverse": True},
                caster_name=pegasus.name,
            )
        )
        self.assertTrue(
            runner.eval_stage_predicate(
                {"$type": "RPG.GameCore.ByIsDamageType", "DamageTypeList": ["Fire", "Ice"]},
                damage_type="Fire",
            )
        )
        self.assertTrue(
            runner.eval_stage_predicate(
                {"$type": "RPG.GameCore.ByCurrentSkillName", "SkillName": "Skill03"},
                skill_name="Skill03",
            )
        )
        pegasus.current_hp = 50000.0
        self.assertTrue(
            runner.eval_stage_predicate(
                {
                    "$type": "RPG.GameCore.ByCompareHP",
                    "CompareType": "LessEqual",
                    "CompareValue": {"IsDynamic": False, "FixedValue": {"Value": 60000.0}},
                },
                caster_name=pegasus.name,
            )
        )

        # 5. Pure Fiction cycle boundary & wave AV preservation (30510021)
        pf_runner = StageRunner(30510021)
        pf_runner.start_stage()
        cycles_seen: list[int] = []
        pf_runner.subscribe_cycle_boundary(lambda c, _av, _st: cycles_seen.append(c))
        pf_runner.on_cycle_boundary(1, current_av=150.0)
        self.assertEqual(cycles_seen, [1])
        self.assertEqual(pf_runner.state.current_cycle, 1)

    def test_phase_stance_ratio_scaling_on_phase_transition(self) -> None:
        runner = StageRunner(420564)
        w0 = runner.start_stage()
        pam = next(e for e in w0 if getattr(e, "monster_id", 0) == 501402404)
        self.assertTrue(math.isclose(pam.max_toughness, 1440.0, rel_tol=1e-9))
        self.assertTrue(math.isclose(pam.current_toughness, 1440.0, rel_tol=1e-9))

        pam.current_toughness = 0.0
        pam.is_broken = True
        runner.execute_stage_task(
            {"$type": "RPG.GameCore.SetMonsterPhase", "SetMode": "Inc"},
            caster_name=pam.name,
        )
        self.assertEqual(runner.get_enemy_state(pam.name).phase, 2)
        self.assertTrue(math.isclose(pam.max_toughness, 2520.0, rel_tol=1e-9))
        self.assertTrue(math.isclose(pam.current_toughness, 2520.0, rel_tol=1e-9))
        self.assertFalse(pam.is_broken)

    def test_pre_tech_director_summons_once_without_double_enter_battle_or_base_hp_mutation(self) -> None:
        ally = _make_dummy_vm_ally("PreTechAlly", "Quantum")
        sim, director = build_data_driven_stage(
            420574,
            [ally],
            extra_maze_buff_ids=(3111065,),
            defer_opening_drain=True,
            entry_element="Quantum",
            entry_toughness=30.0,
            auto_ult=False,
        )
        self.assertIs(getattr(sim, "_stage_director", None), director)
        self.assertTrue(math.isclose(ally.base_max_hp, 5000.0, rel_tol=1e-9))

        by_name = {e.name: e for e in sim.entities}
        for arm_name in ("哀悯长臂_1", "哀悯长臂_2"):
            self.assertIn(arm_name, by_name)
            self.assertIsNotNone(by_name[arm_name].kit)
            if "Quantum" in getattr(by_name[arm_name], "weaknesses", ()):
                self.assertGreaterEqual(
                    by_name[arm_name].current_toughness,
                    by_name[arm_name].max_toughness - 30.0 - 1e-6,
                )

        sched = sim.scheduler
        queued_names = [
            getattr(intent, "name", "")
            for q in (
                sched._immediate_queue,
                sched._followup_queue,
                sched._reserved_queue,
                sched._voyage_queue,
            )
            for intent in q
        ]
        pollux_inserts = [n for n in queued_names if "Monster_W4_Pollux_00_IF_SkillP01_Insert01" in n]
        self.assertLessEqual(len(pollux_inserts), 1)

    def test_stage_ability_elation_conditional_mounting(self) -> None:
        ally_non_elation = _make_dummy_vm_ally("NonElationAlly", "Ice")
        sim_30126122, _ = build_data_driven_stage(30126122, [ally_non_elation], auto_ult=False)
        self.assertEqual(
            sim_30126122.vm_runtime.modifier_engine.get_modifiers("__LEVEL__", "MLevel_Elation_Common"),
            [],
        )

        ally_assist = _make_dummy_vm_ally("NonElationAlly30326041", "Ice")
        sim_30326041, _ = build_data_driven_stage(
            30326041,
            [ally_assist],
            extra_maze_buff_ids=(3031366, 151104),
            auto_ult=False,
        )
        self.assertTrue(
            any(
                getattr(e, "battle_event_id", None) == 30505 or e.name == "BattleEvent_30505"
                for e in sim_30326041.entities
            )
        )
        self.assertGreater(
            len(sim_30326041.vm_runtime.modifier_engine.get_modifiers("__LEVEL__", "MLevel_Elation_Common")),
            0,
        )
        self.assertEqual(
            sim_30326041.vm_runtime.equip_dynamics[("__LEVEL__", "FantasticStory_Wave_Ability_0001")][462955996],
            0.0,
        )
        wave0_enemies = [
            e
            for e in sim_30326041.entities
            if getattr(e, "is_enemy", False)
            and not getattr(e, "is_countdown", False)
            and not getattr(e, "is_unselectable", False)
        ]
        self.assertGreater(len(wave0_enemies), 0)
        for enemy in wave0_enemies:
            wave_mods = sim_30326041.vm_runtime.modifier_engine.get_modifiers(
                enemy.name,
                "MFantasticStory_Wave_Ability_0001_Enemy",
            )
            self.assertGreater(len(wave_mods), 0, msg=enemy.name)
            for mod in wave_mods:
                self.assertEqual(mod.properties.get("AttackAddedRatio", 0.0), 0.0, msg=enemy.name)
            self.assertTrue(
                math.isclose(
                    sim_30326041.vm_runtime.modifier_engine.get_entity_property(
                        enemy.name, "AttackAddedRatio"
                    ),
                    enemy.base_atk,
                    rel_tol=1e-9,
                ),
                msg=enemy.name,
            )

    def test_bootstrap_pipeline_7_phases_and_zero_base_hp_mutation(self) -> None:
        ally_vm = _make_dummy_vm_ally("PipelineAlly", "Ice")
        sim, director = build_data_driven_stage(
            30326041,
            [ally_vm],
            extra_maze_buff_ids=(3031366, 151104),
            auto_ult=False,
        )
        self.assertTrue(director.bootstrap_state.pre_tech_active)
        self.assertEqual(
            director.bootstrap_state.completed_phases,
            [
                "bind_context_and_team_leader",
                "mount_common_rules_and_affixes",
                "mount_wave0_and_infinite_spawners",
                "init_wave0_enemies_and_monster_be",
                "post_enter_stage_abilities_and_battle_events",
                "sync_wave0_and_conditional_elation",
                "drain_opening_actions",
            ],
        )
        self.assertTrue(director.bootstrap_state.elation_mounted)
        self.assertTrue(bool(director.bootstrap_state.elation_trigger_reason))

        w0_selectable = [
            e
            for e in sim.entities
            if getattr(e, "is_enemy", False)
            and not getattr(e, "is_countdown", False)
            and not getattr(e, "is_unselectable", False)
        ]
        self.assertGreater(len(w0_selectable), 0)
        for enemy in w0_selectable:
            self.assertTrue(
                math.isclose(sim.port.max_hp(enemy.name), 5.0 * enemy.base_max_hp, rel_tol=1e-9),
                msg=enemy.name,
            )
            self.assertTrue(
                math.isclose(enemy.current_hp, 5.0 * enemy.base_max_hp, rel_tol=1e-9),
                msg=enemy.name,
            )

        plain_ally = Entity(
            name="PlainNonVMAlly",
            base_speed=120.0,
            base_atk=1000.0,
            max_hp=5000.0,
            current_hp=5000.0,
        )
        sim_plain, director_plain = build_data_driven_stage(30126122, [plain_ally], auto_ult=False)
        self.assertFalse(director_plain.bootstrap_state.pre_tech_active)
        self.assertEqual(
            director_plain.bootstrap_state.completed_phases,
            [
                "post_enter_stage_abilities_and_battle_events",
                "sync_wave0_and_conditional_elation",
                "drain_opening_actions",
            ],
        )
        plain_enemies = [
            e for e in sim_plain.entities if getattr(e, "is_enemy", False) and not getattr(e, "is_countdown", False)
        ]
        self.assertGreater(len(plain_enemies), 0)
        for enemy in plain_enemies:
            self.assertIsNotNone(enemy.kit, msg=enemy.name)

    def test_level_host_ability_dynamic_isolation_and_context_ability_scope(self) -> None:
        ally = _make_dummy_vm_ally("DynScopeAlly", "Ice")
        sim, _director = build_data_driven_stage(
            30326041,
            [ally],
            extra_maze_buff_ids=(3031366, 151104),
            auto_ult=False,
        )
        rt = sim.vm_runtime
        self.assertEqual(
            rt.equip_dynamics[("__LEVEL__", "FantasticStory_PlusAbility_2215")][462955996],
            0.5,
        )
        self.assertEqual(
            rt.equip_dynamics[("__LEVEL__", "FantasticStory_Wave_Ability_0001")][462955996],
            0.0,
        )
        self.assertNotIn(462955996, rt.entity_dynamics.get("__LEVEL__", {}))

        local_h = dotnet_hash("DV_LocalScopeTest")
        ctx_alpha = ExecutionContext(
            runtime=rt,
            caster_id="__LEVEL__",
            ability_name="TestAbilityAlpha",
            ability_target_ids=("__LEVEL__",),
            modifier_owner_id="__LEVEL__",
        )
        rt.executor.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.SetDynamicValue",
                    "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "LevelEntity"},
                    "ContextScope": "ContextAbility",
                    "DynamicKey": {"Value": "DV_LocalScopeTest"},
                    "Value": {"IsDynamic": False, "FixedValue": {"Value": 7.0}},
                }
            ],
            ctx_alpha,
        )
        self.assertEqual(rt.equip_dynamics[("__LEVEL__", "TestAbilityAlpha")][local_h], 7.0)
        self.assertNotIn(local_h, rt.entity_dynamics.get("__LEVEL__", {}))
        self.assertEqual(rt.get_dynamic_value("__LEVEL__", local_h, ability_name="TestAbilityAlpha"), 7.0)
        self.assertEqual(rt.get_dynamic_value("__LEVEL__", local_h, ability_name="TestAbilityBeta"), 0.0)

        pred_local = {
            "$type": "AGAGMFCPBED",
            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "LevelEntity"},
            "Key": {"Value": "DV_LocalScopeTest"},
        }
        ctx_beta = ExecutionContext(
            runtime=rt,
            caster_id="__LEVEL__",
            ability_name="TestAbilityBeta",
            ability_target_ids=("__LEVEL__",),
            modifier_owner_id="__LEVEL__",
        )
        self.assertTrue(rt.executor.eval_predicate(pred_local, ctx_alpha))
        self.assertFalse(rt.executor.eval_predicate(pred_local, ctx_beta))

        shared_h = dotnet_hash("DV_SharedTestFlag")
        rt.executor.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.SetDynamicValue",
                    "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "LevelEntity"},
                    "ContextScope": "ContextCaster",
                    "DynamicKey": {"Value": "DV_SharedTestFlag"},
                    "Value": {"IsDynamic": False, "FixedValue": {"Value": 1.0}},
                }
            ],
            ctx_alpha,
        )
        self.assertEqual(rt.entity_dynamics["__LEVEL__"][shared_h], 1.0)
        self.assertEqual(rt.get_dynamic_value("__LEVEL__", shared_h, ability_name="TestAbilityBeta"), 1.0)

    def test_diff_log_turn_init_snapshot_and_enemy_atk_diag(self) -> None:
        from scripts.diff_log_turn import _attach_sim_timeline_recorder, _capture_init_snapshot

        ally = _make_dummy_vm_ally("DiagAlly", "Ice")
        sim, _director = build_data_driven_stage(
            30326041,
            [ally],
            extra_maze_buff_ids=(3031366, 151104),
            auto_ult=False,
        )
        snap = _capture_init_snapshot(sim)
        self.assertTrue(snap["elation_mounted"])
        self.assertIn("FantasticStory_Wave_Ability_0001", snap["level_ability_dynamics"])

        lines_out: list[str] = []
        tot_dmg = [0.0]
        _attach_sim_timeline_recorder(sim, 0.0, 1.0, lines_out, tot_dmg)

        rt = sim.vm_runtime
        enemy = next(
            e
            for e in sim.entities
            if getattr(e, "is_enemy", False)
            and not getattr(e, "is_countdown", False)
            and not getattr(e, "is_unselectable", False)
        )
        wave_mods = rt.modifier_engine.get_modifiers(enemy.name, "MFantasticStory_Wave_Ability_0001_Enemy")
        self.assertGreater(len(wave_mods), 0)
        rt.executor.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.StackProperty",
                    "Property": "AttackAddedRatio",
                    "PropertyValue": {"IsDynamic": False, "FixedValue": {"Value": 0.3}},
                }
            ],
            ExecutionContext(
                runtime=rt,
                caster_id=enemy.name,
                modifier_owner_id=enemy.name,
                modifier_instance=wave_mods[0],
            ),
        )
        sim.event_bus.publish(
            DamageAppliedEvent(
                av=0.0,
                cycle=0,
                attacker_name=enemy.name,
                target_name=ally.name,
                damage=500.0,
                is_crit=False,
                breakdown=None,
                target_hp_left=4500.0,
                damage_type=DamageType.BASIC,
            )
        )
        self.assertTrue(
            any(f"(base={enemy.base_atk:.1f}, +30.0%)" in ln for ln in lines_out),
            msg=lines_out,
        )

        sim._diag_last_dmg_ability = "Ability23042"
        try:
            sim.event_bus.publish(
                DamageAppliedEvent(
                    av=0.0,
                    cycle=0,
                    attacker_name=ally.name,
                    target_name=enemy.name,
                    damage=1234.0,
                    is_crit=False,
                    breakdown=None,
                    target_hp_left=enemy.current_hp,
                    damage_type=DamageType.ADDITIONAL,
                )
            )
        finally:
            sim._diag_last_dmg_ability = ""
        self.assertTrue(
            any("ab=Ability23042" in ln for ln in lines_out),
            msg=lines_out,
        )

    def test_stage_director_decoupled_from_legacy_aha_bypass_and_state_bridge_reads_vm(self) -> None:
        """Milestone 1D：StageDirector 已摘除历史阿哈旁路方法，StateBridge 读取 VMRuntime 实时欢愉点。"""
        from simulator.vm.state_bridge import StateBridge

        ally = _make_dummy_vm_ally("欢愉主角", "Fire")
        sim, director = build_data_driven_stage(30126122, [ally], auto_ult=False)
        for legacy_attr in (
            "apply_aha_hp_damage",
            "apply_aha_ally_chip_hit",
            "flush_ally_talent_heals",
            "laugh_points",
            "aha_special_damage",
            "_check_aha_special_damage_events",
            "mark_interrupt_av_checked",
        ):
            self.assertFalse(hasattr(director, legacy_attr), f"{legacy_attr} should be removed")

        rt = sim.vm_runtime
        rt.modify_elation_points(18.0, mode="set", source="Test1D")
        rt.in_elation_time = True
        bridge = StateBridge(sim)
        snap = bridge.get_stage_snapshot()
        self.assertIsNotNone(snap)
        assert snap is not None
        self.assertAlmostEqual(snap.elation_points, 18.0)
        self.assertTrue(snap.in_elation_time)
        self.assertAlmostEqual(bridge.get_resource(ally.name, "elation_points"), 18.0)


if __name__ == "__main__":
    unittest.main()
