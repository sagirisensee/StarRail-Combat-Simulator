# coding: utf-8
"""Milestone 3 无日志自由仿真、可控 RNG、V2 角色面板库与条件策略 DSL 完整单测套件。"""
from __future__ import annotations

import ast
from pathlib import Path
import random
import types
import unittest

from simulator.actions import ActionKind
from simulator.core import TurnSimulator
from simulator.damage import DamageCalculator, DamageRequest
from simulator.db.tables import get_avatar_base_stats, get_lightcone_stats
from simulator.entity import Entity
from simulator.events import ActionExecuteEvent, TurnBeginEvent, TurnEndEvent
from simulator.freerun import (
    ActionDecision,
    ActionRule,
    CharacterStrategy,
    CritMode,
    DecisionContext,
    FreeRunConfig,
    FreeRunRNG,
    InteractiveController,
    MemberSpec,
    PolicyController,
    TeamPolicy,
    UltRule,
    UltWindow,
    V2LogRoster,
    all_of,
    always,
    any_enemy_broken,
    any_of,
    av_gte,
    av_lte,
    build_freerun_team,
    compare_variants,
    condition_from_spec,
    cycle_eq,
    cycle_gte,
    enemy_count_gte,
    enemy_count_lte,
    energy_gte,
    energy_ratio_gte,
    has_memosprite,
    hp_above,
    hp_below,
    in_elation_time,
    in_window,
    marginal_substat_analysis,
    mod_layers_gte,
    mod_life_lte,
    mod_missing,
    mod_present,
    not_,
    resolve_target,
    resource_gte,
    resource_lte,
    run_battle,
    run_interactive_battle,
    run_monte_carlo,
    sp_gte,
    sp_lte,
    trigger_actor_is,
    turn_actor_is,
    turn_actor_is_ally,
    turn_actor_is_enemy,
    turn_eq,
    turn_gte,
    wave_eq,
    wave_gte,
)
from simulator.vm.factory import build_vm_entity
from simulator.vm.loader import GameDataLoader
from simulator.vm.ops.combat_ops import _extract_crit_rate_overrides
from simulator.vm.runtime import VMRuntime
from simulator.vm.stage_factory import StageFactory
from simulator.vm.state_bridge import StateBridge

ROOT_DIR = Path(__file__).resolve().parent.parent.parent
FREERUN_DIR = Path(__file__).resolve().parent


class TestFreeRunIsolation(unittest.TestCase):
    """AST 隔离防线：simulator/freerun 严禁导入日志回放或对账模块。"""

    def test_zero_log_or_reconcile_imports(self) -> None:
        forbidden_prefixes = ("simulator.golden", "simulator.plugins", "simulator.vm.reconcile")
        bad: list[str] = []
        for py_file in sorted(FREERUN_DIR.glob("*.py")):
            tree = ast.parse(py_file.read_text(encoding="utf-8"), filename=str(py_file))
            for node in ast.walk(tree):
                if isinstance(node, ast.Import):
                    for alias in node.names:
                        if alias.name.startswith(forbidden_prefixes):
                            bad.append(f"{py_file.name}: {alias.name}")
                elif isinstance(node, ast.ImportFrom) and node.module:
                    if node.module.startswith(forbidden_prefixes):
                        bad.append(f"{py_file.name}: {node.module}")
        self.assertEqual(bad, [], f"simulator/freerun 发现违规日志导入: {bad}")


class TestV2RosterAndLoadoutSwap(unittest.TestCase):
    """V2LogRoster 提取、光锥替换差分与 stat_deltas 验证。"""

    def test_roster_extracts_real_v2_panels(self) -> None:
        roster = V2LogRoster.from_directory(ROOT_DIR / "battle_logs")
        entries = roster.list_entries()
        self.assertGreaterEqual(len(entries), 10)
        dh = roster.get(1414)
        self.assertIsNotNone(dh)
        self.assertIn("丹恒", dh.name)
        self.assertGreater(dh.pre_battle_panel["max_hp"], 1000.0)
        sw = roster.get(1006)
        self.assertIsNotNone(sw)
        self.assertTrue(sw.enhanced)

    def test_build_freerun_team_lc_swap_and_stat_deltas(self) -> None:
        roster = V2LogRoster.from_directory(ROOT_DIR / "battle_logs")
        loader = GameDataLoader()
        sw_entry = roster.get(1006)
        self.assertIsNotNone(sw_entry)
        old_lc_id = int(sw_entry.light_cone_id or 0)
        old_lc_cfg = get_lightcone_stats(old_lc_id, level=80, rank=sw_entry.light_cone_rank) or {}
        new_lc_id = 23007  # 虚无 5★ 限定光锥「雨一直下」
        new_lc_cfg = get_lightcone_stats(new_lc_id, level=80, rank=1) or {}

        team_base, techs, init_e = build_freerun_team(
            [MemberSpec(member=1006, use_technique=True, initial_energy=80.0)],
            roster=roster,
            loader=loader,
        )
        team_swapped, _, _ = build_freerun_team(
            [
                MemberSpec(
                    member=1006,
                    light_cone_id=new_lc_id,
                    light_cone_rank=1,
                    stat_deltas={"crit_rate": 0.10, "hp_pct": 0.20},
                )
            ],
            roster=roster,
            loader=loader,
        )
        self.assertEqual(techs, [team_base[0].name])
        self.assertEqual(init_e[team_base[0].name], 80.0)

        ent_b = team_base[0]
        ent_s = team_swapped[0]
        exp_white_atk_delta = float(new_lc_cfg["base_atk"]) - float(old_lc_cfg.get("base_atk", 0.0))
        self.assertAlmostEqual(ent_s.base_white_atk - ent_b.base_white_atk, exp_white_atk_delta, places=5)
        self.assertEqual(ent_s.light_cone.equip_id, new_lc_id)
        # hp_pct 基于更新后的 base_white_hp 计算
        exp_white_hp_delta = float(new_lc_cfg["base_hp"]) - float(old_lc_cfg.get("base_hp", 0.0))
        self.assertAlmostEqual(ent_s.base_white_hp - ent_b.base_white_hp, exp_white_hp_delta, places=5)
        self.assertGreater(ent_s.base_max_hp, ent_b.base_max_hp + ent_s.base_white_hp * 0.15)
        self.assertGreater(ent_s.base_crit_rate - ent_b.base_crit_rate, 0.08)


class TestCritModeAndRNG(unittest.TestCase):
    """CritMode 期望/固定双暴、临时暴击率覆写、Aggro 受击与隔离 RNG 验证。"""

    def test_crit_mode_expected_always_never_and_noncrit_break(self) -> None:
        atk = Entity("测试输出", 120.0, base_atk=1000.0, base_crit_rate=0.40, base_crit_dmg=1.50, base_aggro=100.0)
        tgt = Entity("木桩", 100.0, max_hp=100000.0, current_hp=100000.0, is_enemy=True, base_def=0.0)
        sim = TurnSimulator([atk, tgt])

        sim.crit_mode = "expected"
        sim.crit_oracle = None
        bd_exp = DamageCalculator.calculate(DamageRequest(attacker=atk, target=tgt, skill_multiplier=1.0))
        self.assertAlmostEqual(bd_exp.crit_mult, 1.0 + 0.40 * 1.50, places=9)

        # 超 100% 暴击率应钳位至 1.0
        bd_over = DamageCalculator.calculate(
            DamageRequest(attacker=atk, target=tgt, skill_multiplier=1.0, extra_crit_rate=0.80)
        )
        self.assertAlmostEqual(bd_over.crit_mult, 2.50, places=9)

        # Fixed / ForceCritical 覆写 -> 期望模式按 1.0 暴击率结算
        bd_fixed = DamageCalculator.calculate(
            DamageRequest(attacker=atk, target=tgt, skill_multiplier=1.0, fixed_crit_rate=1.0)
        )
        self.assertAlmostEqual(bd_fixed.crit_mult, 2.50, places=9)

        # Break / 真实伤害在 EXPECTED 下保持不暴击
        bd_brk = DamageCalculator.calculate(
            DamageRequest(attacker=atk, target=tgt, skill_multiplier=1.0, force_crit=False)
        )
        self.assertAlmostEqual(bd_brk.crit_mult, 1.0, places=9)
        bd_true = DamageCalculator.calculate(
            DamageRequest(attacker=atk, target=tgt, skill_multiplier=1.0, is_true_damage=True)
        )
        self.assertAlmostEqual(bd_true.crit_mult, 1.0, places=9)

        # crit_oracle 优先级高于 crit_mode="expected"
        called = []
        sim.crit_oracle = lambda _r: called.append(1) or False
        bd_or = DamageCalculator.calculate(
            DamageRequest(attacker=atk, target=tgt, skill_multiplier=1.0, fixed_crit_rate=1.0)
        )
        self.assertEqual(len(called), 1)
        self.assertAlmostEqual(bd_or.crit_mult, 1.0, places=9)
        sim.crit_oracle = None

        sim.crit_mode = "always"
        self.assertAlmostEqual(
            DamageCalculator.calculate(DamageRequest(attacker=atk, target=tgt, skill_multiplier=1.0)).crit_mult,
            2.50,
            places=9,
        )
        sim.crit_mode = "never"
        self.assertAlmostEqual(
            DamageCalculator.calculate(DamageRequest(attacker=atk, target=tgt, skill_multiplier=1.0)).crit_mult,
            1.0,
            places=9,
        )

    def test_extract_crit_rate_overrides_helper(self) -> None:
        extra, fixed = _extract_crit_rate_overrides(
            {"Attacker_CriticalChance": 0.15, "Attacker_CriticalChanceBase": 0.05},
            {"AttackData_ForceCritical": 1.0},
        )
        self.assertAlmostEqual(extra, 0.20, places=9)
        self.assertAlmostEqual(fixed, 1.0, places=9)

        extra2, fixed2 = _extract_crit_rate_overrides({"Attacker_FixedCriticalChance": 0.85})
        self.assertAlmostEqual(extra2, 0.0, places=9)
        self.assertAlmostEqual(fixed2, 0.85, places=9)

    def test_isolated_rng_aggro_and_player_target_passthrough(self) -> None:
        # 存护(丹恒•腾荒 base_aggro=150) vs 巡猎(貊泽 base_aggro=75)
        dh_stats = get_avatar_base_stats(1414) or {}
        mz_stats = get_avatar_base_stats(1223) or {}
        self.assertAlmostEqual(dh_stats["base_aggro"], 150.0, places=6)
        self.assertAlmostEqual(mz_stats["base_aggro"], 75.0, places=6)

        pres = Entity("存护位", 100.0, base_aggro=150.0, is_enemy=False)
        hunt = Entity("巡猎位", 100.0, base_aggro=75.0, is_enemy=False)
        enemy = Entity("敌方", 100.0, is_enemy=True)
        sim = TurnSimulator([pres, hunt, enemy])
        rng_ctrl = FreeRunRNG(seed=123, crit_mode=CritMode.SAMPLE, deterministic_targets=False)
        rng_ctrl.attach(sim)

        # 对我方施法者必须返回 None（放行策略指定目标）
        self.assertIsNone(sim.target_provider(pres, [enemy], 0))

        # 隔离于全局 random.seed 污染，且 150 嘲讽受击明显高于 75
        random.seed(99999)
        picks_a = [sim.target_provider(enemy, [pres, hunt], 0).name for _ in range(400)]

        sim2 = TurnSimulator([Entity("存护位", 100.0, base_aggro=150.0), Entity("巡猎位", 100.0, base_aggro=75.0), Entity("敌方", 100.0, is_enemy=True)])
        FreeRunRNG(seed=123, crit_mode=CritMode.SAMPLE, deterministic_targets=False).attach(sim2)
        random.seed(11111)
        picks_b = [sim2.target_provider(enemy, list(sim2.entities[:2]), 0).name for _ in range(400)]

        self.assertEqual(picks_a, picks_b)
        self.assertGreater(picks_a.count("存护位"), picks_a.count("巡猎位"))

        # deterministic_targets=True 稳定挑最高 aggro
        FreeRunRNG(seed=123, deterministic_targets=True).attach(sim)
        self.assertEqual(sim.target_provider(enemy, [hunt, pres], 0).name, "存护位")


