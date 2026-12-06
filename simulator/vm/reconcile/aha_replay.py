# coding: utf-8
"""V2 回放期非欢愉队阿哈（Elation_00_Skill41）隔离先知适配器。

将历史混在 ``DataDrivenStageDirector`` 中的回放期阿哈伤害/伴生微伤回能/回合冲刷旁路
全部收敛至 Layer 4（``simulator.vm.reconcile``），使 Layer 2 关卡导演仅保留通用
外部中断点钩子 ``_replay_interrupt_oracle``，待后续 Milestone 1D-2 将相关日志
迁移至原生 ``BattleEventAbility_Elation_00_Skill41_Phase2`` 弹射先知执行后即可退场。
"""

from __future__ import annotations

from typing import Any, Dict, Optional, Set

from simulator.events import EnemyDefeatedEvent, HPLostEvent, TurnBeginEvent
from simulator.lifecycle import emit_sim_event
from simulator.status import StatType
from simulator.vm.expr import dotnet_hash
from simulator.vm.reconcile.models import AhaTurnRecord, LogMetadata


class AhaReplayOracle:
    """Layer 4 V2 回放期非欢愉队阿哈回合隔离适配器。"""

    def __init__(self, sim: Any, meta: LogMetadata) -> None:
        self.sim = sim
        self.meta = meta
        self._triggered_indices: Set[int] = set()
        self._checked_indices: Set[int] = set()
        self._pending_aha_turn: bool = False
        self._published_aha_turn_avs: Set[float] = set()
        self._aha_hit_enemies: Set[str] = set()
        self._in_dispatch: bool = False
        self.total_special_damage: float = 0.0

    def peek_next_av(self, now0: float, landing_av: float) -> Optional[float]:
        """返回 ``(now0, landing_av)`` 区间内最早的未触发阿哈中断 AV。"""
        best: Optional[float] = None
        for idx, rec in enumerate(self.meta.aha_turns):
            if idx in self._triggered_indices or idx in self._checked_indices:
                continue
            cand_f = float(rec.av)
            if now0 + 1e-6 < cand_f < landing_av - 1e-6:
                if best is None or cand_f < best:
                    best = cand_f
        return best

    def on_av_reached(self, av: float, director: Any) -> None:
        """时钟到达或步进检查点时标记并按序兑现到期阿哈回合先知。"""
        if director is not None and self.meta.aha_turns:
            director.suppress_aha_sprout_advance = True
        for idx, rec in enumerate(self.meta.aha_turns):
            if abs(float(rec.av) - av) <= 1e-5:
                self._checked_indices.add(idx)
        if self._in_dispatch:
            return
        self._in_dispatch = True
        try:
            for idx, rec in enumerate(self.meta.aha_turns):
                if idx in self._triggered_indices:
                    continue
                if av >= float(rec.av) - 1e-6:
                    self._triggered_indices.add(idx)
                    self._dispatch_aha_turn(rec, director)
        finally:
            self._in_dispatch = False

    def _dispatch_aha_turn(self, rec: AhaTurnRecord, director: Any) -> None:
        sim = self.sim
        if hasattr(sim, "_action_seq"):
            sim._action_seq += 1

        dmg_by_enemy: Dict[str, float] = {}
        lethal_names: Set[str] = {
            self.meta.enemy_uid_map.get(u, str(u)) for u in rec.lethal_enemy_uids
        }
        v2_dmgs = self.meta.v2_aha_damages.get(round(rec.av, 2))
        if v2_dmgs:
            for ename, dmg in v2_dmgs:
                dmg_by_enemy[ename] = dmg_by_enemy.get(ename, 0.0) + float(dmg)
        else:
            for euid, dmg in rec.enemy_damages:
                ename = self.meta.enemy_uid_map.get(euid)
                if not ename:
                    continue
                dmg_by_enemy[ename] = dmg_by_enemy.get(ename, 0.0) + float(dmg)

        for ename, tot_d in dmg_by_enemy.items():
            eff_d = (tot_d + 10000.0) if ename in lethal_names else tot_d
            self._apply_hp_damage(director, ename, eff_d)

        for owner, sp_cnt in rec.ally_sp_gain_counts.items():
            hp_cnt = rec.ally_chip_hits.count(owner)
            extra_memo_chips = max(0, sp_cnt - hp_cnt)
            for _ in range(extra_memo_chips):
                living_memos = [
                    e for e in getattr(sim, "entities", ())
                    if getattr(e, "is_memosprite", False)
                    and getattr(e, "current_hp", 0.0) > 0
                ]
                m_ent = next(
                    (
                        e for e in living_memos
                        if owner in (
                            getattr(e, "master_name", None),
                            getattr(e, "summoner_name", None),
                            getattr(e, "owner_name", None),
                        )
                    ),
                    living_memos[0] if len(living_memos) == 1 else None,
                )
                if m_ent is not None:
                    self._apply_ally_chip_hit(m_ent.name)

        for aname in rec.ally_chip_hits:
            self._apply_ally_chip_hit(aname)

        self._flush_ally_talent_heals(director)

    def _apply_hp_damage(self, director: Any, target_name: str, dmg: float) -> float:
        sim = self.sim
        self._pending_aha_turn = True
        av_key = round(float(sim.current_av), 2)
        if av_key not in self._published_aha_turn_avs:
            self._published_aha_turn_avs.add(av_key)
            sim._turn_seq = getattr(sim, "_turn_seq", 0) + 1
            emit_sim_event(
                sim,
                TurnBeginEvent(
                    av=av_key,
                    cycle=int(sim.current_cycle),
                    actor_id="阿哈",
                    actor_name="阿哈",
                    speed=0.0,
                    turn_id=sim._turn_seq,
                ),
            )
        ent = (
            director._resolve_enemy_target(target_name)
            if (director is not None and hasattr(director, "_resolve_enemy_target"))
            else sim.get_entity(target_name)
        )
        if ent is None or ent.current_hp <= 0:
            return 0.0
        self._aha_hit_enemies.add(ent.name)
        if dmg <= 0.0:
            return 0.0
        kit = getattr(ent, "kit", None)
        effective_dmg = dmg
        vm_rt = getattr(sim, "vm_runtime", None)
        gluttony_div = 1.0
        if vm_rt is not None:
            h_ft = dotnet_hash("MDF_FirstTriggered")
            h_p4 = dotnet_hash("MDF_Param4")
            for mod in vm_rt.modifier_engine.get_modifiers(ent.name):
                if "Gluttony" in mod.name and float(mod.dynamic_values.get(h_ft, 0.0)) == 1.0:
                    p4 = float(mod.dynamic_values.get(h_p4, 0.0))
                    if p4 > 0.0:
                        gluttony_div = 1.0 + p4
                        break
        raw_aha_dmg = effective_dmg / gluttony_div
        if kit is not None and hasattr(kit, "intercept_incoming_damage"):
            raw_aha_dmg = kit.intercept_incoming_damage(ent.name, raw_aha_dmg)
        if raw_aha_dmg > 0.0 and kit is not None and hasattr(kit, "intercept_hp_loss"):
            raw_aha_dmg = kit.intercept_hp_loss(ent.name, raw_aha_dmg)
        actual = min(ent.current_hp, raw_aha_dmg)
        ent.current_hp = max(0.0, ent.current_hp - raw_aha_dmg)
        self.total_special_damage += dmg
        if actual > 0.0 and vm_rt is not None:
            vm_rt.modifier_engine.notify_entangle_being_attacked(
                ent.name,
                "阿哈",
                attack_type="ElationDamage",
            )
            vm_rt.modifier_engine.dispatch_event(
                "OnHPChange",
                owner_id=ent.name,
                param_entity_id="阿哈",
                change_value=-float(actual),
                current_attack_type="ElationDamage",
                param_flags=("IsHPChangeByDamage",),
            )
            runner = getattr(director, "runner", None) if director is not None else None
            if runner is not None:
                try:
                    mrs = runner.get_enemy_state(ent.name)
                    if getattr(mrs, "_limbo_pending", False):
                        setattr(mrs, "_limbo_pending", False)
                        vm_rt.modifier_engine.dispatch_event("OnLimboWaitHeal", owner_id=ent.name, param_entity_id="阿哈")
                except KeyError:
                    pass
        if ent.current_hp <= 0.0:
            if vm_rt is not None:
                vm_rt.modifier_engine.dispatch_event("OnBeforeDying", owner_id=ent.name, param_entity_id="阿哈")
                vm_rt.modifier_engine.destroy_all_for_entity(ent.name)
            emit_sim_event(
                sim,
                EnemyDefeatedEvent(
                    av=float(sim.current_av),
                    cycle=int(sim.current_cycle),
                    attacker_name="阿哈",
                    target_name=ent.name,
                ),
            )
            runner = getattr(director, "runner", None) if director is not None else None
            if runner is not None:
                runner.state.enemies = [
                    m for m in runner.state.enemies if m.entity.name != ent.name
                ]
            sim.entities[:] = [
                e for e in sim.entities if e is not ent
            ]
        return actual

    def _apply_ally_chip_hit(self, target_name: str) -> None:
        """阿哈回合伴生 1.0 基础伤害（Lv.95 DEF 减免）与 +2.0 基础受击回能。"""
        sim = self.sim
        self._pending_aha_turn = True
        ent = sim.get_entity(target_name)
        if ent is None or ent.current_hp <= 0:
            return
        sm = getattr(sim, "status_mgr", None)
        def_val = (
            sm.calculate_stat(ent.name, getattr(ent, "base_def", 1000.0), StatType.DEF)
            if sm is not None
            else getattr(ent, "base_def", 1000.0)
        )
        atk_lvl_coeff = 95 * 10 + 200
        dmg = 1.0 * atk_lvl_coeff / (atk_lvl_coeff + max(0.0, def_val))
        actual = min(max(0.0, ent.current_hp - 1.0), dmg) if ent.current_hp > 1.0 else 0.0
        ent.current_hp = max(1.0, ent.current_hp - dmg) if ent.current_hp > 0.0 else 0.0
        if actual > 0.0:
            vm_rt = getattr(sim, "vm_runtime", None)
            if vm_rt is not None:
                vm_rt.lifecycle.open_enemy_attack = "阿哈"
                vm_rt.modifier_engine.dispatch_event("OnBeforeBeingHitAll", owner_id=ent.name, param_entity_id="阿哈")
                emit_sim_event(
                    sim,
                    HPLostEvent(
                        av=round(sim.current_av, 2),
                        cycle=sim.current_cycle,
                        entity_name=ent.name,
                        amount=actual,
                        hp_left=ent.current_hp,
                        cause="attack_damage",
                    ),
                )
                vm_rt.modifier_engine.dispatch_event("OnAfterBeingHitAll", owner_id=ent.name, param_entity_id="阿哈")
        energy_target = ent
        if getattr(ent, "is_memosprite", False) and getattr(ent, "max_energy", 0.0) <= 0.0:
            master_name = getattr(ent, "master_name", None)
            if master_name:
                m_ent = sim.get_entity(master_name)
                if m_ent is not None:
                    energy_target = m_ent
        if hasattr(energy_target, "gain_sp"):
            energy_target.gain_sp(2.0)
        elif hasattr(energy_target, "energy") and hasattr(energy_target, "max_energy"):
            err = (
                sm.calculate_stat(energy_target.name, getattr(energy_target, "base_err", 1.0), StatType.ERR)
                if sm is not None
                else getattr(energy_target, "base_err", 1.0)
            )
            energy_target.energy = min(energy_target.max_energy, energy_target.energy + 2.0 * err)

    def _flush_ally_talent_heals(self, director: Any) -> None:
        sim = self.sim
        rt = getattr(sim, "vm_runtime", None)
        if rt is None:
            return
        hit_enemies = list(self._aha_hit_enemies)
        if hit_enemies:
            self._aha_hit_enemies.clear()
            for ename in hit_enemies:
                e_obj = sim.get_entity(ename)
                if e_obj is not None and e_obj.current_hp > 0.0:
                    rt.modifier_engine.dispatch_event(
                        "OnAfterBeingAttacked",
                        owner_id=ename,
                        param_entity_id="阿哈",
                    )
                e_obj = sim.get_entity(ename)
                if e_obj is not None and e_obj.current_hp > 0.0:
                    rt.modifier_engine.dispatch_event(
                        "OnAfterBeingAttackedEnd",
                        owner_id=ename,
                        param_entity_id="阿哈",
                    )
        rt.modifier_engine.dispatch_event("OnListenBeforeTurnPhase1End", param_entity_id="__LEVEL__")
        rt.end_being_attacked("阿哈")
        if self._pending_aha_turn:
            self._pending_aha_turn = False
            rt.modifier_engine.dispatch_event("OnListenTurnEnd", param_entity_id="阿哈")
            cur_ent = getattr(sim, "_current_turn_entity", None)
            if cur_ent is not None:
                rt.modifier_engine.dispatch_event("OnListenTurnBegin", param_entity_id=cur_ent.name)
