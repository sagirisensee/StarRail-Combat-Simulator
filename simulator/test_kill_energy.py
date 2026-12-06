# coding: utf-8
"""击杀回能测试: 击败敌方目标时击杀者恢复 10 点能量 (受 ERR 放大), 忆灵击杀归主人。"""
import unittest

from simulator.core import TurnSimulator, Entity
from simulator.events import EnemyDefeatedEvent
from simulator.lifecycle import enter_deathrattle_limbo
from simulator.status import StatType
from simulator.vm.executor import ExecutionContext
from simulator.vm.runtime import VMRuntime


def _make_sim():
    hero = Entity(name="测试主C", base_speed=120.0, base_atk=1500.0, max_hp=5000.0, current_hp=5000.0, max_energy=120.0)
    spirit = Entity(
        name="测试忆灵",
        base_speed=120.0,
        base_atk=1500.0,
        max_hp=3000.0,
        current_hp=3000.0,
        is_memosprite=True,
        master_name="测试主C",
    )
    enemy = Entity(name="残血敌人", base_speed=90.0, max_hp=100.0, current_hp=100.0, is_enemy=True)
    sim = TurnSimulator(entities=[hero, spirit, enemy], auto_ult=False)
    return sim


class TestKillEnergy(unittest.TestCase):
    def test_killer_gains_energy_on_kill(self):
        sim = _make_sim()
        hero = sim.get_entity("测试主C")
        hero.energy = 0.0
        err = sim.port.stat("测试主C", StatType.ERR) or 1.0
        sim.port.attack("测试主C", "残血敌人", element="Ice", atk_multiplier=50.0, toughness_damage=0.0)
        sim.resolver.resolve_all()
        self.assertEqual(sim.get_entity("残血敌人").current_hp, 0.0)
        self.assertAlmostEqual(hero.energy, 10.0 * err, delta=0.6)

    def test_no_energy_when_target_survives(self):
        sim = _make_sim()
        hero = sim.get_entity("测试主C")
        hero.energy = 0.0
        sim.port.attack("测试主C", "残血敌人", element="Ice", atk_multiplier=0.01, toughness_damage=0.0)
        sim.resolver.resolve_all()
        self.assertGreater(sim.get_entity("残血敌人").current_hp, 0.0)
        self.assertAlmostEqual(hero.energy, 0.0, delta=0.01)

    def test_memosprite_kill_grants_master(self):
        sim = _make_sim()
        hero = sim.get_entity("测试主C")
        hero.energy = 0.0
        err = sim.port.stat("测试主C", StatType.ERR) or 1.0
        sim.port.attack("测试忆灵", "残血敌人", element="Ice", atk_multiplier=50.0, toughness_damage=0.0, scaling_stat="hp")
        sim.resolver.resolve_all()
        self.assertEqual(sim.get_entity("残血敌人").current_hp, 0.0)
        self.assertAlmostEqual(hero.energy, 10.0 * err, delta=0.6)

    def test_deferred_deathrattle_kill_grants_energy_to_avatar_and_memosprite_master(self):
        for killer_name in ("测试主C", "测试忆灵"):
            with self.subTest(killer=killer_name):
                sim = _make_sim()
                rt = VMRuntime(sim)
                sim.vm_runtime = rt
                hero = sim.get_entity("测试主C")
                enemy = sim.get_entity("残血敌人")
                hero.energy = 0.0
                enemy.current_hp = 0.0
                enter_deathrattle_limbo(enemy)
                setattr(enemy, "_deferred_defeat_killer", killer_name)
                setattr(enemy, "_deferred_listen_die", True)

                defeated_events = []
                sim.event_bus.subscribe(EnemyDefeatedEvent, defeated_events.append)

                err = sim.port.stat("测试主C", StatType.ERR) or 1.0
                rt.lifecycle._finalize_limbo_entity(enemy)

                self.assertAlmostEqual(hero.energy, 10.0 * err, delta=1e-6)
                self.assertEqual(len(defeated_events), 1)
                self.assertEqual(defeated_events[0].attacker_name, killer_name)
                self.assertEqual(defeated_events[0].target_name, "残血敌人")
                self.assertFalse(getattr(enemy, "_in_deathrattle_limbo", False))
                self.assertEqual(getattr(enemy, "_deferred_defeat_killer", ""), "")

    def test_force_kill_on_limbo_enemy_preserves_deferred_kill_energy_and_event(self):
        sim = _make_sim()
        rt = VMRuntime(sim)
        sim.vm_runtime = rt
        hero = sim.get_entity("测试主C")
        enemy = sim.get_entity("残血敌人")
        hero.energy = 0.0
        enemy.current_hp = 0.0
        enter_deathrattle_limbo(enemy)
        setattr(enemy, "_deferred_defeat_killer", "测试忆灵")
        setattr(enemy, "_deferred_listen_die", True)

        defeated_events = []
        sim.event_bus.subscribe(EnemyDefeatedEvent, defeated_events.append)

        err = sim.port.stat("测试主C", StatType.ERR) or 1.0
        ctx = ExecutionContext(runtime=rt, caster_id="__LEVEL__", ability_name="Test_KillAll")
        rt.executor.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.ForceKill",
                    "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllDarkTeam"},
                }
            ],
            ctx,
        )

        self.assertAlmostEqual(hero.energy, 10.0 * err, delta=1e-6)
        self.assertEqual(len(defeated_events), 1)
        self.assertEqual(defeated_events[0].attacker_name, "测试忆灵")
        self.assertEqual(defeated_events[0].target_name, "残血敌人")

    def test_force_kill_mute_all_trigger_death_skips_deferred_kill_energy(self):
        sim = _make_sim()
        rt = VMRuntime(sim)
        sim.vm_runtime = rt
        hero = sim.get_entity("测试主C")
        enemy = sim.get_entity("残血敌人")
        hero.energy = 0.0
        enemy.current_hp = 0.0
        enter_deathrattle_limbo(enemy)
        setattr(enemy, "_deferred_defeat_killer", "测试忆灵")
        setattr(enemy, "_deferred_listen_die", True)

        defeated_events = []
        sim.event_bus.subscribe(EnemyDefeatedEvent, defeated_events.append)

        ctx = ExecutionContext(runtime=rt, caster_id="__LEVEL__", ability_name="Test_MuteKillAll")
        rt.executor.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.ForceKill",
                    "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllDarkTeam"},
                    "MuteAllTriggerDeath": True,
                }
            ],
            ctx,
        )

        self.assertAlmostEqual(hero.energy, 0.0, delta=1e-6)
        self.assertEqual(defeated_events, [])


if __name__ == "__main__":
    unittest.main()