class TestPolicyDSLAndController(unittest.TestCase):
    """条件构造器、目标选择器、JSON 解析、条件大招与受控忆灵兼容测试。"""

    def test_conditions_and_target_resolvers(self) -> None:
        loader = GameDataLoader()
        caster = build_vm_entity("星期日", loader=loader)
        ally2 = build_vm_entity("长夜月", loader=loader)
        ally2.base_atk = 3500.0
        boss = Entity("大首领", 100.0, max_hp=500000.0, current_hp=300000.0, max_toughness=120.0, current_toughness=0.0, is_enemy=True, is_boss=True)
        mob = Entity("小怪", 100.0, max_hp=100000.0, current_hp=50000.0, max_toughness=60.0, current_toughness=60.0, is_enemy=True, is_boss=False)
        boss.is_broken = True

        sim = TurnSimulator([caster, ally2, boss, mob])
        rt = sim.vm_runtime
        rt.modifier_engine.add_modifier(
            owner_id=ally2.name,
            mod_name="Test_Buff_Mark",
            caster_id=caster.name,
            ability_name="TestAb",
            life_time=1,
            count=2,
            max_layer=5,
        )
        rt.elation_points = 30.0
        rt.in_elation_time = True
        sim.advance_clock(120.0)

        ctx = DecisionContext(sim=sim, bridge=StateBridge(sim), actor=caster, turn_count=2, global_step=3)
        self.assertTrue(always()(ctx))
        self.assertTrue(sp_gte(3)(ctx))
        self.assertTrue(sp_lte(3)(ctx))
        self.assertTrue(hp_above(0.9, "self")(ctx))
        self.assertFalse(hp_below(0.5, "self")(ctx))
        self.assertTrue(energy_gte(caster.energy, "self")(ctx))
        self.assertTrue(energy_ratio_gte(0.0, "self")(ctx))
        self.assertTrue(mod_present("ally:长夜月", "Test_Buff_Mark")(ctx))
        self.assertFalse(mod_missing("ally:长夜月", "Test_Buff_Mark")(ctx))
        self.assertTrue(mod_layers_gte("ally:长夜月", "Test_Buff_Mark", 2)(ctx))
        self.assertTrue(mod_life_lte("ally:长夜月", "Test_Buff_Mark", 1.0)(ctx))
        self.assertTrue(mod_life_lte("self", "NotExist", 1.0)(ctx))
        self.assertTrue(resource_gte("self", "elation_points", 20.0)(ctx))
        self.assertTrue(resource_lte("self", "sp", 3)(ctx))
        self.assertTrue(wave_eq(1)(ctx))
        self.assertTrue(wave_gte(1)(ctx))
        self.assertTrue(cycle_eq(0)(ctx))
        self.assertTrue(cycle_gte(0)(ctx))
        self.assertTrue(av_gte(100.0)(ctx))
        self.assertTrue(av_lte(150.0)(ctx))
        self.assertTrue(turn_eq(2)(ctx))
        self.assertTrue(turn_gte(2)(ctx))
        self.assertTrue(enemy_count_gte(2)(ctx))
        self.assertTrue(enemy_count_lte(2)(ctx))
        self.assertTrue(any_enemy_broken()(ctx))
        self.assertTrue(in_elation_time()(ctx))
        self.assertFalse(has_memosprite("self")(ctx))
        self.assertTrue(all_of(sp_gte(2), av_gte(100.0))(ctx))
        self.assertTrue(any_of(sp_lte(0), any_enemy_broken())(ctx))
        self.assertTrue(not_(sp_lte(0))(ctx))

        self.assertEqual(resolve_target("boss", ctx), "大首领")
        self.assertEqual(resolve_target("lowest_hp", ctx), "小怪")
        self.assertEqual(resolve_target("highest_hp", ctx), "大首领")
        self.assertEqual(resolve_target("highest_max_hp", ctx), "大首领")
        self.assertEqual(resolve_target("broken", ctx), "大首领")
        self.assertEqual(resolve_target("unbroken", ctx), "小怪")
        self.assertEqual(resolve_target("slot:1", ctx), "小怪")
        self.assertEqual(resolve_target("ally:长夜月", ctx, for_ally=True), ally2.name)
        self.assertEqual(resolve_target("highest_atk_ally", ctx, for_ally=True), ally2.name)
        self.assertIsNone(resolve_target(None, ctx, for_ally=True))

        cond_dict = condition_from_spec(
            {
                "op": "all_of",
                "conds": [
                    {"type": "sp_gte", "value": 2},
                    {"type": "mod_layers_gte", "owner": "ally:长夜月", "mod": "Test_Buff_Mark", "value": 2},
                    "any_enemy_broken",
                ],
            }
        )
        self.assertTrue(cond_dict(ctx))

    def test_scripted_turns_and_conditional_ultimate(self) -> None:
        loader = GameDataLoader()
        c = build_vm_entity("缇宝", loader=loader)
        c.energy = c.max_energy  # 开局满能但大招规则要求 av >= 50 才释放
        boss = Entity("Boss", 100.0, max_hp=200000.0, current_hp=200000.0, is_enemy=True, is_boss=True)
        mob = Entity("Mob", 100.0, max_hp=50000.0, current_hp=50000.0, is_enemy=True, is_boss=False)
        sim = TurnSimulator([c, boss, mob], auto_ult=True)

        pol = TeamPolicy.from_dict(
            {
                "strategies": {
                    c.name: {
                        "scripted_turns": ["A@lowest_hp", "E@boss"],
                        "ult_rules": [{"when": {"type": "av_gte", "value": 50.0}, "target": "boss", "priority": 10}],
                    }
                }
            }
        )
        ctrl = PolicyController(pol).bind(sim)

        # 第 1 动在 AV < 50 时不应释放大招，普攻应选择 lowest_hp("Mob")
        dec1 = ctrl.decide_turn_action(c, is_natural_turn=True)
        self.assertEqual(dec1, (ActionKind.BASIC, ("Mob",)))
        self.assertEqual(ctrl.decide_ultimates([c]), [])

        # 推进到 AV >= 50 后应放行大招，且第 2 动选 E@boss
        sim.advance_clock(60.0)
        self.assertEqual(ctrl.decide_ultimates([c]), [(c.name, ("Boss",))])
        dec2 = ctrl.decide_turn_action(c, is_natural_turn=True)
        self.assertEqual(dec2, (ActionKind.SKILL, ("Boss",)))

    def test_controlled_memosprite_decide_insert_action(self) -> None:
        class _ControlledServantKit:
            is_player_controlled = True

            def _has_servant_skill02(self) -> bool:
                return True

        servant = Entity("死龙•测试", 165.0, is_memosprite=True, master_name="遐蝶")
        servant.kit = _ControlledServantKit()  # type: ignore[assignment]
        be_ent = Entity("场地机制", 100.0)
        be_ent.is_battle_event = True  # type: ignore[attr-defined]
        boss = Entity("首领", 100.0, max_hp=100000.0, current_hp=100000.0, is_enemy=True, is_boss=True)

        sim = TurnSimulator([servant, be_ent, boss])
        ctrl = PolicyController(TeamPolicy()).bind(sim)

        dec_sv = ctrl.decide_insert_action(servant.name)
        self.assertIsNotNone(dec_sv)
        self.assertEqual(dec_sv[0], ActionKind.SKILL)
        self.assertIsNone(ctrl.decide_insert_action(be_ent.name))

    def test_ally_extra_turn_decide_insert_action_respects_plan(self) -> None:
        from simulator.freerun import MemberPlan, PlanController, RotationPlan

        ally = Entity("流萤•测试", 160.0)
        be_ent = Entity("场地机制", 100.0)
        be_ent.is_battle_event = True  # type: ignore[attr-defined]
        boss = Entity("首领", 100.0, max_hp=100000.0, current_hp=100000.0, is_enemy=True, is_boss=True)

        sim = TurnSimulator([ally, be_ent, boss])
        plan = RotationPlan(members=(MemberPlan(member=ally.name, rotation="skill"),))
        ctrl = PlanController(plan).bind(sim)

        dec_ally = ctrl.decide_insert_action(ally.name)
        self.assertEqual(dec_ally, (ActionKind.SKILL, (boss.name,)))
        self.assertEqual(ctrl._turn_counts.get(ally.name), 1)
        self.assertIsNone(ctrl.decide_insert_action(be_ent.name))


class TestRealStageEndToEnd(unittest.TestCase):
    """基于真实 V2 面板与官方关卡的端到端自由仿真、MC 与 A/B 对照测试。"""

    @classmethod
    def setUpClass(cls) -> None:
        cls.roster = V2LogRoster.from_directory(ROOT_DIR / "battle_logs")
        cls.loader = GameDataLoader()
        cls.stage_factory = StageFactory(game_loader=cls.loader)

    def test_expected_mode_deterministic_and_invariants_moc_30126122(self) -> None:
        cfg = FreeRunConfig(
            stage_id=30126122,
            members=(
                MemberSpec("长夜月", policy="E"),
                MemberSpec("风堇", policy="EA"),
                MemberSpec("缇宝", policy="EAA"),
                MemberSpec("知更鸟•晴歌", policy="E"),
            ),
            crit_mode=CritMode.EXPECTED,
            seed=42,
            av_budget=200.0,
            max_steps=45,
            check_invariants=True,
        )
        res1 = run_battle(cfg, roster=self.roster, loader=self.loader, stage_factory=self.stage_factory)
        res2 = run_battle(cfg, roster=self.roster, loader=self.loader, stage_factory=self.stage_factory)

        self.assertGreater(res1.steps, 10)
        self.assertGreater(res1.total_damage, 0.0)
        self.assertGreater(res1.dpav, 0.0)
        self.assertGreater(len(res1.damage_by_owner), 0)
        self.assertGreater(len(res1.timeline), 0)
        # 期望暴击 + 相同种子严格确定性复现
        self.assertAlmostEqual(res1.total_damage, res2.total_damage, places=9)
        self.assertAlmostEqual(res1.final_av, res2.final_av, places=9)
        self.assertEqual(len(res1.timeline), len(res2.timeline))

    def test_pure_fiction_30325041_conditional_policy(self) -> None:
        pol = TeamPolicy(
            strategies={
                "长夜月": CharacterStrategy(
                    turn_rules=(ActionRule(sp_gte(2), "E"),),
                    fallback_cycle="EA",
                    ult_rules=(UltRule(always(), target="boss"),),
                ),
                "风堇": CharacterStrategy(fallback_cycle="E"),
                "缇宝": CharacterStrategy(fallback_cycle="EA"),
                "知更鸟•晴歌": CharacterStrategy(
                    fallback_cycle="E",
                    ult_rules=(UltRule(av_gte(20.0), priority=5),),
                ),
            }
        )
        cfg = FreeRunConfig(
            stage_id=30325041,
            members=("长夜月", "风堇", "缇宝", "知更鸟•晴歌"),
            extra_maze_buff_ids=(3031359,),
            policy=pol,
            crit_mode=CritMode.EXPECTED,
            av_budget=180.0,
            max_steps=40,
            check_invariants=True,
        )
        res = run_battle(cfg, roster=self.roster, loader=self.loader, stage_factory=self.stage_factory)
        self.assertGreater(res.steps, 8)
        self.assertGreater(res.total_damage, 0.0)
        self.assertIn("DPAV=", res.summary_text(include_timeline=True))

    def test_monte_carlo_compare_and_marginal_substats(self) -> None:
        base_cfg = FreeRunConfig(
            stage_id=30126122,
            members=("长夜月", "风堇", "缇宝", "知更鸟•晴歌"),
            crit_mode=CritMode.EXPECTED,
            av_budget=140.0,
            max_steps=25,
        )
        mc = run_monte_carlo(
            base_cfg,
            n_runs=4,
            base_seed=10,
            crit_mode=CritMode.SAMPLE,
            roster=self.roster,
            loader=self.loader,
            stage_factory=self.stage_factory,
        )
        self.assertEqual(mc.n_runs, 4)
        self.assertGreater(mc.mean_damage, 0.0)
        self.assertLessEqual(mc.p10_damage, mc.p50_damage + 1e-6)
        self.assertLessEqual(mc.p50_damage, mc.p90_damage + 1e-6)

        # CRN A/B & 边际词条分析：HP 倍率角色（长夜月）+1 暴伤 / +1 大生命均应正收益，+1 攻击无变化
        report = marginal_substat_analysis(
            base_cfg,
            "长夜月",
            substats=("crit_dmg", "hp_pct", "atk_pct"),
            rolls=1,
            n_runs=1,
            roster=self.roster,
            loader=self.loader,
            stage_factory=self.stage_factory,
        )
        self.assertEqual(len(report.deltas), 3)
        by_name = {d.name: d for d in report.deltas}
        cd_delta = next(d for k, d in by_name.items() if "crit_dmg" in k)
        hp_delta = next(d for k, d in by_name.items() if "hp_pct" in k)
        atk_delta = next(d for k, d in by_name.items() if "atk_pct" in k)
        self.assertGreater(cd_delta.damage_delta, 0.0)
        self.assertGreater(cd_delta.dpav_delta, 0.0)
        self.assertGreater(hp_delta.damage_delta, 0.0)
        self.assertGreater(hp_delta.dpav_delta, 0.0)
        self.assertAlmostEqual(atk_delta.damage_delta, 0.0, places=6)

        # 直接使用 compare_variants 对比显式大生命提升变体
        upgraded = base_cfg.with_overrides(
            members=(
                MemberSpec("长夜月", stat_deltas={"hp_pct": 0.05}),
                "风堇",
                "缇宝",
                "知更鸟•晴歌",
            )
        )
        cmp_rep = compare_variants(
            base_cfg,
            {"+5%HP": upgraded},
            n_runs=1,
            roster=self.roster,
            loader=self.loader,
            stage_factory=self.stage_factory,
        )
        self.assertEqual(len(cmp_rep.deltas), 1)
        self.assertGreater(cmp_rep.deltas[0].damage_delta, 0.0)
        self.assertGreater(cmp_rep.deltas[0].dpav_delta, 0.0)


class TestUltWindows(unittest.TestCase):
    """全量 7 类大招插队窗口（含回合初、开战、切波、回合末前/后）与条件 DSL 验证。"""

    @classmethod
    def setUpClass(cls) -> None:
        cls.roster = V2LogRoster.from_directory(ROOT_DIR / "battle_logs")
        cls.loader = GameDataLoader()
        cls.stage_factory = StageFactory(game_loader=cls.loader)

    def test_turn_begin_window_casts_ult_before_primary_action(self) -> None:
        c = build_vm_entity("缇宝", loader=self.loader)
        c.energy = c.max_energy
        boss = Entity("Boss", 50.0, max_hp=200000.0, current_hp=200000.0, is_enemy=True, is_boss=True)
        sim = TurnSimulator([c, boss], auto_ult=True)

        pol = TeamPolicy(
            strategies={
                c.name: CharacterStrategy(
                    fallback_cycle="A",
                    ult_rules=(UltRule(all_of(in_window(UltWindow.TURN_BEGIN), turn_actor_is("self")), target="boss"),),
                )
            }
        )
        PolicyController(pol).bind(sim)
        sim.step()

        seq: list[tuple[str, str, str]] = []
        for ev in sim.event_bus.history:
            if isinstance(ev, TurnBeginEvent) and ev.actor_name == c.name:
                seq.append(("turn_begin", ev.actor_name, ""))
            elif isinstance(ev, ActionExecuteEvent) and ev.actor_name == c.name:
                k = getattr(getattr(ev, "action_kind", None), "name", "")
                seq.append(("action", k, ev.action_type))
            elif isinstance(ev, TurnEndEvent) and ev.actor_name == c.name:
                seq.append(("turn_end", ev.actor_name, ""))

        actions = [x[1] for x in seq if x[0] == "action"]
        self.assertIn("ULTIMATE", actions)
        self.assertIn("BASIC", actions)
        self.assertEqual(seq[0][0], "turn_begin")
        self.assertLess(actions.index("ULTIMATE"), actions.index("BASIC"))
        self.assertEqual(seq[-1][0], "turn_end")

    def test_pre_turn_end_vs_turn_end_windows(self) -> None:
        for target_win, expected_order in (
            (UltWindow.PRE_TURN_END, ["turn_begin", "BASIC", "ULTIMATE", "turn_end"]),
            (UltWindow.TURN_END, ["turn_begin", "BASIC", "turn_end", "ULTIMATE"]),
        ):
            with self.subTest(window=target_win.value):
                c = build_vm_entity("缇宝", loader=self.loader)
                c.energy = c.max_energy
                boss = Entity("Boss", 50.0, max_hp=200000.0, current_hp=200000.0, is_enemy=True, is_boss=True)
                sim = TurnSimulator([c, boss], auto_ult=True)
                pol = TeamPolicy(
                    strategies={
                        c.name: CharacterStrategy(
                            fallback_cycle="A",
                            ult_rules=(UltRule(in_window(target_win), target="boss"),),
                        )
                    }
                )
                PolicyController(pol).bind(sim)
                sim.step()

                tags: list[str] = []
                for ev in sim.event_bus.history:
                    if isinstance(ev, TurnBeginEvent) and ev.actor_name == c.name:
                        tags.append("turn_begin")
                    elif isinstance(ev, TurnEndEvent) and ev.actor_name == c.name:
                        tags.append("turn_end")
                    elif isinstance(ev, ActionExecuteEvent) and ev.actor_name == c.name:
                        k = getattr(getattr(ev, "action_kind", None), "name", "")
                        if k in ("BASIC", "ULTIMATE"):
                            tags.append(k)
                self.assertEqual(tags, expected_order)

    def test_battle_start_and_wave_start_windows(self) -> None:
        # 1) BATTLE_START：即使 max_steps=0，开战瞬间 AV=0 也能释放指定开场大招
        pol_bs = TeamPolicy(
            strategies={
                "缇宝": CharacterStrategy(
                    fallback_cycle="A",
                    ult_rules=(UltRule(in_window(UltWindow.BATTLE_START), target="boss"),),
                )
            }
        )
        cfg_bs = FreeRunConfig(
            stage_id=30126122,
            members=(
                "长夜月",
                "风堇",
                MemberSpec("缇宝", initial_energy=120.0),
                "知更鸟•晴歌",
            ),
            policy=pol_bs,
            max_steps=0,
            check_invariants=True,
        )
        res_bs = run_battle(cfg_bs, roster=self.roster, loader=self.loader, stage_factory=self.stage_factory)
        self.assertGreaterEqual(res_bs.ult_counts.get("缇宝", 0), 1)
        bs_ults = [r for r in res_bs.timeline if r.actor_name == "缇宝" and r.action_type.startswith("Ultimate")]
        self.assertTrue(bs_ults and bs_ults[0].av == 0.0)

        # 2) WAVE_START：整段第 1 波严格憋大，切入第 2 波瞬间（在 Wave 2 首动之前）自动插大
        pol_ws = TeamPolicy(
            strategies={
                "长夜月": CharacterStrategy(fallback_cycle="E"),
                "风堇": CharacterStrategy(fallback_cycle="E"),
                "缇宝": CharacterStrategy(
                    fallback_cycle="EA",
                    ult_rules=(UltRule(all_of(in_window(UltWindow.WAVE_START), wave_eq(2)), target="boss"),),
                ),
                "知更鸟•晴歌": CharacterStrategy(fallback_cycle="E"),
            }
        )
        cfg_ws = FreeRunConfig(
            stage_id=30126122,
            members=(
                "长夜月",
                "风堇",
                MemberSpec("缇宝", initial_energy=120.0),
                "知更鸟•晴歌",
            ),
            policy=pol_ws,
            av_budget=200.0,
            max_steps=35,
            check_invariants=True,
        )
        res_ws = run_battle(cfg_ws, roster=self.roster, loader=self.loader, stage_factory=self.stage_factory)
        self.assertEqual(res_ws.final_wave, 2)
        w1_tribbie_ults = [r for r in res_ws.timeline if r.wave == 1 and r.actor_name == "缇宝" and r.action_type.startswith("Ultimate")]
        self.assertEqual(w1_tribbie_ults, [])
        w2_records = [r for r in res_ws.timeline if r.wave == 2]
        self.assertGreater(len(w2_records), 0)
        w2_non_entry = [r for r in w2_records if not r.action_type.startswith("BattleEventAbility_")]
        self.assertGreater(len(w2_non_entry), 0)
        self.assertEqual(w2_non_entry[0].actor_name, "缇宝")
        self.assertTrue(w2_non_entry[0].action_type.startswith("Ultimate"))
        self.assertAlmostEqual(w2_non_entry[0].av, w2_records[0].av, places=6)

    def test_window_conditions_from_dict(self) -> None:
        c = build_vm_entity("缇宝", loader=self.loader)
        boss = Entity("Boss", 50.0, max_hp=100000.0, current_hp=100000.0, is_enemy=True, is_boss=True)
        sim = TurnSimulator([c, boss])
        bridge = StateBridge(sim)

        ctx_enemy = DecisionContext(
            sim=sim,
            bridge=bridge,
            actor=c,
            window="after_followup",
            turn_actor_name="Boss",
            trigger_actor_name=c.name,
        )
        ctx_ally = DecisionContext(sim=sim, bridge=bridge, actor=c, window="battle_start", turn_actor_name=c.name)

        c_win = condition_from_spec({"type": "in_window", "windows": ["after_followup", "wave_start"]})
        c_bs = condition_from_spec("window==battle_start")
        c_enemy = condition_from_spec({"type": "turn_actor_is", "owner": "boss"})
        c_trig = condition_from_spec({"type": "trigger_actor_is", "owner": "self"})
        c_is_e = condition_from_spec("turn_actor_is_enemy")
        c_is_a = condition_from_spec("turn_actor_is_ally")

        self.assertTrue(c_win(ctx_enemy))
        self.assertFalse(c_win(ctx_ally))
        self.assertTrue(c_bs(ctx_ally))
        self.assertTrue(c_enemy(ctx_enemy))
        self.assertTrue(c_trig(ctx_enemy))
        self.assertTrue(c_is_e(ctx_enemy))
        self.assertFalse(c_is_a(ctx_enemy))
        self.assertTrue(c_is_a(ctx_ally))

    def test_after_ultimate_and_after_followup_drain_windows(self) -> None:
        from simulator.actions import ActionScheduleCategory

        a = build_vm_entity("缇宝", loader=self.loader)
        b = build_vm_entity("星期日", loader=self.loader)
        boss = Entity("Boss", 50.0, max_hp=200000.0, current_hp=200000.0, is_enemy=True, is_boss=True)
        a.energy = a.max_energy
        b.energy = b.max_energy

        # 1) AFTER_ULTIMATE：B 仅在 A 终结技结算完成后立刻插大
        sim = TurnSimulator([a, b, boss], auto_ult=True)
        pol = TeamPolicy(
            strategies={
                a.name: CharacterStrategy(
                    fallback_cycle="A",
                    ult_rules=(UltRule(in_window(UltWindow.BATTLE_START), target="boss"),),
                ),
                b.name: CharacterStrategy(
                    fallback_cycle="A",
                    ult_rules=(
                        UltRule(
                            all_of(in_window(UltWindow.AFTER_ULTIMATE), trigger_actor_is(a.name)),
                            target=f"ally:{a.name}",
                        ),
                    ),
                ),
            }
        )
        ctrl = PolicyController(pol).bind(sim)
        ctrl.poll_window(UltWindow.BATTLE_START)

        ult_order = [
            ev.actor_name
            for ev in sim.event_bus.history
            if isinstance(ev, ActionExecuteEvent) and getattr(ev, "action_kind", None) == ActionKind.ULTIMATE
        ]
        self.assertEqual(ult_order, [a.name, b.name])

        # 2) AFTER_FOLLOWUP：在敌方回合内我方触发追击后，B 仅在 AFTER_FOLLOWUP 且 trigger_actor 为 A 时插大
        a2 = build_vm_entity("缇宝", loader=self.loader)
        b2 = build_vm_entity("星期日", loader=self.loader)
        boss2 = Entity("Boss", 50.0, max_hp=200000.0, current_hp=200000.0, is_enemy=True, is_boss=True)
        b2.energy = b2.max_energy
        sim2 = TurnSimulator([a2, b2, boss2], auto_ult=True)
        sim2._current_turn_entity = boss2
        pol2 = TeamPolicy(
            strategies={
                a2.name: CharacterStrategy(fallback_cycle="A", auto_ult=False),
                b2.name: CharacterStrategy(
                    fallback_cycle="A",
                    ult_rules=(
                        UltRule(
                            all_of(
                                in_window(UltWindow.AFTER_FOLLOWUP),
                                trigger_actor_is(a2.name),
                                turn_actor_is_enemy(),
                            ),
                            target=f"ally:{a2.name}",
                        ),
                    ),
                ),
            }
        )
        PolicyController(pol2).bind(sim2)
        sim2.scheduler.enqueue(
            actor_id=a2.name,
            callback=lambda: None,
            name="TestFUA",
            category=ActionScheduleCategory.FOLLOW_UP,
            action_kind=ActionKind.FOLLOW_UP,
        )
        sim2.scheduler.drain()

        seq2 = [
            (ev.actor_name, getattr(ev, "action_kind", None))
            for ev in sim2.event_bus.history
            if isinstance(ev, ActionExecuteEvent)
        ]
        # 星期日施放终结技后会合理触发缇宝天赋（MAvatar_Tribbie_00_Passive_Listen）追击，因此断言前两动与唯一终结技
        self.assertEqual(seq2[:2], [(a2.name, ActionKind.FOLLOW_UP), (b2.name, ActionKind.ULTIMATE)])
        self.assertEqual([x for x in seq2 if x[1] == ActionKind.ULTIMATE], [(b2.name, ActionKind.ULTIMATE)])


class TestInteractiveMode(unittest.TestCase):
    """交互式手操模式（动作选择、憋大/连大、HUD/Buff 查看、托管与安全退出）测试。"""

    @classmethod
    def setUpClass(cls) -> None:
        cls.roster = V2LogRoster.from_directory(ROOT_DIR / "battle_logs")
        cls.loader = GameDataLoader()
        cls.stage_factory = StageFactory(game_loader=cls.loader)

    def test_interactive_battle_manual_actions_ult_inspect_and_auto(self) -> None:
        cfg = FreeRunConfig(
            stage_id=30126122,
            members=(
                "长夜月",
                "风堇",
                MemberSpec("缇宝", initial_energy=120.0),
                "知更鸟•晴歌",
            ),
            max_steps=8,
            av_budget=120.0,
            check_invariants=True,
        )
        outputs: list[str] = []
        turn_script = iter(["s", "m 0", "a 0", "e 0", "auto"])
        ult_prompts = 0

        def _fake_input(prompt: str) -> str:
            nonlocal ult_prompts
            if "目标编号" in prompt:
                return "0"
            if "选择释放编号" in prompt:
                ult_prompts += 1
                return "n" if ult_prompts == 1 else "0"
            try:
                return next(turn_script)
            except StopIteration:
                return "auto"

        res, decisions = run_interactive_battle(
            cfg,
            roster=self.roster,
            loader=self.loader,
            stage_factory=self.stage_factory,
            input_fn=_fake_input,
            output_fn=outputs.append,
        )
        joined = "\n".join(outputs)
        self.assertIn("[我方]", joined)
        self.assertIn("[敌方]", joined)
        self.assertIn("Modifier", joined)
        self.assertGreater(res.total_damage, 0.0)
        actions = [d["action"] for d in decisions]
        self.assertIn("BASIC", actions)
        self.assertIn("SKILL", actions)
        self.assertIn("ULTIMATE", actions)

    def test_interactive_battle_quit_cleanly(self) -> None:
        cfg = FreeRunConfig(
            stage_id=30126122,
            members=("长夜月", "风堇", "缇宝", "知更鸟•晴歌"),
            max_steps=10,
            av_budget=150.0,
        )
        res, _decisions = run_interactive_battle(
            cfg,
            roster=self.roster,
            loader=self.loader,
            stage_factory=self.stage_factory,
            input_fn=lambda _p: "q",
            output_fn=lambda _s: None,
        )
        self.assertLessEqual(res.steps, 1)


class TestM3M4ToolboxOptimizations(unittest.TestCase):
    """验证借鉴优化落地：两阶段面板溯源、声明式 Plan、受击敏感度、score_only/AV早停与多路搜轴裁剪。"""

    @classmethod
    def setUpClass(cls) -> None:
        cls.roster = V2LogRoster.from_directory(ROOT_DIR / "battle_logs")
        cls.loader = GameDataLoader()
        cls.stage_factory = StageFactory(game_loader=cls.loader)

    def test_panel_two_pass_base_spd_sources_and_card_vs_battle_view(self) -> None:
        from simulator.db.calculator import StatCalculator, compute_panel_core

        # Pass 1: base_spd 增量先进入基础白值，Pass 2: spd_pct 乘在 (base_spd + base_spd_delta) 上
        primary, _ = compute_panel_core(
            base_hp=1000.0,
            base_atk=500.0,
            base_def=400.0,
            base_spd=100.0,
            traces={"base_spd": 10.0},
            lc_passive={"spd_pct": 0.12},
            relic_pct={},
            relic_flat={"spd": 5.0},
            set_bonuses={},
            element="Physical",
        )
        self.assertAlmostEqual(primary["spd"].base_white, 110.0, places=6)
        self.assertAlmostEqual(primary["spd"].final_value, 110.0 * 1.12 + 5.0, places=6)

        # view="card" 与 view="battle" 局外/局内条件增益分离 + sources 溯源
        avatar_raw = {"avatar_id": 1006, "level": 80, "promotion": 6}
        lc_raw = {"item_id": 23007, "level": 80, "promotion": 6, "rank": 1}
        card_panel, card_lc, _ = StatCalculator.calculate(
            avatar_raw,
            lc_raw,
            [],
            view="card",
            conditional_lc_passive={"crit_rate": 0.12},
            conditional_set_bonuses={"spd_pct": 0.06},
        )
        battle_panel, battle_lc, _ = StatCalculator.calculate(
            avatar_raw,
            lc_raw,
            [],
            view="battle",
            conditional_lc_passive={"crit_rate": 0.12},
            conditional_set_bonuses={"spd_pct": 0.06},
        )
        self.assertEqual(card_panel.view, "card")
        self.assertEqual(battle_panel.view, "battle")
        self.assertAlmostEqual(battle_panel.crit_rate - card_panel.crit_rate, 0.12, places=6)
        self.assertGreater(battle_panel.spd, card_panel.spd)
        self.assertIn("hp", battle_panel.sources)
        self.assertTrue(any(s.in_battle_only for s in battle_panel.sources.get("crit_rate", [])))
        self.assertFalse(any(s.in_battle_only for s in card_panel.sources.get("crit_rate", [])))
        self.assertIn("仅局内", battle_panel.format_sources("crit_rate"))
        # 验证基础暴击率等基础属性进入 sources，可加和还原，且 EquippedLightCone.passive_stats 不被局内条件增益污染
        self.assertAlmostEqual(sum(s.value for s in card_panel.sources.get("crit_rate", [])), card_panel.crit_rate, places=6)
        self.assertIsNotNone(card_lc)
        self.assertIsNotNone(battle_lc)
        self.assertEqual(battle_lc.passive_stats, card_lc.passive_stats)

        # 跨命途光锥（银狼 1006 装备毁灭光锥 23002）时，view="battle" 的 conditional_lc_passive 同样应被命途门禁屏蔽
        offpath_lc_raw = {"item_id": 23002, "level": 80, "promotion": 6, "rank": 1}
        off_card, _, _ = StatCalculator.calculate(
            avatar_raw,
            offpath_lc_raw,
            [],
            view="card",
            conditional_lc_passive={"crit_rate": 0.12},
        )
        off_battle, off_lc, _ = StatCalculator.calculate(
            avatar_raw,
            offpath_lc_raw,
            [],
            view="battle",
            conditional_lc_passive={"crit_rate": 0.12},
        )
        self.assertAlmostEqual(off_battle.crit_rate, off_card.crit_rate, places=6)
        self.assertEqual(off_lc.passive_stats, {})

    def test_declarative_rotation_plan_hash_lock_and_controller(self) -> None:
        from simulator.freerun import MemberPlan, PlanController, PlanLock, RotationPlan, UltAnchor

        p1 = RotationPlan(
            members=(
                MemberPlan(
                    member="缇宝",
                    rotation="skill-every-2",
                    actions={2: "skill", 1: "basic"},
                    ult_delays={1: UltAnchor(window=UltWindow.TURN_BEGIN.value)},
                ),
            ),
            aim="boss",
            lock=PlanLock(actions={"缇宝": 1}, ults={"缇宝": 1}),
        )
        p2 = RotationPlan.from_dict(p1.to_canonical_dict())
        self.assertEqual(p1.canonical_key(), p2.canonical_key())
        self.assertTrue(p1.lock.is_action_locked("缇宝", 1))
        self.assertFalse(p1.lock.is_action_locked("缇宝", 2))
        self.assertTrue(p1.lock.is_ult_locked("缇宝", 1))

        # 验证 PlanController 执行稀疏动作覆写且不导致基础循环相位漂移
        c = build_vm_entity("缇宝", loader=self.loader)
        c.energy = c.max_energy
        boss = Entity("Boss", 50.0, max_hp=200000.0, current_hp=200000.0, is_enemy=True, is_boss=True)
        sim = TurnSimulator([c, boss], auto_ult=True)
        ctrl = PlanController(p1).bind(sim)
        self.assertEqual(ctrl.decide_turn_action(c)[0], ActionKind.BASIC)
        self.assertEqual(ctrl.decide_turn_action(c)[0], ActionKind.SKILL)
        self.assertEqual(ctrl.decide_turn_action(c)[0], ActionKind.SKILL)
        self.assertEqual(ctrl.decide_turn_action(c)[0], ActionKind.BASIC)

        # 验证相位锁测试：actions={1: "skill"} + rotation="skill-every-2" ("EA") 在 1..4 动恒为 SKILL, BASIC, SKILL, BASIC
        p_phase = RotationPlan(
            members=(MemberPlan(member="缇宝", rotation="skill-every-2", actions={1: "skill"}),)
        )
        ctrl_phase = PlanController(p_phase).bind(sim)
        self.assertEqual(
            [ctrl_phase.decide_turn_action(c)[0] for _ in range(4)],
            [ActionKind.SKILL, ActionKind.BASIC, ActionKind.SKILL, ActionKind.BASIC],
        )

        # 切回 p1 控制并验证延大锚点与 pending ultimate 不重复累加 _ult_cast_counts
        ctrl = PlanController(p1).bind(sim)
        sim._ult_window = UltWindow.AFTER_ACTION.value
        self.assertEqual(ctrl.decide_ultimates([c]), [])
        sim._ult_window = UltWindow.TURN_BEGIN.value
        self.assertEqual(len(ctrl.decide_ultimates([c])), 1)
        # 仅仅 enqueue（尚未实际施放）时不应提前增加 _ult_cast_counts；待在队列中也不应再被 decide_ultimates 选中
        sim.request_ultimate(c.name)
        self.assertTrue(sim.scheduler.has_pending_ultimate(c.name))
        self.assertEqual(ctrl._ult_cast_counts.get(c.name, 0), 0)
        self.assertEqual(ctrl.decide_ultimates([c]), [])
        sim.scheduler.drain()
        self.assertEqual(ctrl._ult_cast_counts.get(c.name, 0), 1)

    def test_hit_sensitivity_retarget_override_and_report(self) -> None:
        from simulator.freerun import analyze_hit_sensitivity

        # 1) 验证 FreeRunRNG 单次受击覆写与事件记录
        a1 = Entity("我方A", 100.0, base_aggro=150.0, is_enemy=False)
        a2 = Entity("我方B", 100.0, base_aggro=75.0, is_enemy=False)
        enemy = Entity("敌方", 100.0, is_enemy=True)
        sim = TurnSimulator([a1, a2, enemy])
        rng = FreeRunRNG(
            seed=7,
            deterministic_targets=True,
            enemy_retarget_overrides={0: "我方B"},
            record_enemy_targets=True,
        )
        rng.attach(sim)
        picked0 = sim.target_provider(enemy, [a1, a2], 0)
        picked1 = sim.target_provider(enemy, [a1, a2], 0)
        self.assertEqual(picked0.name, "我方B")
        self.assertEqual(picked1.name, "我方A")
        self.assertEqual(len(rng.enemy_target_events), 2)
        self.assertTrue(rng.enemy_target_events[0].overridden)
        self.assertFalse(rng.enemy_target_events[1].overridden)

        # 2) 真实关卡端到端受击敏感度分析（小预算快测）
        cfg = FreeRunConfig(
            stage_id=30126122,
            members=("长夜月", "风堇", "缇宝", "知更鸟•晴歌"),
            crit_mode=CritMode.EXPECTED,
            seed=42,
            av_budget=120.0,
            max_steps=20,
        )
        rep = analyze_hit_sensitivity(
            cfg,
            max_hits=2,
            mc_runs=2,
            roster=self.roster,
            loader=self.loader,
            stage_factory=self.stage_factory,
        )
        self.assertEqual(rep.mc_runs, 2)
        self.assertIsNotNone(rep.mc_clear_rate)
        summary_txt = rep.summary_text()
        self.assertIn("受击目标敏感度报告", summary_txt)
        self.assertIn("crit=expected", summary_txt)

    def test_score_only_early_stop_av_and_lexicographic_searcher(self) -> None:
        from simulator.freerun import (
            MemberPlan,
            PlanLock,
            RotationPlan,
            RotationSearcher,
            SearchOutcome,
            compare_outcomes,
        )

        # 1) 验证 score_only 与 early_stop_av 真实仿真行为
        cfg_full = FreeRunConfig(
            stage_id=30126122,
            members=("长夜月", "风堇", "缇宝", "知更鸟•晴歌"),
            crit_mode=CritMode.EXPECTED,
            seed=42,
            av_budget=150.0,
            max_steps=25,
        )
        res_full = run_battle(cfg_full, roster=self.roster, loader=self.loader, stage_factory=self.stage_factory)
        res_fast = run_battle(
            cfg_full.with_overrides(score_only=True),
            roster=self.roster,
            loader=self.loader,
            stage_factory=self.stage_factory,
        )
        self.assertEqual(res_fast.timeline, ())
        self.assertAlmostEqual(res_fast.total_damage, res_full.total_damage, places=6)
        self.assertAlmostEqual(res_fast.final_av, res_full.final_av, places=6)

        res_cut = run_battle(
            cfg_full.with_overrides(score_only=True, early_stop_av=40.0),
            roster=self.roster,
            loader=self.loader,
            stage_factory=self.stage_factory,
        )
        self.assertTrue(res_cut.early_stopped)
        self.assertLessEqual(res_cut.final_av, 40.0 + 1e-6)

        # 2) 验证字典序比较器
        o_clear_fast = SearchOutcome(True, 0, 95.0, 0, 0.0, 1_000_000.0, 2, 3, 1)
        o_clear_slow = SearchOutcome(True, 0, 110.0, 0, 0.0, 1_200_000.0, 1, 2, 0)
        o_clear_down = SearchOutcome(True, 1, 80.0, 0, 0.0, 1_500_000.0, 1, 2, 0)
        o_fail = SearchOutcome(False, 0, 150.0, 1, 0.12, 900_000.0, 2, 2, 0)
        self.assertLess(compare_outcomes(o_clear_fast, o_clear_slow), 0)
        self.assertLess(compare_outcomes(o_clear_slow, o_clear_down), 0)
        self.assertLess(compare_outcomes(o_clear_down, o_fail), 0)

        # 3) 验证 RotationSearcher 多路探索 + 精炼 + 前缀锁 + 极简裁剪 + BasicReason
        base_plan = RotationPlan(
            members=(
                MemberPlan("主C", rotation="basic", actions={1: "skill", 3: "basic"}),
                MemberPlan("辅助", rotation="basic"),
            ),
            lock=PlanLock(actions={"主C": 1}),
        )

        def _fake_eval(plan: RotationPlan, early_av: Optional[float]) -> SearchOutcome:
            mc = plan.get_member("主C")
            sup = plan.get_member("辅助")
            # 只有当 主C.action#2 == "skill" 且 辅助.rotation == "skill" 时可极速通关 (AV=90)
            has_key_act = mc is not None and mc.actions.get(2) == "skill"
            has_key_rot = sup is not None and sup.rotation == "skill"
            if has_key_act and has_key_rot:
                av, dmg, cleared = 90.0, 2_000_000.0, True
            elif has_key_act or has_key_rot:
                av, dmg, cleared = 125.0, 1_500_000.0, True
            else:
                av, dmg, cleared = 150.0, 1_000_000.0, False
            if early_av is not None and av > early_av + 1e-6:
                return SearchOutcome(False, 0, early_av, 0, 0.3, dmg * 0.5, 2, 2, plan.override_count(), early_stopped=True)
            return SearchOutcome(cleared, 0, av, 0, 0.0 if cleared else 0.2, dmg, 1, 2, plan.override_count())

        searcher = RotationSearcher(cfg_full, base_plan=base_plan, evaluator=_fake_eval)
        s_res = searcher.search(
            lanes=2,
            explore_budget_per_lane=6,
            refine_budget=20,
            refine_top_k=1,
            max_action_idx=3,
            max_ult_idx=1,
            seed=123,
            simplify=True,
        )
        self.assertTrue(s_res.simplified_outcome.cleared)
        self.assertAlmostEqual(s_res.simplified_outcome.final_av, 90.0, places=4)
        # 锁定的 action#1 必须保留，无影响的 action#3 应被极简裁剪掉
        mc_final = s_res.simplified_plan.get_member("主C")
        self.assertIsNotNone(mc_final)
        self.assertEqual(mc_final.actions.get(1), "skill")
        self.assertEqual(mc_final.actions.get(2), "skill")
        self.assertNotIn(3, mc_final.actions)
        self.assertGreaterEqual(len(s_res.reasons), 1)
        self.assertIn("极简裁剪报告", s_res.summary_text())

        # 4) 紧预算精炼防饥饿：4 人队 max_evals=12 时，交错邻域能触及单动翻转/延大而不被循环全占满
        team4_base = RotationPlan(
            members=tuple(MemberPlan(f"角色{i}", rotation="skill-every-3") for i in range(4)),
        )
        probed_actions_or_ults: list[RotationPlan] = []

        def _probe_eval(plan: RotationPlan, _early: Optional[float]) -> SearchOutcome:
            if any(m.actions or m.ult_delays for m in plan.members):
                probed_actions_or_ults.append(plan)
            return SearchOutcome(False, 0, 150.0, 1, 0.5, 100.0, 1, 2, plan.override_count())

        probe_searcher = RotationSearcher(cfg_full, base_plan=team4_base, evaluator=_probe_eval)
        probe_searcher.refine_plan(team4_base, max_evals=12, max_action_idx=2, max_ult_idx=1)
        self.assertGreater(len(probed_actions_or_ults), 0)

        # 5) 极简裁剪防累积漂移与跨轮次退化拦截（0T 149.98 -> 1T 150.01 即使 AV 差 < 0.05 也不允许裁掉）
        drift_plan = RotationPlan(
            members=(
                MemberPlan("C1", rotation="skill-every-2", actions={1: "skill", 2: "basic", 3: "skill"}),
            )
        )

        def _drift_eval(plan: RotationPlan, _early: Optional[float]) -> SearchOutcome:
            acts = plan.members[0].actions
            # 1: 删 action#1 -> AV=149.99, cycle=0（+0.03，在 0.05 容忍内）
            # 2: 再删 action#2 -> AV=150.02, cycle=1（跨 0T->1T，绝对不可接受，且总漂移也 >0.05）
            missing = (1 not in acts) + (2 not in acts) + (3 not in acts)
            av = 149.96 + 0.03 * missing
            cyc = 0 if av <= 150.0 else 1
            return SearchOutcome(True, 0, av, cyc, 0.0, 1_000_000.0, 1, 2, plan.override_count())

        drift_searcher = RotationSearcher(cfg_full, base_plan=drift_plan, evaluator=_drift_eval)
        simp_drift, simp_drift_out, _ = drift_searcher.simplify_plan(drift_plan, av_tolerance=0.05)
        self.assertEqual(simp_drift_out.final_cycle, 0)
        self.assertLessEqual(simp_drift_out.final_av, 149.96 + 0.05 + 1e-9)
        self.assertGreaterEqual(len(simp_drift.members[0].actions), 1)

        # 6) 早停缓存命中与放宽上限重测验证
        cache_calls: list[Optional[float]] = []

        def _early_eval(plan: RotationPlan, early_av: Optional[float]) -> SearchOutcome:
            cache_calls.append(early_av)
            if early_av is not None and early_av < 120.0:
                return SearchOutcome(False, 0, early_av - 2.0, 0, 0.5, 500_000.0, 1, 1, plan.override_count(), early_stopped=True)
            return SearchOutcome(True, 0, 130.0, 0, 0.0, 1_500_000.0, 1, 2, plan.override_count(), early_stopped=False)

        cache_searcher = RotationSearcher(cfg_full, base_plan=team4_base, evaluator=_early_eval)
        out_cut1 = cache_searcher.evaluate(team4_base, early_stop_av=100.0)
        self.assertTrue(out_cut1.early_stopped)
        out_cut2 = cache_searcher.evaluate(team4_base, early_stop_av=95.0)
        self.assertTrue(out_cut2.early_stopped)
        self.assertEqual(cache_searcher.cache_hits, 1)  # 更紧上限命中早停缓存
        out_full = cache_searcher.evaluate(team4_base, early_stop_av=None)
        self.assertFalse(out_full.early_stopped)
        self.assertEqual(len(cache_calls), 2)

    def test_rotation_searcher_real_battle_smoke(self) -> None:
        from simulator.freerun import MemberPlan, RotationPlan, RotationSearcher, RotationSearchResult

        cfg = FreeRunConfig(
            stage_id=30126122,
            members=("长夜月", "风堇", "缇宝", "知更鸟•晴歌"),
            crit_mode=CritMode.EXPECTED,
            seed=42,
            av_budget=100.0,
            max_steps=12,
        )
        base_plan = RotationPlan(
            members=(
                MemberPlan("长夜月", rotation="skill"),
                MemberPlan("风堇", rotation="skill-every-2"),
                MemberPlan("缇宝", rotation="skill-every-3"),
                MemberPlan("知更鸟•晴歌", rotation="skill"),
            )
        )
        searcher = RotationSearcher(
            cfg,
            base_plan=base_plan,
            roster=self.roster,
            loader=self.loader,
            stage_factory=self.stage_factory,
        )
        res = searcher.search(
            lanes=1,
            explore_budget_per_lane=2,
            refine_budget=3,
            refine_top_k=1,
            max_action_idx=3,
            max_ult_idx=1,
            seed=42,
            simplify=True,
        )
        self.assertIsInstance(res, RotationSearchResult)
        self.assertGreaterEqual(res.evaluations, 1)
        self.assertIn("M4 自动搜轴与极简裁剪报告", res.summary_text())

    def test_structured_pairs_pacing_and_parallel_workers(self) -> None:
        from simulator.freerun import (
            MemberPlan,
            PlanLock,
            RotationPlan,
            RotationSearcher,
            RotationSearchResult,
            SearchOutcome,
            UltAnchor,
        )

        lock = PlanLock(actions={"长夜月": 2}, ults={"长夜月": 1})
        base_plan = RotationPlan(
            members=(
                MemberPlan("长夜月", rotation="skill", actions={1: "skill", 2: "basic"}),
                MemberPlan("风堇", rotation="skill-every-2"),
                MemberPlan("缇宝", rotation="skill-every-3"),
                MemberPlan("知更鸟•晴歌", rotation="basic-every-2"),
            ),
            lock=lock,
        )
        cfg = FreeRunConfig(
            stage_id=30126122,
            members=("长夜月", "风堇", "缇宝", "知更鸟•晴歌"),
            crit_mode=CritMode.EXPECTED,
            seed=42,
            av_budget=100.0,
            max_steps=12,
        )

        # 1) 验证结构化 Pacing 候选（boss 锚点必为 action=None）与成对换点候选严守 PlanLock
        dummy_searcher = RotationSearcher(cfg, base_plan=base_plan, evaluator=lambda p, _: SearchOutcome(True, 0, 120.0, 0, 0.0, 1_000_000.0, 1, 2, p.override_count()))
        pacing_cands = dummy_searcher._extract_pacing_candidates(base_plan, None, max_ult_idx=2)
        self.assertGreater(len(pacing_cands), 0)
        for p_cand in pacing_cands:
            locked_m = p_cand.get_member("长夜月")
            assert locked_m is not None
            self.assertNotIn(1, locked_m.ult_delays)
            for m in p_cand.members:
                for anch in m.ult_delays.values():
                    if anch.actor == "boss":
                        self.assertIsNone(anch.action)

        paired_flips = dummy_searcher._extract_paired_action_flips(base_plan, None, max_action_idx=3, max_pairs=8)
        self.assertGreater(len(paired_flips), 0)
        for fp in paired_flips:
            lm = fp.get_member("长夜月")
            assert lm is not None
            self.assertEqual(lm.actions.get(1), "skill")
            self.assertEqual(lm.actions.get(2), "basic")

        # 2) 验证真多进程 Worker 池 (workers=2) 与串行在真实战斗下同预算结构化搜索可复现且无错误
        searcher_ser = RotationSearcher(
            cfg,
            base_plan=base_plan,
            roster=self.roster,
            loader=self.loader,
            stage_factory=self.stage_factory,
        )
        res_ser = searcher_ser.search(
            workers=1,
            lanes=2,
            explore_budget_per_lane=2,
            single_budget=3,
            pair_budget=2,
            pacing_budget=2,
            refine_budget=4,
            refine_top_k=1,
            max_action_idx=3,
            max_ult_idx=1,
            seed=42,
            simplify=True,
        )
        searcher_par = RotationSearcher(
            cfg,
            base_plan=base_plan,
            roster=self.roster,
            loader=self.loader,
            stage_factory=self.stage_factory,
        )
        res_par = searcher_par.search(
            workers=2,
            lanes=2,
            explore_budget_per_lane=2,
            single_budget=3,
            pair_budget=2,
            pacing_budget=2,
            refine_budget=4,
            refine_top_k=1,
            max_action_idx=3,
            max_ult_idx=1,
            seed=42,
            simplify=True,
        )
        self.assertIsInstance(res_par, RotationSearchResult)
        self.assertEqual(res_ser.workers_used, 1)
        self.assertGreaterEqual(res_par.workers_used, 2)
        self.assertGreaterEqual(res_par.elapsed_s, 0.0)
        self.assertGreaterEqual(res_par.evaluations, 4)
        self.assertLessEqual(res_par.simplified_outcome.sort_key(), res_par.baseline_outcome.sort_key())
        self.assertIn("并发进程=", res_par.summary_text())
        for m in res_par.simplified_plan.members:
            if m.member == "长夜月":
                self.assertEqual(m.actions.get(1), "skill")
                self.assertEqual(m.actions.get(2), "basic")
                self.assertNotIn(1, m.ult_delays)

    def test_challenge_mode_detection_and_scoring_modes(self) -> None:
        from simulator.freerun import (
            SearchOutcome,
            compare_outcomes,
            default_scoring_mode_for_challenge,
            resolve_scoring_mode,
            wave_cycle_from_elapsed,
        )

        sl = self.stage_factory.stage_loader
        self.assertEqual(sl.detect_challenge_mode(30126122), "MoC")
        self.assertEqual(sl.detect_challenge_mode(30126123), "MoC")
        self.assertEqual(sl.detect_challenge_mode(30511012), "Peak")
        self.assertEqual(sl.detect_challenge_mode(420564), "AS")
        self.assertEqual(sl.detect_challenge_mode(30326041), "PF")
        self.assertEqual(sl.detect_challenge_mode(1052096), "Other")

        self.assertEqual(default_scoring_mode_for_challenge("MoC"), "moc_cycle")
        self.assertEqual(default_scoring_mode_for_challenge("Peak"), "anomaly_av")
        self.assertEqual(default_scoring_mode_for_challenge("AS"), "as_av")
        self.assertEqual(default_scoring_mode_for_challenge("PF"), "pf_score")
        self.assertEqual(default_scoring_mode_for_challenge("Other"), "anomaly_av")
        self.assertEqual(resolve_scoring_mode("auto", "MoC"), "moc_cycle")
        self.assertEqual(resolve_scoring_mode("as_av", "MoC"), "as_av")

        # 右闭边界: 0..150 -> 0T, (150, 250] -> 1T
        self.assertEqual(wave_cycle_from_elapsed(0.0), 0)
        self.assertEqual(wave_cycle_from_elapsed(150.0), 0)
        self.assertEqual(wave_cycle_from_elapsed(150.01), 1)
        self.assertEqual(wave_cycle_from_elapsed(250.0), 1)
        self.assertEqual(wave_cycle_from_elapsed(250.01), 2)

        # MoC 模式: 第1波多花 AV 攒资源达成 0T(末波 85 AV)，优于全局 AV 更低但混沌 1T(末波 170 AV)
        moc_farm_0t = SearchOutcome(
            True, 0, 225.0, 0, 0.0, 2_000_000.0, 2, 4, 1,
            final_wave_av=85.0, wave_avs=(140.0, 85.0), moc_cycles=0, scoring_mode="moc_cycle",
        )
        moc_rush_1t = SearchOutcome(
            True, 0, 210.0, 1, 0.0, 2_100_000.0, 1, 3, 0,
            final_wave_av=170.0, wave_avs=(40.0, 170.0), moc_cycles=1, scoring_mode="moc_cycle",
        )
        moc_fast_0t = SearchOutcome(
            True, 0, 235.0, 0, 0.0, 2_000_000.0, 2, 4, 1,
            final_wave_av=70.0, wave_avs=(165.0, 70.0), moc_cycles=0, scoring_mode="moc_cycle",
        )
        self.assertLess(compare_outcomes(moc_farm_0t, moc_rush_1t, scoring_mode="moc_cycle"), 0)
        self.assertLess(compare_outcomes(moc_fast_0t, moc_farm_0t, scoring_mode="moc_cycle"), 0)
        # 反之若按异相仲裁连续 AV，global_av=210 < 225 (且同轮次比 AV) 时行为不同
        anom_a = SearchOutcome(True, 0, 149.0, 1, 0.0, 1_000_000.0, 1, 2, 0, scoring_mode="anomaly_av")
        anom_b = SearchOutcome(True, 0, 152.0, 0, 0.0, 1_000_000.0, 1, 2, 0, scoring_mode="anomaly_av")
        self.assertGreater(compare_outcomes(anom_a, anom_b, scoring_mode="anomaly_av"), 0)
        # 末日幻影 as_av 忽略轮次阶梯，直接比连续 AV
        self.assertLess(compare_outcomes(anom_a, anom_b, scoring_mode="as_av"), 0)
        # 虚构叙事 pf_score 未清完时同剩余血量按总伤决胜
        pf_low = SearchOutcome(False, 0, 450.0, 3, 0.25, 4_000_000.0, 2, 4, 0, scoring_mode="pf_score")
        pf_high = SearchOutcome(False, 0, 450.0, 3, 0.25, 5_200_000.0, 2, 4, 0, scoring_mode="pf_score")
        self.assertLess(compare_outcomes(pf_high, pf_low, scoring_mode="pf_score"), 0)

    def test_moc_lossless_early_stop_and_wave_hold_search(self) -> None:
        from simulator.freerun import (
            ActionRecord,
            BattleResult,
            MemberPlan,
            PlanLock,
            RotationPlan,
            RotationSearcher,
            SearchOutcome,
        )

        # 1) 真实 MoC 关卡检测与 BattleResult 波次字段验证
        cfg_moc = FreeRunConfig(
            stage_id=30126122,
            members=("风堇", "长夜月"),
            crit_mode=CritMode.EXPECTED,
            seed=42,
            av_budget=260.0,
            max_steps=10,
            early_stop_moc_cycles=0,
            early_stop_final_wave_av=10.0,
        )
        res_moc = run_battle(cfg_moc, roster=self.roster, loader=self.loader, stage_factory=self.stage_factory)
        self.assertEqual(res_moc.challenge_mode, "MoC")
        self.assertGreaterEqual(len(res_moc.wave_avs), 1)
        self.assertAlmostEqual(sum(res_moc.wave_avs), res_moc.final_av, places=2)

        # 2) RotationSearcher 自动识别 MoC 模式 + 覆写 + 无损早停边界与缓存声音性
        searcher_moc = RotationSearcher(
            cfg_moc,
            base_plan=RotationPlan(members=(MemberPlan("风堇", rotation="skill"), MemberPlan("长夜月", rotation="skill"))),
            roster=self.roster,
            loader=self.loader,
            stage_factory=self.stage_factory,
        )
        self.assertEqual(searcher_moc.challenge_mode, "MoC")
        self.assertEqual(searcher_moc.scoring_mode, "moc_cycle")

        searcher_override = RotationSearcher(
            cfg_moc,
            roster=self.roster,
            loader=self.loader,
            stage_factory=self.stage_factory,
            scoring_mode="as_av",
        )
        self.assertEqual(searcher_override.scoring_mode, "as_av")

        moc_best = SearchOutcome(
            True, 0, 225.0, 0, 0.0, 2_000_000.0, 1, 2, 0,
            final_wave_av=85.0, wave_avs=(140.0, 85.0), moc_cycles=0, scoring_mode="moc_cycle",
        )
        self.assertEqual(searcher_moc._dynamic_stop_bounds(moc_best), (None, 0, 85.05))
        self.assertEqual(searcher_override._dynamic_stop_bounds(moc_best), (225.05, None, None))

        # 缓存严格早停复用与放宽重测
        p_test = RotationPlan(members=(MemberPlan("风堇", rotation="skill"), MemberPlan("长夜月", rotation="skill")))
        p_key = p_test.canonical_key()
        stopped_out = SearchOutcome(False, 0, 230.0, 0, 0.3, 1_000_000.0, 1, 2, 0, early_stopped=True, moc_cycles=0, final_wave_av=90.0)
        searcher_moc._cache_store(p_key, stopped_out, None, early_stop_moc_cycles=0, early_stop_final_wave_av=90.05)
        self.assertIsNotNone(searcher_moc._cache_lookup(p_key, None, early_stop_moc_cycles=0, early_stop_final_wave_av=80.05))
        self.assertIsNone(searcher_moc._cache_lookup(p_key, None, early_stop_moc_cycles=0, early_stop_final_wave_av=95.05))
        self.assertIsNone(searcher_moc._cache_lookup(p_key, None))

        # 3) 混沌双波次：验证波尾联合留大与跨波 SP 换点候选严格遵守 PlanLock
        synth_replay = BattleResult(
            stage_id=30126122,
            seed=42,
            crit_mode="expected",
            cleared=True,
            team_wiped=False,
            final_av=230.0,
            final_cycle=0,
            final_wave=2,
            steps=10,
            total_damage=2_500_000.0,
            dpav=10869.0,
            damage_by_actor={"长夜月": 2_000_000.0, "知更鸟•晴歌": 500_000.0},
            damage_by_owner={"长夜月": 2_000_000.0, "知更鸟•晴歌": 500_000.0},
            damage_by_type={},
            ult_counts={"长夜月": 2, "知更鸟•晴歌": 2},
            action_counts={"长夜月": 4, "知更鸟•晴歌": 4},
            timeline=(
                ActionRecord(1, 30.0, 0, 1, "知更鸟•晴歌", False, "BPSkill", 151202),
                ActionRecord(2, 50.0, 0, 1, "知更鸟•晴歌", False, "Ultimate", 151203),
                ActionRecord(3, 80.0, 0, 1, "长夜月", False, "BPSkill", 141302),
                ActionRecord(4, 125.0, 0, 1, "知更鸟•晴歌", False, "BPSkill", 151202),
                ActionRecord(5, 130.0, 0, 1, "知更鸟•晴歌", False, "Ultimate", 151203),
                ActionRecord(6, 135.0, 0, 1, "长夜月", False, "Ultimate", 141303),
                ActionRecord(7, 155.0, 0, 2, "长夜月", False, "BasicAttack", 141301),
                ActionRecord(8, 170.0, 0, 2, "知更鸟•晴歌", False, "BasicAttack", 151201),
            ),
            challenge_mode="MoC",
            moc_cycles=0,
            global_cycle=1,
            wave_avs=(140.0, 90.0),
            final_wave_av=90.0,
        )
        moc_plan = RotationPlan(
            members=(
                MemberPlan("知更鸟•晴歌", rotation="skill"),
                MemberPlan("长夜月", rotation="skill"),
            ),
            lock=PlanLock(actions={"知更鸟•晴歌": 1}, ults={"知更鸟•晴歌": 1}),
        )
        pacing_cands = searcher_moc._extract_pacing_candidates(moc_plan, synth_replay, max_ult_idx=3)
        self.assertTrue(
            any(
                (p.get_member("长夜月").ult_delays.get(1) is not None and p.get_member("长夜月").ult_delays[1].wave == 2)
                and (p.get_member("知更鸟•晴歌").ult_delays.get(2) is not None and p.get_member("知更鸟•晴歌").ult_delays[2].wave == 2)
                for p in pacing_cands
            )
        )
        # 锁定的第 1 大不可被任何联合留大改动
        for p in pacing_cands:
            robin_mp = p.get_member("知更鸟•晴歌")
            assert robin_mp is not None
            self.assertNotIn(1, robin_mp.ult_delays)

        pair_cands = searcher_moc._extract_paired_action_flips(moc_plan, synth_replay, max_action_idx=4, max_pairs=12)
        self.assertTrue(
            any(
                p.get_member("知更鸟•晴歌").actions.get(2) == "basic"
                and p.get_member("长夜月").actions.get(2) == "skill"
                for p in pair_cands
            )
        )
        for p in pair_cands:
            robin_mp = p.get_member("知更鸟•晴歌")
            assert robin_mp is not None
            self.assertNotEqual(robin_mp.actions.get(1), "basic")

    def test_action_record_targets_scope_and_state_after(self) -> None:
        from simulator.freerun import MemberPlan, RotationPlan

        plan = RotationPlan(
            members=(
                MemberPlan("符玄", rotation="skill"),
                MemberPlan("云璃", rotation="skill"),
                MemberPlan("杰帕德", rotation="basic"),
            )
        )
        cfg = FreeRunConfig(
            stage_id=30511012,
            members=("符玄", "云璃", "杰帕德"),
            policy=plan,
            av_budget=120.0,
            score_only=False,
        )
        res = run_battle(cfg, roster=self.roster, loader=self.loader, stage_factory=self.stage_factory)
        self.assertGreater(len(res.timeline), 0)

        fx_skills = [a for a in res.timeline if a.actor_name == "符玄" and a.action_type in ("战技", "Skill", "BPSkill")]
        self.assertGreater(len(fx_skills), 0)
        self.assertIn(fx_skills[0].target_scope, ("all_allies", "self"))

        yl_skills = [a for a in res.timeline if a.actor_name == "云璃" and a.action_type in ("战技", "Skill", "BPSkill")]
        self.assertGreater(len(yl_skills), 0)
        self.assertEqual(yl_skills[0].target_scope, "blast")
        self.assertGreaterEqual(len(yl_skills[0].targets), 1)
        self.assertGreater(len(yl_skills[0].damage_by_target), 0)

        jp_basics = [a for a in res.timeline if a.actor_name == "杰帕德" and not a.is_enemy and a.action_type != ""]
        self.assertGreater(len(jp_basics), 0)
        self.assertEqual(jp_basics[0].target_scope, "single_enemy")
        self.assertEqual(len(jp_basics[0].targets), 1)

        ults = [a for a in res.timeline if str(a.action_type).startswith("Ultimate")]
        if ults:
            u0 = ults[0]
            self.assertTrue(any(ec["actor"] == u0.actor_name and ec["before"] > ec["after"] for ec in u0.energy_changes))

        for rec in res.timeline:
            self.assertIsNotNone(rec.sp_after)
            self.assertIsNotNone(rec.state_after)
            assert rec.state_after is not None
            self.assertIn("sp", rec.state_after)
            self.assertGreaterEqual(len(rec.state_after["allies"]), 3)

        fast_res = run_battle(
            cfg.with_overrides(score_only=True),
            roster=self.roster,
            loader=self.loader,
            stage_factory=self.stage_factory,
        )
        self.assertEqual(fast_res.timeline, ())
        self.assertAlmostEqual(fast_res.total_damage, res.total_damage, places=2)

    def test_turn_begin_anchor_exact_first_turn_and_ult_order(self) -> None:
        from simulator.freerun import MemberPlan, PlanController, RotationPlan, UltAnchor

        # 1) UltAnchor(window="turn_begin", actor="符玄", action=1) 必须在符玄第 1 动（而非第 2 动）触发
        c_tb = build_vm_entity("缇宝", loader=self.loader)
        c_fx = build_vm_entity("符玄", loader=self.loader)
        c_tb.energy = c_tb.max_energy
        c_fx.energy = c_fx.max_energy
        boss = Entity("Boss", 40.0, max_hp=200000.0, current_hp=200000.0, is_enemy=True, is_boss=True)
        sim = TurnSimulator([c_tb, c_fx, boss], auto_ult=True)

        p_anchor = RotationPlan(
            members=(
                MemberPlan("符玄", rotation="basic", ult_delays={1: UltAnchor(window=UltWindow.TURN_BEGIN.value, actor="符玄", action=1)}),
                MemberPlan("缇宝", rotation="basic", auto_ult=False),
            )
        )
        ctrl = PlanController(p_anchor).bind(sim)
        # 在缇宝或 battle_start 窗口不应提前开符玄大招
        sim._ult_window = UltWindow.BATTLE_START.value
        self.assertEqual(ctrl.decide_ultimates([c_fx]), [])
        sim._ult_window = UltWindow.TURN_BEGIN.value
        sim._ult_window_actor = "缇宝"
        self.assertEqual(ctrl.decide_ultimates([c_fx]), [])
        # 当符玄自己的第 1 动 turn_begin 来到时（此时 _turn_counts["符玄"] 仍为 0），应立刻命中 action=1
        sim._ult_window_actor = "符玄"
        sim._current_turn_entity = c_fx
        picked = ctrl.decide_ultimates([c_fx])
        self.assertEqual(len(picked), 1)
        self.assertEqual(picked[0][0], "符玄")

        # 2) plan.ult_order 控制同时满能大招的施放顺序
        p1 = RotationPlan(
            members=(MemberPlan("缇宝"), MemberPlan("符玄")),
            ult_order=("符玄", "缇宝"),
        )
        p2 = RotationPlan(
            members=(MemberPlan("缇宝"), MemberPlan("符玄")),
            ult_order=("缇宝", "符玄"),
        )
        sim._ult_window = UltWindow.AFTER_ACTION.value
        sim._ult_window_actor = "缇宝"
        ord1 = [name for name, _ in PlanController(p1).bind(sim).decide_ultimates([c_tb, c_fx])]
        ord2 = [name for name, _ in PlanController(p2).bind(sim).decide_ultimates([c_tb, c_fx])]
        self.assertEqual(ord1, ["符玄", "缇宝"])
        self.assertEqual(ord2, ["缇宝", "符玄"])

    def test_parse_enemy_retarget_overrides_in_config_and_from_dict(self) -> None:
        from simulator.freerun.runner import parse_enemy_retarget_overrides

        # Mapping 格式（含字符串下标、非法项与空值过滤）应排序归一化为有序二元组
        parsed_map = parse_enemy_retarget_overrides({"2": "流萤", "0": "忘归人", "bad": "ignored", "-1": "neg", "1": "  "})
        self.assertEqual(parsed_map, ((0, "忘归人"), (2, "流萤")))

        # 序列格式也应兼容去重排序
        parsed_seq = parse_enemy_retarget_overrides([[3, "大丽花"], [1, "流萤"], [3, "灵砂"]])
        self.assertEqual(parsed_seq, ((1, "流萤"), (3, "灵砂")))

        cfg = FreeRunConfig.from_dict(
            {
                "stage_id": 30326042,
                "members": ["流萤", "忘归人"],
                "team_leader": "流萤",
                "enemy_retarget_overrides": {"0": "忘归人", "4": "流萤"},
            }
        )
        self.assertEqual(cfg.team_leader, "流萤")
        self.assertEqual(cfg.enemy_retarget_overrides, ((0, "忘归人"), (4, "流萤")))
        # 需保持可哈希（供多进程搜轴缓存与 set/dict 键使用）
        self.assertIsInstance(hash(cfg), int)

    def test_resolve_target_center_fallback_adds_left_right(self) -> None:
        from simulator.freerun.policy import DecisionContext, StateBridge, resolve_target

        ally = Entity("流萤", 150.0, is_enemy=False)
        # 1) 无 is_boss 敌人时，"boss" 与 "center" 均选居中敌人；adds 选最低血量
        m0 = Entity("左小怪", 100.0, max_hp=20000.0, current_hp=15000.0, is_enemy=True, is_boss=False)
        m1 = Entity("中小怪", 100.0, max_hp=20000.0, current_hp=18000.0, is_enemy=True, is_boss=False)
        m2 = Entity("右小怪", 100.0, max_hp=12000.0, current_hp=3000.0, is_enemy=True, is_boss=False)
        sim_mobs = TurnSimulator([ally, m0, m1, m2])
        ctx_mobs = DecisionContext(sim=sim_mobs, bridge=StateBridge(sim_mobs), actor=ally, turn_count=1, global_step=1)
        self.assertEqual(resolve_target("boss", ctx_mobs), "中小怪")
        self.assertEqual(resolve_target("center", ctx_mobs), "中小怪")
        self.assertEqual(resolve_target("adds", ctx_mobs), "右小怪")
        self.assertEqual(resolve_target("left", ctx_mobs), "左小怪")
        self.assertEqual(resolve_target("right", ctx_mobs), "右小怪")

        # 2) 偶数 4 只纯小怪时使用 (n - 1) // 2，仍取偏中索引 1
        m3 = Entity("极右小怪", 100.0, max_hp=50000.0, current_hp=50000.0, is_enemy=True, is_boss=False)
        sim_even = TurnSimulator([ally, m0, m1, m2, m3])
        ctx_even = DecisionContext(sim=sim_even, bridge=StateBridge(sim_even), actor=ally, turn_count=1, global_step=1)
        self.assertEqual(resolve_target("boss", ctx_even), "中小怪")
        self.assertEqual(resolve_target("center", ctx_even), "中小怪")

        # 3) 存在真 Boss 时，"boss" 仍锁定 Boss，"adds" 仍跳过 Boss 挑小怪
        boss_ent = Entity("可可利亚", 120.0, max_hp=100000.0, current_hp=5000.0, is_enemy=True, is_boss=True)
        sim_boss = TurnSimulator([ally, m0, boss_ent, m2])
        ctx_boss = DecisionContext(sim=sim_boss, bridge=StateBridge(sim_boss), actor=ally, turn_count=1, global_step=1)
        self.assertEqual(resolve_target("boss", ctx_boss), "可可利亚")
        self.assertEqual(resolve_target("adds", ctx_boss), "右小怪")

    def test_searcher_extract_target_candidates_enemy_ally_and_lock(self) -> None:
        from simulator.freerun import MemberPlan, PlanLock, RotationPlan, RotationSearcher
        from simulator.freerun.runner import ActionRecord, BattleResult

        cfg = FreeRunConfig(
            stage_id=30326042,
            members=("流萤", "忘归人", "大丽花"),
            crit_mode=CritMode.EXPECTED,
            seed=42,
        )
        base_plan = RotationPlan(
            members=(
                MemberPlan("流萤", rotation="skill"),
                MemberPlan("忘归人", rotation="skill-every-2", default_target="流萤"),
                MemberPlan("大丽花", rotation="basic-every-3"),
            ),
            aim="boss",
            lock=PlanLock(actions={"大丽花": 1}, ults={"忘归人": 1}),
        )
        searcher = RotationSearcher(
            cfg,
            base_plan=base_plan,
            evaluator=lambda p, _: None,  # type: ignore[arg-type, return-value]
        )

        three_enemies_state = {
            "sp": 3,
            "max_sp": 5,
            "allies": [],
            "enemies": [{"name": "怪A"}, {"name": "怪B"}, {"name": "怪C"}],
        }
        one_enemy_state = {
            "sp": 3,
            "max_sp": 5,
            "allies": [],
            "enemies": [{"name": "可可利亚"}],
        }
        fake_replay = BattleResult(
            stage_id=30326042,
            seed=42,
            crit_mode="expected",
            cleared=True,
            team_wiped=False,
            final_av=300.0,
            final_cycle=3,
            final_wave=2,
            steps=10,
            total_damage=10_000_000.0,
            dpav=30_000.0,
            damage_by_actor={},
            damage_by_owner={},
            damage_by_type={},
            ult_counts={"流萤": 1, "忘归人": 1},
            action_counts={"流萤": 2, "忘归人": 1, "大丽花": 1},
            timeline=(
                ActionRecord(seq=1, av=10.0, cycle=0, wave=1, actor_name="流萤", is_enemy=False, action_type="Skill", skill_config_id=1, damage=500000.0, targets=("怪B",), target_scope="blast", state_after=three_enemies_state),
                ActionRecord(seq=2, av=12.0, cycle=0, wave=1, actor_name="忘归人", is_enemy=False, action_type="Skill", skill_config_id=2, damage=0.0, targets=("流萤",), target_scope="single_ally", state_after=three_enemies_state),
                ActionRecord(seq=3, av=14.0, cycle=0, wave=1, actor_name="忘归人", is_enemy=False, action_type="Ultimate", skill_config_id=3, damage=300000.0, targets=("怪A", "怪B", "怪C"), target_scope="all_enemies", state_after=three_enemies_state),
                ActionRecord(seq=4, av=15.0, cycle=0, wave=1, actor_name="大丽花", is_enemy=False, action_type="BasicAttack", skill_config_id=4, damage=50000.0, targets=("怪A",), target_scope="single_enemy", state_after=three_enemies_state),
                ActionRecord(seq=5, av=80.0, cycle=0, wave=2, actor_name="流萤", is_enemy=False, action_type="Skill", skill_config_id=1, damage=900000.0, targets=("可可利亚",), target_scope="blast", state_after=one_enemy_state),
            ),
        )

        cands = searcher._extract_target_candidates(
            base_plan,
            fake_replay,
            max_action_idx=4,
            max_ult_idx=2,
            max_candidates=40,
        )
        # 全局 aim 应生成多个不同方向（含 center/adds/unbroken/highest_hp）
        aims = {p.aim for p in cands}
        self.assertTrue({"center", "adds", "unbroken", "highest_hp"}.issubset(aims))

        # 流萤第 1 动（多怪 blast）应出现 slot:* 与策略换靶
        ff_t1 = {p.get_member("流萤").targets.get(1) for p in cands if p.get_member("流萤") and p.get_member("流萤").targets}
        self.assertIn("slot:0", ff_t1)
        self.assertIn("adds", ff_t1)

        # 流萤第 2 动仅剩 1 敌时不应浪费预算生成敌方单动换靶
        ff_t2 = {p.get_member("流萤").targets.get(2) for p in cands if p.get_member("流萤") and 2 in p.get_member("流萤").targets}
        self.assertEqual(ff_t2, set())

        # 忘归人应生成友方 single_ally 换靶（大丽花），且 AoE 大招与已锁定的大丽花第1动受约束
        fg_t1 = {p.get_member("忘归人").targets.get(1) for p in cands if p.get_member("忘归人") and 1 in p.get_member("忘归人").targets}
        self.assertIn("大丽花", fg_t1)
        self.assertFalse(any(1 in p.get_member("忘归人").ult_targets for p in cands if p.get_member("忘归人")))
        self.assertFalse(any(1 in p.get_member("大丽花").targets for p in cands if p.get_member("大丽花")))

    def test_early_stop_max_downed_config_and_cache_soundness(self) -> None:
        from simulator.freerun import MemberPlan, RotationPlan, RotationSearcher, SearchOutcome

        cfg = FreeRunConfig.from_dict(
            {
                "stage_id": 30326042,
                "members": ["流萤", "忘归人"],
                "early_stop_max_downed": 0,
            }
        )
        self.assertEqual(cfg.early_stop_max_downed, 0)
        self.assertIsInstance(hash(cfg), int)

        searcher = RotationSearcher(
            cfg,
            base_plan=RotationPlan(members=(MemberPlan("流萤", rotation="skill"),)),
            evaluator=lambda p, _: SearchOutcome(True, 0, 100.0, 0, 0.0, 1_000_000.0, 1, 2, p.override_count()),
        )
        self.assertEqual(
            searcher._dynamic_max_downed_bound(SearchOutcome(True, 0, 100.0, 0, 0.0, 1.0, 0, 0, 0)),
            0,
        )
        self.assertIsNone(
            searcher._dynamic_max_downed_bound(SearchOutcome(False, 0, 450.0, 3, 0.4, 1.0, 0, 0, 0))
        )

        k = searcher.base_plan.canonical_key()
        stopped = SearchOutcome(False, 1, 220.0, 1, 0.5, 500_000.0, 3, 2, 0, early_stopped=True)
        searcher._cache_store(k, stopped, 380.0, early_stop_max_downed=0)
        # 更紧的 AV 与 <=0 阵亡上限命中缓存
        self.assertIsNotNone(searcher._cache_lookup(k, 370.0, early_stop_max_downed=0))
        # 放宽阵亡上限或取消阵亡上限，以及放宽 AV 上限均不可错误复用缓存
        self.assertIsNone(searcher._cache_lookup(k, 370.0, early_stop_max_downed=1))
        self.assertIsNone(searcher._cache_lookup(k, 370.0, early_stop_max_downed=None))
        self.assertIsNone(searcher._cache_lookup(k, 390.0, early_stop_max_downed=0))

    def test_normalize_plan_for_search_preserves_locks(self) -> None:
        from simulator.freerun import (
            MemberPlan,
            PlanLock,
            RotationPlan,
            UltAnchor,
            normalize_plan_for_search,
        )

        raw = RotationPlan(
            members=(
                MemberPlan(
                    member="主C",
                    rotation="skill-every-2",  # E, A, E, A
                    actions={1: "skill", 2: "basic", 3: "basic", 4: "basic"},  # 1/2/4 与循环一致，3 不一致
                    targets={1: "boss", 2: "boss", 3: "adds"},
                    ult_targets={1: "boss", 2: "adds"},
                    ult_delays={1: UltAnchor(window=UltWindow.TURN_BEGIN.value), 2: UltAnchor(window=UltWindow.WAVE_START.value, wave=2)},
                ),
                MemberPlan(
                    member="辅助",
                    rotation="skill",
                    default_target="主C",
                    actions={1: "skill", 2: "basic"},
                    targets={1: "主C", 2: "boss"},
                ),
            ),
            aim="boss",
            lock=PlanLock(actions={"主C": 1}, ults={"主C": 1}),
        )
        norm = normalize_plan_for_search(raw)
        mc = norm.get_member("主C")
        sup = norm.get_member("辅助")
        assert mc is not None and sup is not None
        # 锁定的 action#1/target#1/ult_delay#1 与 ult_target#1 必须原样保留
        self.assertEqual(mc.actions.get(1), "skill")
        self.assertEqual(mc.targets.get(1), "boss")
        self.assertIn(1, mc.ult_delays)
        self.assertEqual(mc.ult_targets.get(1), "boss")
        # 未锁定且与默认相位/目标等效的 2, 4 动作和 target#2 应被剥离，真正覆写 action#3 / target#3 / ult_target#2 保留
        self.assertNotIn(2, mc.actions)
        self.assertNotIn(4, mc.actions)
        self.assertEqual(mc.actions.get(3), "basic")
        self.assertNotIn(2, mc.targets)
        self.assertEqual(mc.targets.get(3), "adds")
        self.assertEqual(mc.ult_targets.get(2), "adds")
        # 辅助 target#1 == default_target("主C") 且 target#2 == aim("boss") 均等效剥离；actions#1("skill")==rotation 剥离，action#2("basic") 保留
        self.assertEqual(dict(sup.targets), {})
        self.assertEqual(dict(sup.actions), {2: "basic"})

    def test_macro_seed_portfolio_and_plan_lock(self) -> None:
        from simulator.freerun import MemberPlan, PlanLock, RotationPlan, RotationSearcher, UltAnchor
        from simulator.freerun.runner import ActionRecord, BattleResult

        base_plan = RotationPlan(
            members=(
                MemberPlan("主C", rotation="basic", actions={1: "skill", 2: "basic"}, ult_delays={1: UltAnchor(window=UltWindow.TURN_END.value)}),
                MemberPlan("辅助A", rotation="skill", actions={2: "basic"}, ult_delays={1: UltAnchor(window=UltWindow.WAVE_START.value, wave=2)}),
                MemberPlan("辅助B", rotation="skill"),
                MemberPlan("生存位", rotation="basic-every-2"),
            ),
            lock=PlanLock(actions={"主C": 1}, ults={"主C": 1}),
        )
        fake_replay = BattleResult(
            stage_id=30326042,
            seed=42,
            crit_mode="expected",
            cleared=True,
            team_wiped=False,
            final_av=300.0,
            final_cycle=2,
            final_wave=3,
            steps=20,
            total_damage=10_000_000.0,
            dpav=33_333.0,
            damage_by_actor={"主C": 7_000_000.0, "辅助A": 1_800_000.0, "辅助B": 900_000.0, "生存位": 300_000.0},
            damage_by_owner={"主C": 7_000_000.0, "辅助A": 1_800_000.0, "辅助B": 900_000.0, "生存位": 300_000.0},
            damage_by_type={},
            ult_counts={"主C": 3, "辅助A": 2, "辅助B": 2, "生存位": 1},
            action_counts={"主C": 6, "辅助A": 6, "辅助B": 5, "生存位": 5},
            timeline=(
                ActionRecord(1, 30.0, 0, 1, "辅助A", False, "战技", 1, damage=100.0, targets=("怪A", "怪B"), target_scope="blast", state_after={"enemies": [{"name": "怪A"}, {"name": "怪B"}]}),
            ),
        )
        cfg = FreeRunConfig(stage_id=30326042, members=("主C", "辅助A", "辅助B", "生存位"))
        searcher = RotationSearcher(cfg, base_plan=base_plan, evaluator=lambda p, _: None)  # type: ignore[arg-type, return-value]
        seeds = searcher._build_macro_seed_portfolio(base_plan, fake_replay, max_seeds=12)
        self.assertGreaterEqual(len(seeds), 5)
        for s in seeds:
            mc = s.get_member("主C")
            assert mc is not None
            # 主C 前缀锁严格不可被篡改
            self.assertEqual(mc.rotation, "basic")
            self.assertEqual(mc.actions.get(1), "skill")
            self.assertIn(1, mc.ult_delays)
        # 应能通过全队伤害占比识别辅助A为次高伤或主输出组合（例如 辅助A=skill, 辅助B=skill-every-2）
        self.assertTrue(
            any(
                s.get_member("辅助A").rotation == "skill"
                and s.get_member("辅助B").rotation == "skill-every-2"
                and not s.get_member("辅助A").ult_delays
                for s in seeds
            )
        )

    def test_all_wave_pacing_chinese_vm_action_types(self) -> None:
        from simulator.freerun import MemberPlan, PlanLock, RotationPlan, RotationSearcher, UltAnchor
        from simulator.freerun.runner import ActionRecord, BattleResult

        cfg = FreeRunConfig(stage_id=30326042, members=("主C", "辅助"))
        plan = RotationPlan(
            members=(
                MemberPlan("主C", rotation="skill", ult_delays={2: UltAnchor(hold_never=True)}),
                MemberPlan("辅助", rotation="skill-every-2"),
            ),
            lock=PlanLock(ults={"主C": 1}),
        )
        replay_3w = BattleResult(
            stage_id=30326042,
            seed=42,
            crit_mode="expected",
            cleared=True,
            team_wiped=False,
            final_av=360.0,
            final_cycle=3,
            final_wave=3,
            steps=16,
            total_damage=8_000_000.0,
            dpav=22_000.0,
            damage_by_actor={"主C": 6_500_000.0, "辅助": 1_500_000.0},
            damage_by_owner={"主C": 6_500_000.0, "辅助": 1_500_000.0},
            damage_by_type={},
            ult_counts={"主C": 2, "辅助": 2},
            action_counts={"主C": 5, "辅助": 5},
            timeline=(
                ActionRecord(1, 20.0, 0, 1, "辅助", False, "战技", 101),
                ActionRecord(2, 40.0, 0, 1, "主C", False, "Ultimate (终结技)", 102),
                ActionRecord(3, 60.0, 0, 2, "辅助", False, "普攻 (SP不足降级)", 100),
                ActionRecord(4, 110.0, 0, 2, "主C", False, "Ultimate (终结技)", 102),
                ActionRecord(5, 115.0, 0, 2, "辅助", False, "Ultimate (终结技)", 103),
                ActionRecord(6, 125.0, 0, 2, "辅助", False, "战技", 101),
                ActionRecord(7, 130.0, 0, 2, "主C", False, "战技", 104),
                ActionRecord(8, 180.0, 1, 3, "辅助", False, "Ultimate (终结技)", 103),
            ),
        )
        searcher = RotationSearcher(cfg, base_plan=plan, evaluator=lambda p, _: None)  # type: ignore[arg-type, return-value]
        p_cands = searcher._extract_pacing_candidates(plan, replay_3w, max_ult_idx=5)
        self.assertGreater(len(p_cands), 0)
        # 应生成跨入 Wave 3 (wave=3) 的联合/单体留大候选
        self.assertTrue(
            any(
                any(anch.wave == 3 for anch in m.ult_delays.values())
                for c in p_cands
                for m in c.members
            )
        )
        # 应兼容中文动作识别并生成队友回合末/终结技后 & Boss(action=None) & 自身回合末锚点
        self.assertTrue(
            any(
                any(anch.window == UltWindow.AFTER_ULTIMATE.value and anch.actor == "辅助" for anch in m.ult_delays.values())
                for c in p_cands
                for m in c.members
            )
        )
        self.assertTrue(
            any(
                any(anch.window == UltWindow.TURN_END.value and anch.actor == "主C" for anch in m.ult_delays.values())
                for c in p_cands
                for m in c.members
            )
        )
        for c in p_cands:
            mc = c.get_member("主C")
            assert mc is not None
            self.assertNotIn(1, mc.ult_delays)
            for m in c.members:
                for anch in m.ult_delays.values():
                    if anch.actor == "boss":
                        self.assertIsNone(anch.action)

    def test_wave_batch_and_replay_detected_ally_targets(self) -> None:
        from simulator.freerun import MemberPlan, RotationPlan, RotationSearcher
        from simulator.freerun.runner import ActionRecord, BattleResult

        cfg = FreeRunConfig(stage_id=30326042, members=("主C", "辅助", "副C"))
        # 辅助的 default_target 初始为 None，需从 replay single_ally 自动探测
        plan = RotationPlan(
            members=(
                MemberPlan("主C", rotation="skill"),
                MemberPlan("辅助", rotation="skill-every-2", default_target=None),
                MemberPlan("副C", rotation="basic"),
            ),
            aim="boss",
        )
        two_enemies = {"sp": 3, "max_sp": 5, "allies": [], "enemies": [{"name": "E1"}, {"name": "E2"}]}
        replay = BattleResult(
            stage_id=30326042,
            seed=42,
            crit_mode="expected",
            cleared=True,
            team_wiped=False,
            final_av=250.0,
            final_cycle=2,
            final_wave=2,
            steps=8,
            total_damage=3_000_000.0,
            dpav=12_000.0,
            damage_by_actor={"主C": 2_500_000.0, "副C": 500_000.0},
            damage_by_owner={"主C": 2_500_000.0, "副C": 500_000.0},
            damage_by_type={},
            ult_counts={},
            action_counts={"主C": 4, "辅助": 1},
            timeline=(
                ActionRecord(1, 20.0, 0, 1, "辅助", False, "战技", 1, damage=0.0, targets=("副C",), target_scope="single_ally", state_after=two_enemies),
                ActionRecord(2, 40.0, 0, 2, "主C", False, "战技", 2, damage=800000.0, targets=("E1",), target_scope="blast", state_after=two_enemies),
                ActionRecord(3, 80.0, 0, 2, "主C", False, "战技", 2, damage=800000.0, targets=("E1",), target_scope="blast", state_after=two_enemies),
                ActionRecord(4, 100.0, 0, 2, "副C", False, "普攻", 3, damage=200000.0, targets=("E2",), target_scope="single_enemy", state_after=two_enemies),
            ),
        )
        searcher = RotationSearcher(cfg, base_plan=plan, evaluator=lambda p, _: None)  # type: ignore[arg-type, return-value]
        cands = searcher._extract_target_candidates(plan, replay, max_action_idx=5, max_ult_idx=2, max_candidates=60)
        # 应探测到辅助为单保型角色并生成 default_target="主C"
        self.assertTrue(any(c.get_member("辅助").default_target == "主C" for c in cands))
        # 应生成 Wave 2 批量换靶候选（第 2 波多个多怪动次同时设为 adds）
        self.assertTrue(
            any(
                c.get_member("主C").targets.get(1) == "adds"
                and c.get_member("主C").targets.get(2) == "adds"
                and c.get_member("副C").targets.get(1) == "adds"
                for c in cands
            )
        )

    def test_action_sweep_exhaustive_1flip_and_sensitivity_guided_2flip(self) -> None:
        from simulator.freerun import MemberPlan, PlanLock, RotationPlan, RotationSearcher, SearchOutcome
        from simulator.freerun.runner import ActionRecord, BattleResult

        cfg = FreeRunConfig(stage_id=30126122, members=("主C", "辅助"))
        base_plan = RotationPlan(
            members=(
                MemberPlan("主C", rotation="basic-every-2"),  # 1:A, 2:E, 3:A
                MemberPlan("辅助", rotation="skill"),         # 1:E, 2:E, 3:E
            ),
            lock=PlanLock(actions={"辅助": 1}),
        )
        fake_replay = BattleResult(
            stage_id=30126122,
            seed=42,
            crit_mode="expected",
            cleared=True,
            team_wiped=False,
            final_av=220.0,
            final_cycle=1,
            final_wave=1,
            steps=6,
            total_damage=1_000_000.0,
            dpav=4500.0,
            damage_by_actor={},
            damage_by_owner={},
            damage_by_type={},
            ult_counts={},
            action_counts={"主C": 3, "辅助": 3},
            timeline=(
                ActionRecord(1, 20.0, 0, 1, "辅助", False, "战技", 1),
                ActionRecord(2, 30.0, 0, 1, "主C", False, "普攻", 2),
                ActionRecord(3, 60.0, 0, 1, "辅助", False, "战技", 1),
                ActionRecord(4, 70.0, 0, 1, "主C", False, "战技", 3),
                ActionRecord(5, 110.0, 0, 1, "辅助", False, "战技", 1),
                ActionRecord(6, 120.0, 0, 1, "主C", False, "普攻", 2),
            ),
        )

        # 设计纯正 SP 守恒收益函数：
        # 单改 辅助#2 E->A 伤害下降（AV=230），单改 主C#3 A->E SP爆掉失败（AV=245）；
        # 唯有 2-flip（辅助#2 改为 basic 且 主C#3 改为 skill）通关 AV 压至 180！
        def _sp_pair_eval(p: RotationPlan, _eav: Optional[float]) -> SearchOutcome:
            mc = p.get_member("主C")
            sup = p.get_member("辅助")
            mc_3_skill = mc is not None and mc.actions.get(3) == "skill"
            sup_2_basic = sup is not None and sup.actions.get(2) == "basic"
            if mc_3_skill and sup_2_basic:
                av, dmg, clr = 180.0, 1_500_000.0, True
            elif sup_2_basic:
                av, dmg, clr = 230.0, 900_000.0, True
            elif mc_3_skill:
                av, dmg, clr = 245.0, 800_000.0, False
            else:
                av, dmg, clr = 220.0, 1_000_000.0, True
            return SearchOutcome(clr, 0, av, 0, 0.0 if clr else 0.1, dmg, 1, 3, p.override_count())

        searcher = RotationSearcher(cfg, base_plan=base_plan, evaluator=_sp_pair_eval)
        base_out = searcher.evaluate(base_plan)
        best_p, best_o, _ = searcher._sweep_action_flips_and_guided_pairs(
            base_plan,
            base_out,
            fake_replay,
            max_action_idx=3,
            budget=20,
        )
        self.assertTrue(best_o.cleared)
        self.assertAlmostEqual(best_o.final_av, 180.0, places=4)
        self.assertEqual(best_p.get_member("辅助").actions.get(2), "basic")
        self.assertEqual(best_p.get_member("主C").actions.get(3), "skill")
        # 辅助第 1 动锁定不可被翻转
        self.assertNotEqual(best_p.get_member("辅助").actions.get(1), "basic")

    def test_energy_overflow_hook_and_overflow_guided_pacing(self) -> None:
        from simulator.combat_port import SimulatorCombatPort
        from simulator.freerun import (
            MemberPlan,
            RotationPlan,
            RotationSearcher,
            SearchOutcome,
            UltAnchor,
            compare_outcomes,
        )
        from simulator.freerun.runner import ActionRecord, BattleResult
        from simulator.freerun.search import _explain_regression

        # 1) 验证 SimulatorCombatPort.gain_energy 准确上报能量溢出
        class _DummyEnt:
            def __init__(self, name: str, energy: float, max_energy: float, special: bool = False) -> None:
                self.name = name
                self.energy = energy
                self.max_energy = max_energy
                self.uses_special_sp = special

        class _DummySim:
            def __init__(self) -> None:
                self.ents = {
                    "停云": _DummyEnt("停云", 125.0, 140.0),
                    "满能C": _DummyEnt("满能C", 120.0, 140.0),
                    "特殊充能": _DummyEnt("特殊充能", 0.0, 10.0, special=True),
                }
                self.entities = list(self.ents.values())
                self.tracer = None
                self.overflows: List[Tuple[str, float, str]] = []
                self._on_energy_overflow = lambda n, ovf, cause: self.overflows.append((n, ovf, cause))

            def get_entity(self, name: str) -> Optional[_DummyEnt]:
                return self.ents.get(name)

        sim = _DummySim()
        port = SimulatorCombatPort(sim)  # type: ignore[arg-type]
        port.gain_energy("满能C", 15.0, cause="no_overflow")
        port.gain_energy("停云", 30.0, cause="skill_ovf")
        port.gain_energy("特殊充能", 50.0, cause="special_skip")
        self.assertEqual(len(sim.overflows), 1)
        self.assertEqual(sim.overflows[0][0], "停云")
        self.assertAlmostEqual(sim.overflows[0][1], 15.0, places=5)

        # 2) 验证 SearchOutcome 与 compare_outcomes 将溢能作为低阶 tie-breaker
        o_low = SearchOutcome(True, 0, 120.0, 0, 0.0, 1_000_000.0, 1, 2, 1, ult_energy_overflow=5.0)
        o_high = SearchOutcome(True, 0, 120.0, 0, 0.0, 1_000_000.0, 1, 2, 1, ult_energy_overflow=45.0)
        self.assertEqual(compare_outcomes(o_low, o_high), -1)
        self.assertIn("溢能", _explain_regression(o_low, o_high))

        # 3) 验证溢能归因优先生成「推迟到溢出队友终结技之后」候选（Tier 0）
        cfg = FreeRunConfig(stage_id=30126122, members=("辅助", "主C", "副C"))
        plan = RotationPlan(
            members=(
                MemberPlan("辅助", rotation="skill"),
                MemberPlan("主C", rotation="skill"),
                MemberPlan("副C", rotation="basic"),
            )
        )
        replay = BattleResult(
            stage_id=30126122,
            seed=42,
            crit_mode="expected",
            cleared=True,
            team_wiped=False,
            final_av=180.0,
            final_cycle=0,
            final_wave=1,
            steps=4,
            total_damage=1_500_000.0,
            dpav=8000.0,
            damage_by_actor={"主C": 1_200_000.0, "副C": 300_000.0},
            damage_by_owner={"主C": 1_200_000.0, "副C": 300_000.0},
            damage_by_type={},
            ult_counts={"辅助": 1, "主C": 1},
            action_counts={"辅助": 1, "主C": 1, "副C": 1},
            timeline=(
                ActionRecord(1, 20.0, 0, 1, "辅助", False, "Ultimate (终结技)", 1),
                ActionRecord(2, 25.0, 0, 1, "副C", False, "普攻", 2, damage=50000.0),
                ActionRecord(3, 40.0, 0, 1, "主C", False, "战技", 3, damage=500000.0),
                ActionRecord(4, 70.0, 0, 1, "主C", False, "Ultimate (终结技)", 4, damage=700000.0),
            ),
            ult_energy_overflow=40.0,
            ult_overflow_targets=(("辅助", 1, "主C", 40.0),),
        )
        searcher = RotationSearcher(cfg, base_plan=plan, evaluator=lambda p, _: o_low)
        cands = searcher._extract_pacing_candidates(plan, replay, max_ult_idx=3)
        self.assertGreater(len(cands), 0)
        first_sup_delay = next(
            c.get_member("辅助").ult_delays.get(1)
            for c in cands
            if c.get_member("辅助") and c.get_member("辅助").ult_delays.get(1) is not None
        )
        self.assertEqual(
            first_sup_delay,
            UltAnchor(window=UltWindow.AFTER_ULTIMATE.value, actor="主C", action=1),
        )

    def test_event_priority_pacing_break_phase_support_skill(self) -> None:
        from simulator.freerun import MemberPlan, PlanLock, RotationPlan, RotationSearcher, SearchOutcome
        from simulator.freerun.runner import ActionRecord, BattleResult

        cfg = FreeRunConfig(stage_id=30126122, members=("主C", "副C", "辅助", "破盾手"))
        plan = RotationPlan(
            members=(
                MemberPlan("主C", rotation="skill"),
                MemberPlan("副C", rotation="basic"),
                MemberPlan("辅助", rotation="skill"),
                MemberPlan("破盾手", rotation="skill"),
            ),
            lock=PlanLock(ults={"副C": 1, "辅助": 1, "破盾手": 1}),
        )
        replay = BattleResult(
            stage_id=30126122,
            seed=42,
            crit_mode="expected",
            cleared=True,
            team_wiped=False,
            final_av=180.0,
            final_cycle=0,
            final_wave=1,
            steps=5,
            total_damage=2_000_000.0,
            dpav=11000.0,
            damage_by_actor={"主C": 1_800_000.0, "副C": 100_000.0, "破盾手": 100_000.0},
            damage_by_owner={"主C": 1_800_000.0, "副C": 100_000.0, "破盾手": 100_000.0},
            damage_by_type={},
            ult_counts={"主C": 1},
            action_counts={"副C": 1, "辅助": 1, "破盾手": 1},
            timeline=(
                ActionRecord(1, 10.0, 0, 1, "主C", False, "Ultimate (终结技)", 1, damage=500000.0),
                ActionRecord(2, 15.0, 0, 1, "副C", False, "普攻", 2, damage=50000.0),
                ActionRecord(3, 20.0, 0, 1, "辅助", False, "战技", 3, damage=0.0),
                ActionRecord(4, 40.0, 0, 1, "Boss", True, "BossSkill", 99, triggered_phase=True),
                ActionRecord(5, 55.0, 0, 1, "破盾手", False, "战技", 4, damage=50000.0, triggered_break=True),
            ),
        )
        dummy_out = SearchOutcome(True, 0, 180.0, 0, 0.0, 2_000_000.0, 1, 2, 0)
        searcher = RotationSearcher(cfg, base_plan=plan, evaluator=lambda p, _: dummy_out)
        cands = searcher._extract_pacing_candidates(plan, replay, max_ult_idx=3)
        mc_delays = [
            c.get_member("主C").ult_delays.get(1)
            for c in cands
            if c.get_member("主C") and c.get_member("主C").ult_delays.get(1) is not None
        ]
        self.assertGreaterEqual(len(mc_delays), 3)
        actors = [a.actor for a in mc_delays]
        # Tier 0 (phase/break: boss, 破盾手) 与 Tier 1 (非伤害辅助战技: 辅助) 必须优先于 Tier 3 普通普攻(副C)
        self.assertIn("boss", actors)
        self.assertIn("破盾手", actors)
        self.assertIn("辅助", actors)
        idx_boss = actors.index("boss")
        idx_sup = actors.index("辅助")
        self.assertLess(idx_boss, idx_sup)
        for c in cands:
            for locked_m in ("副C", "辅助", "破盾手"):
                self.assertEqual(c.get_member(locked_m).ult_delays, {})

    def test_plan_controller_applied_telemetry_and_unapplied_strip(self) -> None:
        from simulator.freerun import (
            MemberPlan,
            PlanController,
            PlanLock,
            RotationPlan,
            RotationSearcher,
            SearchOutcome,
            UltAnchor,
            strip_overrides,
        )
        from simulator.freerun.runner import BattleResult

        # 1) 验证 strip_overrides 严格保护 PlanLock
        locked_plan = RotationPlan(
            members=(
                MemberPlan(
                    "辅助",
                    rotation="skill",
                    actions={1: "basic", 2: "basic"},
                    targets={1: "主C", 2: "主C"},
                    ult_targets={1: "主C", 2: "主C"},
                    ult_delays={1: UltAnchor(hold_never=True), 2: UltAnchor(hold_never=True)},
                ),
            ),
            lock=PlanLock(actions={"辅助": 1}, ults={"辅助": 1}),
        )
        stripped = strip_overrides(
            locked_plan,
            [
                ("辅助", "action", 1),
                ("辅助", "action", 2),
                ("辅助", "target", 1),
                ("辅助", "target", 2),
                ("辅助", "ult_target", 1),
                ("辅助", "ult_target", 2),
                ("辅助", "ult_delay", 1),
                ("辅助", "ult_delay", 2),
            ],
        )
        mp_s = stripped.get_member("辅助")
        assert mp_s is not None
        self.assertEqual(dict(mp_s.actions), {1: "basic"})
        self.assertEqual(dict(mp_s.targets), {1: "主C"})
        self.assertEqual(dict(mp_s.ult_targets), {1: "主C"})
        self.assertEqual(set(mp_s.ult_delays.keys()), {1})

        # 2) 在真实短时战斗中验证 PlanController 遥测未触发覆写与早停置空契约
        plan_real = RotationPlan(
            members=(
                MemberPlan(
                    "风堇",
                    rotation="skill",
                    actions={1: "skill", 99: "basic"},
                    ult_delays={99: UltAnchor(hold_never=True)},
                ),
                MemberPlan("长夜月", rotation="skill"),
            ),
            lock=PlanLock(actions={"风堇": 1}),
        )
        cfg_short = FreeRunConfig(
            stage_id=30126122,
            members=("风堇", "长夜月"),
            crit_mode=CritMode.EXPECTED,
            seed=42,
            av_budget=260.0,
            max_steps=8,
        )
        res_real = run_battle(
            cfg_short,
            roster=self.roster,
            loader=self.loader,
            stage_factory=self.stage_factory,
            controller=PlanController(plan_real),
        )
        self.assertFalse(res_real.early_stopped)
        self.assertIn(("风堇", "action", 99), res_real.unapplied_overrides)
        self.assertIn(("风堇", "ult_delay", 99), res_real.unapplied_overrides)
        self.assertNotIn(("风堇", "action", 1), res_real.unapplied_overrides)

        res_es = run_battle(
            cfg_short.with_overrides(early_stop_av=1.0),
            roster=self.roster,
            loader=self.loader,
            stage_factory=self.stage_factory,
            controller=PlanController(plan_real),
        )
        if res_es.early_stopped:
            self.assertEqual(res_es.unapplied_overrides, ())

        # 3) 验证 simplify_plan Step 0 一步批量剥离未生效覆写并保持锚定结果
        eval_calls = 0

        def _count_eval(p: RotationPlan, _eav: Optional[float]) -> SearchOutcome:
            nonlocal eval_calls
            eval_calls += 1
            return SearchOutcome(True, 0, 150.0, 0, 0.0, 1_000_000.0, 1, 2, p.override_count())

        searcher = RotationSearcher(cfg_short, base_plan=plan_real, evaluator=_count_eval)
        norm_p = searcher._normalize(plan_real)
        searcher._replay_cache[norm_p.canonical_key()] = BattleResult(
            stage_id=30126122,
            seed=42,
            crit_mode="expected",
            cleared=True,
            team_wiped=False,
            final_av=150.0,
            final_cycle=0,
            final_wave=1,
            steps=8,
            total_damage=1_000_000.0,
            dpav=6666.0,
            damage_by_actor={},
            damage_by_owner={},
            damage_by_type={},
            ult_counts={},
            action_counts={},
            unapplied_overrides=(("风堇", "action", 99), ("风堇", "ult_delay", 99)),
        )
        init_out = SearchOutcome(True, 0, 150.0, 0, 0.0, 1_000_000.0, 1, 2, norm_p.override_count())
        simp_p, _, _ = searcher.simplify_plan(norm_p, target_outcome=init_out)
        hy_mp = simp_p.get_member("风堇")
        assert hy_mp is not None
        self.assertEqual(dict(hy_mp.actions), {1: "skill"})
        self.assertEqual(hy_mp.ult_delays, {})
        self.assertLessEqual(eval_calls, 2)

    def test_ally_target_capability_detection_and_same_sign_2flip(self) -> None:
        from dataclasses import replace

        from simulator.freerun import MemberPlan, RotationPlan, RotationSearcher, SearchOutcome
        from simulator.freerun.runner import ActionRecord, BattleResult

        cfg = FreeRunConfig(stage_id=30126122, members=("主C", "副C", "辅助"))
        plan = RotationPlan(
            members=(
                MemberPlan("主C", rotation="basic"),
                MemberPlan("副C", rotation="basic"),
                MemberPlan("辅助", rotation="basic", default_target=None),
            )
        )
        # timeline 全是普攻（没有 single_ally），但 ally_target_capable_members 声明了「辅助」具备单拐能力
        replay_cap = BattleResult(
            stage_id=30126122,
            seed=42,
            crit_mode="expected",
            cleared=True,
            team_wiped=False,
            final_av=180.0,
            final_cycle=0,
            final_wave=1,
            steps=6,
            total_damage=1_000_000.0,
            dpav=5500.0,
            damage_by_actor={"主C": 800_000.0, "副C": 200_000.0},
            damage_by_owner={"主C": 800_000.0, "副C": 200_000.0},
            damage_by_type={},
            ult_counts={},
            action_counts={"主C": 2, "副C": 2, "辅助": 2},
            timeline=(
                ActionRecord(1, 20.0, 0, 1, "主C", False, "普攻", 1),
                ActionRecord(2, 30.0, 0, 1, "辅助", False, "普攻", 2),
                ActionRecord(3, 50.0, 0, 1, "主C", False, "普攻", 1),
            ),
            ally_target_capable_members=("辅助",),
        )

        # 1) 验证能力发现 + 敏感度探测将「辅助」标记为不敏感并跳过冗余单保搜索
        const_out = SearchOutcome(True, 0, 180.0, 0, 0.0, 1_000_000.0, 1, 0, 0)
        s1 = RotationSearcher(cfg, base_plan=plan, evaluator=lambda p, _: replace(const_out, override_count=p.override_count()))
        r_ctx = s1._analyze_replay_context(plan, replay_cap)
        self.assertIn("辅助", r_ctx["ally_target_members"])
        t_cands_before = s1._extract_target_candidates(plan, replay_cap, max_action_idx=3, max_ult_idx=1, max_candidates=20)
        self.assertTrue(any(c.get_member("辅助").default_target == "主C" for c in t_cands_before))

        s1._coordinate_descent_single(plan, const_out, budget=60, replay=replay_cap)
        self.assertIn("辅助", s1._insensitive_ally_target_members)
        t_cands_after = s1._extract_target_candidates(plan, replay_cap, max_action_idx=3, max_ult_idx=1, max_candidates=20)
        self.assertFalse(any(c.get_member("辅助").default_target == "主C" for c in t_cands_after))

        # 2) 验证 Pass B-2：同人连续两动 A->E + A->E 突破（单改任一动无提升）
        def _double_e_eval(p: RotationPlan, _eav: Optional[float]) -> SearchOutcome:
            mc = p.get_member("主C")
            if mc and mc.actions.get(1) == "skill" and mc.actions.get(2) == "skill":
                return SearchOutcome(True, 0, 140.0, 0, 0.0, 1_600_000.0, 1, 2, p.override_count())
            return SearchOutcome(True, 0, 180.0, 0, 0.0, 1_000_000.0, 1, 1, p.override_count())

        s2 = RotationSearcher(cfg, base_plan=plan, evaluator=_double_e_eval)
        sw_p, sw_o, _ = s2._sweep_action_flips_and_guided_pairs(
            plan,
            SearchOutcome(True, 0, 180.0, 0, 0.0, 1_000_000.0, 1, 1, 0),
            replay_cap,
            max_action_idx=3,
            budget=20,
        )
        self.assertAlmostEqual(sw_o.final_av, 140.0, places=4)
        self.assertEqual(sw_p.get_member("主C").actions.get(1), "skill")
        self.assertEqual(sw_p.get_member("主C").actions.get(2), "skill")

    def test_simplify_rotation_compression_and_anchor_formatting(self) -> None:
        from simulator.freerun import MemberPlan, RotationPlan, RotationSearcher, SearchOutcome, UltAnchor
        from simulator.freerun.runner import ActionRecord, BattleResult
        from simulator.freerun.search import _format_ult_anchor

        # 1) 验证 _format_ult_anchor 可读格式
        self.assertEqual(_format_ult_anchor(UltAnchor(hold_never=True)), "留大不放")
        self.assertEqual(_format_ult_anchor(UltAnchor(window=UltWindow.WAVE_START.value, wave=2)), "Wave 2 开波")
        self.assertEqual(
            _format_ult_anchor(UltAnchor(window=UltWindow.AFTER_ULTIMATE.value, actor="停云", action=1)),
            "停云 终结技#1 终结技后",
        )
        self.assertEqual(
            _format_ult_anchor(UltAnchor(window=UltWindow.AFTER_ACTION.value, actor="boss")),
            "Boss 行动后",
        )

        # 2) 验证整套循环 rotation="skill-every-2" 被压缩为单动覆写 action#4="basic"
        cfg = FreeRunConfig(stage_id=30126122, members=("主C", "辅助"))
        base_plan = RotationPlan(members=(MemberPlan("主C", rotation="skill"), MemberPlan("辅助", rotation=None)))
        opt_plan = RotationPlan(
            members=(MemberPlan("主C", rotation="skill"), MemberPlan("辅助", rotation="skill-every-2"))
        )

        def _turn4_basic_eval(p: RotationPlan, _eav: Optional[float]) -> SearchOutcome:
            sup = p.get_member("辅助")
            cyc = sup.rotation if sup else None
            acts = sup.actions if sup else {}
            if 4 in acts:
                t4 = acts[4]
            elif cyc == "skill-every-2":
                t4 = "basic"
            else:
                t4 = "skill"  # 默认 EAA 第 4 动为 E
            good = t4 == "basic"
            return SearchOutcome(
                True,
                0,
                160.0 if good else 190.0,
                0,
                0.0,
                1_500_000.0 if good else 1_100_000.0,
                1,
                2,
                p.override_count(),
            )

        searcher = RotationSearcher(cfg, base_plan=base_plan, evaluator=_turn4_basic_eval)
        norm_opt = searcher._normalize(opt_plan)
        searcher._replay_cache[norm_opt.canonical_key()] = BattleResult(
            stage_id=30126122,
            seed=42,
            crit_mode="expected",
            cleared=True,
            team_wiped=False,
            final_av=160.0,
            final_cycle=0,
            final_wave=1,
            steps=5,
            total_damage=1_500_000.0,
            dpav=9375.0,
            damage_by_actor={},
            damage_by_owner={},
            damage_by_type={},
            ult_counts={},
            action_counts={"辅助": 5},
            timeline=(
                ActionRecord(1, 20.0, 0, 1, "辅助", False, "战技", 1),
                ActionRecord(2, 40.0, 0, 1, "辅助", False, "普攻", 2),
                ActionRecord(3, 60.0, 0, 1, "辅助", False, "战技", 1),
                ActionRecord(4, 80.0, 0, 1, "辅助", False, "普攻", 2),
                ActionRecord(5, 100.0, 0, 1, "辅助", False, "战技", 1),
            ),
        )
        anchor_out = _turn4_basic_eval(norm_opt, None)
        simp_p, simp_o, reasons = searcher.simplify_plan(norm_opt, target_outcome=anchor_out)
        self.assertAlmostEqual(simp_o.final_av, 160.0, places=4)
        sup_s = simp_p.get_member("辅助")
        assert sup_s is not None
        self.assertIsNone(sup_s.rotation)
        self.assertEqual(dict(sup_s.actions), {4: "basic"})
        self.assertTrue(any(r.member == "辅助" and r.key == "action#4" and r.value == "basic" for r in reasons))


if __name__ == "__main__":
    unittest.main()
