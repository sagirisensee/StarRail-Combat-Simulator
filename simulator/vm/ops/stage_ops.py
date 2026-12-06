# coding: utf-8
"""ConfigAbility VM 关卡、怪物机制、弱点/削韧与无限波次算子 Mixin。"""

from __future__ import annotations

from typing import Any, Dict, List, Mapping, Optional

from ...events import EnemyDefeatedEvent, HPLostEvent, WeaknessBreakEvent
from ...lifecycle import clear_deathrattle_limbo, emit_sim_event
from ...status import StatType
from ..expr import dotnet_hash
from ..target_alias import ExecutionContext
from .predicates import _get_stage_runner, _str_val

_WEAK_ELEMENT_BITMASK: Dict[str, int] = {
    "Physical": 1,
    "Fire": 2,
    "Ice": 4,
    "Thunder": 8,
    "Wind": 16,
    "Quantum": 32,
    "Imaginary": 64,
}


class StageOpsMixin:
    """SummonMonster / SetMonsterPhase / LockHP / Weakness / DamageStance / InfiniteWave / ForceKill 算子。"""

    def _op_toggle_team_formation(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        sim = self.rt.sim
        me = self.rt.modifier_engine
        t = task.get("$type", "")
        tgt_spec = task.get("TargetType") or {
            "Alias": ("ModifierOwnerEntity" if ctx.modifier_owner_id else "Caster")
        }
        targets = self._resolve_targets(tgt_spec, ctx)
        remove_from_formation = t == "RPG.GameCore.RemoveEntityFromTeamFormation"
        for tid in targets:
            ent = sim.get_entity(tid)
            if ent is not None:
                if remove_from_formation:
                    ent._not_in_formation = True
                    ent.is_unselectable = True
                    setattr(ent, "_formation_index", None)
                else:
                    ent._not_in_formation = False
                    has_other_unsel = any(
                        not m._destroyed and getattr(m, "_attached_unselectable", False)
                        for m in me.get_modifiers(tid)
                    )
                    if (
                        not has_other_unsel
                        and not getattr(ent, "_static_unselectable", False)
                        and not getattr(ent, "_is_stage_controller", False)
                    ):
                        ent.is_unselectable = False

    def _op_set_character_formation(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        if (
            task.get("Type") in ("Anchor", "Follow", "Fixed")
            or task.get("IsActive") is False
            or task.get("TeamFormationIndex") is None
        ):
            return
        sim = self.rt.sim
        me = self.rt.modifier_engine
        fidx = int(round(self._eval_num(task.get("TeamFormationIndex"), ctx, 0.0)))
        targets = self._resolve_targets(task.get("TargetType"), ctx)
        for tid in targets:
            ent = sim.get_entity(tid)
            if ent is None:
                continue
            ent._not_in_formation = False
            setattr(ent, "_formation_index", fidx)
            has_other_unsel = any(
                not m._destroyed and getattr(m, "_attached_unselectable", False)
                for m in me.get_modifiers(tid)
            )
            if (
                not has_other_unsel
                and not getattr(ent, "_static_unselectable", False)
                and not getattr(ent, "_is_stage_controller", False)
            ):
                ent.is_unselectable = False

    def _op_force_kill(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        rt = self.rt
        sim = rt.sim
        me = rt.modifier_engine
        targets = self._resolve_targets(task.get("TargetType"), ctx)
        mute_death = bool(task.get("MuteAllTriggerDeath", False))
        for tid in targets:
            ent = sim.get_entity(tid)
            if ent is None:
                continue
            if getattr(ent, "is_enemy", False):
                rt.record_entity_team(ent)
                # 已进入亡语悬停且仍保有 Deathrattle 动作（如已被去除 Initiate 但仍有 Power 遗赠）的敌方，等待其亡语队列完成后再清场
                if (
                    getattr(ent, "_in_deathrattle_limbo", False)
                    and int(getattr(ent, "_pending_deathrattle_actions", 0) or 0) > 0
                    and me.has_behavior_flag(tid, "Deathrattle")
                ):
                    setattr(ent, "_die_immediately_after_deathrattle", True)
                    continue
            if getattr(ent, "is_memosprite", False):
                me.dispatch_event("OnDeathrattle", owner_id=tid, param_entity_id=tid)
                master_id = getattr(ent, "master_name", None)
                me.dispatch_event(
                    "OnTriggerDeathrattle",
                    owner_id=master_id,
                    param_entity_id=tid,
                )
                if not mute_death and me.has_modifier(tid, "MMonster_W4_Griffin_00_Debuff_Avatar_Status"):
                    me.dispatch_event("OnTriggerDeath", owner_id=tid, param_entity_id=tid)
                    done_set = getattr(rt, "_pre_despawn_trigger_death_done", None)
                    if done_set is None:
                        done_set = set()
                        setattr(rt, "_pre_despawn_trigger_death_done", done_set)
                    done_set.add(tid)
            prev_hp = float(getattr(ent, "current_hp", 0.0))
            deferred_killer = str(getattr(ent, "_deferred_listen_die_killer", "") or "")
            setattr(ent, "_deferred_listen_die_killer", "")
            def_killer = str(getattr(ent, "_deferred_defeat_killer", "") or "")
            setattr(ent, "_deferred_defeat_killer", "")
            was_limbo, was_deferred_die = clear_deathrattle_limbo(ent)
            ent.current_hp = 0.0
            mute_hp_change = bool(task.get("MuteHpChange", False))
            if not mute_hp_change and not getattr(ent, "is_enemy", False) and prev_hp > 0.0:
                emit_sim_event(
                    sim,
                    HPLostEvent(
                        av=round(float(sim.current_av), 2),
                        cycle=int(sim.current_cycle),
                        entity_name=tid,
                        amount=prev_hp,
                        hp_left=0.0,
                        cause="ForceKill",
                    ),
                )
            if getattr(ent, "is_enemy", False):
                eff_attacker = ctx.caster_id or ""
                c_ent = sim.get_entity(eff_attacker) if eff_attacker and eff_attacker != "__LEVEL__" else None
                if eff_attacker in ("", "__LEVEL__") or (c_ent is not None and getattr(c_ent, "monster_id", 0) == 8003060):
                    eff_attacker = getattr(rt, "_last_enemy_killer_id", "") or getattr(rt, "_current_attacker_id", "") or eff_attacker
                if prev_hp > 0.0:
                    emit_sim_event(
                        sim,
                        EnemyDefeatedEvent(
                            av=float(sim.current_av),
                            cycle=int(sim.current_cycle),
                            attacker_name=eff_attacker,
                            target_name=tid,
                        ),
                    )
                else:
                    if not mute_death and def_killer and was_limbo:
                        rt.lifecycle._grant_deferred_kill_energy_and_event(ent, def_killer)
                    if not mute_death and (was_deferred_die or was_limbo):
                        rt.lifecycle.defer_or_dispatch_listen_die(
                            tid,
                            killer_id=(deferred_killer or def_killer or eff_attacker),
                            defer_in_after_attack=False,
                        )
                me.destroy_all_for_entity(tid)
                runner = _get_stage_runner(sim)
                is_inf_stage = bool(
                    runner is not None
                    and getattr(getattr(runner.built_stage, "source_spec", None), "stage_infinite_group_id", None) is not None
                )
                if runner is not None and not is_inf_stage:
                    runner.state.enemies[:] = [m for m in runner.state.enemies if m.entity.name != tid]
                sim.entities[:] = [e for e in sim.entities if e.name != tid]
                rt.lifecycle.discard_pending_dead(tid)
            else:
                me.destroy_all_for_entity(tid)
                if not mute_death and (prev_hp > 0.0 or getattr(ent, "is_memosprite", False)):
                    me.dispatch_event("OnListenCharacterDie", param_entity_id=tid)
            if getattr(ent, "is_memosprite", False) or getattr(ent, "is_countdown", False):
                sim.port.despawn_spirit(tid, reason="ForceKill")
            be_list = rt.named_targets.get("BattleEventEntityList")
            if be_list and tid in be_list:
                rt.named_targets["BattleEventEntityList"] = [x for x in be_list if x != tid]

    def _op_damage_perform_finish(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        self.rt.lifecycle.settle_attack_boundary()

    def _op_trigger_skip_dead_handler(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        self.rt.lifecycle.flush_skip_dead()

    def _op_summon_monster(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        rt = self.rt
        sim = rt.sim
        if getattr(rt, "_skip_vm_summon_monster", False):
            return
        director = getattr(sim, "_stage_director", None)
        data_list = task.get("SummonMonsterDataList") or []
        if data_list and isinstance(data_list[0], Mapping) and data_list[0].get("LocationType") == "FormationRecord":
            runner = _get_stage_runner(sim)
            if runner is not None and hasattr(runner, "refill_next_infinite_monster"):
                slot_spec = data_list[0].get("MonsterSlot")
                slot_val = int(round(self._eval_num(slot_spec, ctx, -1.0))) if slot_spec is not None else -1
                dr_spec = task.get("DelayRatio")
                dr_val = self._eval_num(dr_spec, ctx, 0.3) if dr_spec is not None else None
                ent = runner.refill_next_infinite_monster(
                    formation_slot=(slot_val if slot_val >= 0 else None),
                    delay_ratio=dr_val,
                )
                if ent is not None:
                    rt.named_targets["LastSummonMonsters"] = [ent.name]
                    if director is not None:
                        director.sync_spawned_entities()
            return
        if director is not None and hasattr(director, "summon_enemy"):
            spawned = director.summon_enemy(
                ctx.caster_id,
                task,
                dynamic_resolver=lambda h: self.rt.resolve_hash(
                    ctx.caster_id, h, ability_name=ctx.ability_name, local_ctx=ctx
                ),
            )
            rt.named_targets["LastSummonMonsters"] = [e.name for e in (spawned or ()) if e is not None]

    def _op_set_monster_phase(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        sim = self.rt.sim
        director = getattr(sim, "_stage_director", None)
        if director is not None and hasattr(director, "trigger_monster_phase_transition"):
            mode = str(task.get("SetMode") or task.get("Mode") or "Set")
            if "PhaseValue" in task:
                val_spec = task.get("PhaseValue")
            elif "PhaseNum" in task:
                val_spec = task.get("PhaseNum")
            else:
                val_spec = task.get("Value")
            val = (
                int(round(self._eval_num(val_spec, ctx, 1.0)))
                if val_spec is not None
                else (1 if mode == "Set" else None)
            )
            targets = self._resolve_targets(task.get("TargetType"), ctx) or [ctx.caster_id]
            for tid in targets:
                director.trigger_monster_phase_transition(tid, mode=mode, value=val)

    def _op_stage_runner_task(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        sim = self.rt.sim
        me = self.rt.modifier_engine
        t = task.get("$type", "")
        if t == "RPG.GameCore.LockHP" and ctx.modifier_instance is not None:
            setattr(ctx.modifier_instance, "_applied_lock_hp", True)
        runner = _get_stage_runner(sim)
        if runner is not None and hasattr(runner, "execute_stage_task"):
            targets = (
                self._resolve_targets(task.get("TargetType"), ctx)
                if task.get("TargetType") is not None
                else [ctx.modifier_owner_id or ctx.caster_id]
            )
            for tid in targets or [ctx.modifier_owner_id or ctx.caster_id]:
                tgt_eb = sim.get_entity(tid)
                was_broken_eb = bool(tgt_eb is not None and getattr(tgt_eb, "is_broken", False))
                runner.execute_stage_task(
                    task,
                    caster_name=tid,
                    dynamic_resolver=lambda h: self.rt.resolve_hash(
                        ctx.caster_id, h, ability_name=ctx.ability_name, local_ctx=ctx
                    ),
                )
                if (
                    t in ("RPG.GameCore.ExitBreakState", "RPG.GameCore.ResetStance")
                    and was_broken_eb
                    and tgt_eb is not None
                    and not getattr(tgt_eb, "is_broken", False)
                ):
                    me.dispatch_event("OnEndBreak", owner_id=tid, param_entity_id=tid)
                    me.dispatch_event("OnListenEndBreak", param_entity_id=tid)

    def _op_stack_red_stance(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        sim = self.rt.sim
        targets = (
            self._resolve_targets(task.get("TargetType"), ctx)
            if task.get("TargetType") is not None
            else [ctx.modifier_owner_id or ctx.caster_id]
        )
        targets = targets or [ctx.modifier_owner_id or ctx.caster_id]
        ratio = self._eval_num(task.get("RedStanceRatio"), ctx, 0.0)
        val = self._eval_num(task.get("RedStanceValue"), ctx, 0.0)
        for tid in targets:
            ent = sim.get_entity(tid)
            if ent is None or float(getattr(ent, "max_toughness", 0.0) or 0.0) <= 0.0:
                continue
            add_rs = max(0.0, float(ent.max_toughness) * ratio + val)
            if add_rs <= 0.0:
                continue
            ent.max_red_stance = float(getattr(ent, "max_red_stance", 0.0) or 0.0) + add_rs
            ent.base_red_stance_count = int(getattr(ent, "base_red_stance_count", 0) or 0) + 1
            ent.red_stance_count = int(getattr(ent, "red_stance_count", 0) or 0) + 1
            if getattr(ent, "red_stance_active", False):
                ent.current_red_stance = float(getattr(ent, "current_red_stance", 0.0) or 0.0) + add_rs
            if ctx.modifier_instance is not None:
                prev_rs = getattr(ctx.modifier_instance, "_stacked_red_stance", (0.0, 0))
                ctx.modifier_instance._stacked_red_stance = (prev_rs[0] + add_rs, prev_rs[1] + 1)

    def _op_stack_weakness(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        from ..stage_factory import normalize_element

        sim = self.rt.sim
        me = self.rt.modifier_engine
        targets = (
            self._resolve_targets(task.get("TargetType"), ctx)
            if task.get("TargetType") is not None
            else [ctx.modifier_owner_id or ctx.caster_id]
        )
        targets = targets or [ctx.modifier_owner_id or ctx.caster_id]
        raw_op = task.get("OPType")
        op_type = "Override" if not raw_op else str(raw_op)
        raw_list = task.get("WeakList") or ()
        norm_list = tuple(normalize_element(w) for w in raw_list if w)
        if ctx.modifier_instance is not None:
            for tid in targets:
                ctx.modifier_instance.stacked_weaknesses.setdefault(tid, []).append((op_type, norm_list))
                me.recompute_entity_weaknesses(tid)
        else:
            runner = _get_stage_runner(sim)
            if runner is not None:
                for tid in targets:
                    if tid in getattr(runner, "_enemy_by_name", ()):
                        runner.execute_stack_weakness(tid, raw_list, op_type=op_type)

    def _op_clear_weakness(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        from ..stage_factory import normalize_element

        sim = self.rt.sim
        me = self.rt.modifier_engine
        targets = (
            self._resolve_targets(task.get("TargetType"), ctx)
            if task.get("TargetType") is not None
            else [ctx.modifier_owner_id or ctx.caster_id]
        )
        targets = targets or [ctx.modifier_owner_id or ctx.caster_id]
        raw_op = str(task.get("OPType") or "")
        clear_op = (
            "ClearProtected"
            if raw_op == "Protected"
            else ("ClearAttach" if raw_op == "Attach" else ("ClearSecret" if raw_op == "Secret" else "Clear"))
        )
        if clear_op == "ClearSecret":
            return
        norm_list = tuple(normalize_element(w) for w in (task.get("WeakList") or ()) if w)
        if ctx.modifier_instance is not None:
            for tid in targets:
                ctx.modifier_instance.stacked_weaknesses.setdefault(tid, []).append((clear_op, norm_list))
                me.recompute_entity_weaknesses(tid)
        else:
            for tid in targets:
                ent = sim.get_entity(tid)
                if ent is None:
                    continue
                if clear_op == "ClearProtected":
                    ent.toughness_locked = False
                else:
                    ent.weaknesses[:] = [w for w in getattr(ent, "weaknesses", []) if w not in norm_list]

    def _op_stack_weak_resistance(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        from ..stage_factory import normalize_element

        sim = self.rt.sim
        me = self.rt.modifier_engine
        targets = (
            self._resolve_targets(task.get("TargetType"), ctx)
            if task.get("TargetType") is not None
            else [ctx.modifier_owner_id or ctx.caster_id]
        )
        targets = targets or [ctx.modifier_owner_id or ctx.caster_id]
        stype = str(task.get("StackType") or "Delta")
        entries = []
        for item in task.get("StackResistanceList") or ():
            if not isinstance(item, Mapping):
                continue
            elem = normalize_element(str(item.get("DamageType") or ""))
            val = self._eval_num(item.get("Value"), ctx, 0.0)
            if elem:
                entries.append((stype, elem, val))
        if not entries:
            return
        if ctx.modifier_instance is not None:
            for tid in targets:
                ctx.modifier_instance.weak_resistance_deltas.setdefault(tid, []).extend(entries)
                me.recompute_entity_damage_res(tid)
        else:
            for tid in targets:
                ent = sim.get_entity(tid)
                if ent is None:
                    continue
                res = dict(getattr(ent, "damage_res", {}) or {})
                for st, elem, val in entries:
                    res[elem] = float(res.get(elem, 0.0)) + val if st == "Delta" else float(val)
                ent.damage_res = res

    def _op_trigger_stance_count_down(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        sim = self.rt.sim
        targets = self._resolve_targets(task.get("TargetType"), ctx)
        director = getattr(sim, "_stage_director", None)
        port = getattr(director, "port", None) if director is not None else None
        for tid in targets:
            if port is not None and hasattr(port, "break_entity_toughness_and_deduct_hp"):
                port.break_entity_toughness_and_deduct_hp(tid, hp_deduct=0.0, break_delay=2500.0)

    def _op_init_single_block(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        sim = self.rt.sim
        val = max(0.0, self._eval_num(task.get("MCNPMDPMCKM"), ctx, 0.0))
        mod = ctx.modifier_instance
        if mod is not None and val > 0.0:
            setattr(mod, "single_block_max", val)
            setattr(mod, "single_block_cur", val)
            mod.dynamic_values[2124040366] = val
            mod.dynamic_values[-276442507] = val
            owner_ent = sim.get_entity(mod.owner_id)
            if owner_ent is not None:
                owner_ent.barrier_guarded = True
                owner_ent.toughness_locked = True
                runner = _get_stage_runner(sim)
                if runner is not None:
                    try:
                        if runner.get_enemy_state(mod.owner_id).phase >= 2:
                            saved_tdr = getattr(owner_ent, "_phase_saved_toughness_dmg_reduction", getattr(owner_ent, "toughness_dmg_reduction", 0.10))
                            setattr(mod, "_saved_toughness_dmg_reduction", saved_tdr)
                            owner_ent.toughness_dmg_reduction = 0.0
                    except KeyError:
                        pass

    def _op_add_stage_ability_by_name(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        rt = self.rt
        ab_name = _str_val(task.get("StageAbilityName"))
        if ab_name:
            owner = "__LEVEL__"
            can_replace = bool(task.get("CanReplace", True))
            eq_key = (owner, ab_name)
            if can_replace or eq_key not in rt.equip_dynamics:
                if can_replace:
                    rt.equip_dynamics[eq_key] = {}
                else:
                    rt.equip_dynamics.setdefault(eq_key, {})
                for dk, dv in (task.get("DynamicValues") or {}).items():
                    val = self._eval_num(dv, ctx, 0.0)
                    kh = dotnet_hash(str(dk))
                    rt.set_ability_dynamic_value(
                        owner,
                        ab_name,
                        kh,
                        val,
                        mirror_entity=(owner != "__LEVEL__"),
                    )
            ab = rt.loader.get_ability(ab_name)
            if ab is not None and ab.get("OnAdd"):
                add_key = (owner, ab_name)
                if can_replace or add_key not in rt._added_abilities:
                    rt._added_abilities.add(add_key)
                    add_ctx = ExecutionContext(
                        runtime=rt,
                        caster_id=owner,
                        ability_name=ab_name,
                        ability_target_ids=(owner,),
                    )
                    self.execute_tasks(ab["OnAdd"], add_ctx)

    def _op_damage_stance(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        rt = self.rt
        sim = rt.sim
        me = rt.modifier_engine
        tgt_spec = task.get("DefenderTargetType") or task.get("TargetType")
        if tgt_spec is not None:
            targets = self._resolve_targets(tgt_spec, ctx) or [
                ctx.param_entity_id or ctx.modifier_owner_id or ctx.caster_id
            ]
        elif ctx.param_entity_id:
            targets = [ctx.param_entity_id]
        else:
            targets = [ctx.modifier_owner_id or ctx.caster_id]
        atk_targets = (
            self._resolve_targets(task.get("AttackerTargetType"), ctx)
            if task.get("AttackerTargetType") is not None
            else []
        )
        atk_id = atk_targets[0] if atk_targets else ctx.caster_id
        atk_ent = sim.get_entity(atk_id) if atk_id else None
        force_stance = bool(task.get("ForceStanceDamage", False) or task.get("IgnoreMuteBreak", False))
        from ..stage_factory import normalize_element

        sdt = task.get("StanceDamageType")
        explicit_elem = ""
        if isinstance(sdt, Mapping):
            if sdt.get("DamageType"):
                explicit_elem = normalize_element(str(sdt.get("DamageType")))
            elif sdt.get("SourceType") == "ReadTargetType" and sdt.get("ReadTargetType") is not None:
                rt_ids = self._resolve_targets(sdt.get("ReadTargetType"), ctx)
                if rt_ids:
                    rt_ent = sim.get_entity(rt_ids[0])
                    if rt_ent is not None and getattr(rt_ent, "element", None):
                        explicit_elem = normalize_element(str(rt_ent.element))
        elif sdt:
            explicit_elem = normalize_element(str(sdt))
        break_table = getattr(rt.loader, "_break_base_by_level", None)
        if break_table is None:
            break_table = {}
            try:
                for row in rt.loader._read_excel("AvatarBreakDamage.json"):
                    lv = int(row.get("Level", 0) or 0)
                    bv = row.get("BreakBaseDamage", {})
                    if lv > 0:
                        break_table[lv] = float(
                            bv.get("Value", 0.0) if isinstance(bv, Mapping) else (bv or 0.0)
                        )
            except Exception:
                break_table = {}
            setattr(rt.loader, "_break_base_by_level", break_table)

        def _calc_stance_break_dmg(ent_obj: Any, eid: str, st_el: str) -> float:
            atk_lvl = int(getattr(atk_ent, "level", None) or getattr(ent_obj, "level", 95) or 95)
            tgt_lvl = int(getattr(ent_obj, "level", 95) or 95)
            base_break = float(break_table.get(atk_lvl, 7494.3716 if atk_lvl >= 95 else 3767.5535))
            elem_mult = (
                2.0
                if st_el in ("Physical", "Fire")
                else (1.5 if st_el == "Wind" else (0.5 if st_el in ("Quantum", "Imaginary") else 1.0))
            )
            tough_mult = 0.5 + (float(getattr(ent_obj, "max_toughness", 0.0)) / 120.0)
            sm = getattr(sim, "status_mgr", None)
            be = float(getattr(atk_ent, "base_break_effect", 0.0) or 0.0) if atk_ent is not None else 0.0
            if sm is not None and atk_id:
                be = sm.calculate_stat(atk_id, be, StatType.BREAK_EFFECT)
            def_shred = sm.calculate_stat(eid, 0.0, StatType.DEF_SHRED) if sm else 0.0
            def_ignore = (
                sm.calculate_stat(atk_id, 0.0, StatType.DEF_SHRED)
                if (sm is not None and atk_id and atk_id != eid)
                else 0.0
            )
            def_mult = (atk_lvl + 20.0) / (
                (tgt_lvl + 20.0) * max(0.0, 1.0 - def_shred - def_ignore) + (atk_lvl + 20.0)
            )
            base_res = float((getattr(ent_obj, "damage_res", {}) or {}).get(st_el, 0.0))
            tgt_res_mod = 0.0
            red_mult = 1.0 - max(0.0, min(1.0, float(getattr(ent_obj, "damage_reduction", 0.0))))
            for m_def in me.get_modifiers(eid):
                m_red = float(m_def.properties.get("AllDamageReduce", 0.0))
                if m_red > 0.0:
                    red_mult *= max(0.0, 1.0 - m_red)
                tgt_res_mod += float(m_def.properties.get("AllDamageTypeResistance", 0.0))
            res_mult = max(0.0, 1.0 - (base_res + tgt_res_mod))
            vuln = sm.calculate_stat(eid, 0.0, StatType.VULNERABILITY) if sm else 0.0
            vuln_mult = 1.0 + vuln
            tough_red = max(0.0, 1.0 - float(getattr(ent_obj, "toughness_dmg_reduction", 0.10)))
            return (
                base_break
                * elem_mult
                * tough_mult
                * (1.0 + be)
                * def_mult
                * res_mult
                * vuln_mult
                * tough_red
                * red_mult
            )

        sval = self._eval_num(task.get("StanceValue"), ctx, 0.0)
        ignore_attacker_add_ratio = bool(task.get("IgnoreAttackerAddRatio", False))
        if sval > 0.0 and atk_id and atk_ent is not None and not ignore_attacker_add_ratio:
            sval *= max(0.0, 1.0 + float(sim.port.stat(atk_id, StatType.BREAK_EFFICIENCY)))
        if sval > 0.0:
            diag_cb = getattr(sim, "timeline_diag_cb", None)
            for tid in targets:
                ent = sim.get_entity(tid)
                rem_s = float(sval)
                if callable(diag_cb) and ent is not None:
                    diag_cb(
                        "STANCE",
                        f"atk={atk_id} -> {ent.name} val={rem_s:.2f} cur={getattr(ent, 'current_toughness', 0.0):.2f} "
                        f"red={getattr(ent, 'current_red_stance', 0.0):.2f} brk={getattr(ent, 'is_broken', False)} ab={ctx.ability_name}",
                    )
                is_red_active_pre = bool(
                    ent is not None
                    and getattr(ent, "is_broken", False)
                    and getattr(ent, "red_stance_active", False)
                    and float(getattr(ent, "current_red_stance", 0.0) or 0.0) > 0.0
                )
                if (
                    ent is not None
                    and atk_ent is not None
                    and (force_stance or not getattr(ent, "toughness_locked", False))
                    and int(getattr(ent, "current_stance_count", 1) or 1) <= 1
                ):
                    from ...effects import ReduceToughnessEffect

                    st_el = explicit_elem or (str(getattr(atk_ent, "element", "Fire")) if atk_ent is not None else "Fire")
                    prev_locked = bool(getattr(ent, "toughness_locked", False))
                    if force_stance and prev_locked:
                        ent.toughness_locked = False
                    try:
                        sim.resolver.enqueue(
                            ReduceToughnessEffect(
                                attacker=atk_ent,
                                target=ent,
                                amount=rem_s,
                                element=st_el,
                                ignore_weakness=True,
                            )
                        )
                        sim.resolver.resolve_all()
                    finally:
                        if force_stance and prev_locked:
                            ent.toughness_locked = prev_locked
                    continue
                if (
                    ent is not None
                    and (force_stance or not getattr(ent, "toughness_locked", False))
                    and (
                        is_red_active_pre
                        or (not getattr(ent, "is_broken", False) and float(getattr(ent, "current_toughness", 0.0)) > 0.0)
                    )
                ):
                    planned_bar = float(ent.current_red_stance) if is_red_active_pre else float(ent.current_toughness)
                    me.dispatch_event(
                        "OnBeforeBeingStanceDamage",
                        owner_id=ent.name,
                        param_entity_id=atk_id,
                        change_value=min(planned_bar, rem_s),
                        change_value2=rem_s,
                    )
                if (
                    ent is not None
                    and is_red_active_pre
                    and (force_stance or not getattr(ent, "toughness_locked", False))
                ):
                    cur_rs = float(ent.current_red_stance)
                    if rem_s < cur_rs:
                        ent.current_red_stance = cur_rs - rem_s
                        rem_s = 0.0
                    else:
                        ent.current_red_stance = 0.0
                        rem_s = max(0.0, rem_s - cur_rs)
                        ent.red_stance_count = max(0, int(getattr(ent, "red_stance_count", 0) or 0) - 1)
                        ent.red_stance_active = False
                        st_el = explicit_elem or (str(getattr(atk_ent, "element", "Fire")) if atk_ent is not None else "Fire")
                        brk_dmg = _calc_stance_break_dmg(ent, ent.name, st_el)
                        ent.current_hp = max(0.0, float(ent.current_hp) - brk_dmg)
                        emit_sim_event(
                            sim,
                            WeaknessBreakEvent(
                                av=round(float(getattr(sim, "current_av", 0.0)), 2),
                                cycle=int(getattr(sim, "current_cycle", 0)),
                                breaker_name=atk_id or ent.name,
                                target_name=ent.name,
                                element=st_el,
                                break_damage=brk_dmg,
                                action_delay_pct=0.25,
                                entangle_applied=False,
                                is_red_stance=True,
                            ),
                        )
                        me.dispatch_event("OnTriggerBreak", owner_id=atk_id, param_entity_id=ent.name)
                while (
                    rem_s > 0.0
                    and ent is not None
                    and getattr(ent, "current_toughness", 0.0) > 0.0
                    and not getattr(ent, "is_broken", False)
                    and (force_stance or not getattr(ent, "toughness_locked", False))
                ):
                    cur_t = float(ent.current_toughness)
                    if rem_s < cur_t:
                        ent.current_toughness = cur_t - rem_s
                        rem_s = 0.0
                        break
                    rem_s -= cur_t
                    ent.current_toughness = 0.0
                    st_elem = explicit_elem or str(getattr(ent, "stance_type", None) or "Imaginary")
                    cur_sc = int(getattr(ent, "current_stance_count", 1) or 1)
                    if cur_sc > 1:
                        ent.current_stance_count = cur_sc - 1
                        if task.get("TriggerCountDown", False):
                            cd_dmg = _calc_stance_break_dmg(ent, tid, st_elem)
                            kit = getattr(ent, "kit", None)
                            actual_loss = (
                                kit.intercept_incoming_damage(tid, cd_dmg)
                                if kit is not None and hasattr(kit, "intercept_incoming_damage")
                                else cd_dmg
                            )
                            if actual_loss > 0.0 and kit is not None and hasattr(kit, "intercept_hp_loss"):
                                actual_loss = kit.intercept_hp_loss(tid, actual_loss)
                            ent.current_hp = max(0.0, float(ent.current_hp) - actual_loss)
                        ent.current_toughness = float(ent.max_toughness)
                    else:
                        brk_dmg = _calc_stance_break_dmg(ent, tid, st_elem)
                        ent.current_stance_count = 0
                        ent.is_broken = True
                        from ...effects import sync_hp_shared_subtargets

                        shared_map = getattr(rt, "hp_shared_groups", None)
                        main_id = shared_map.get(tid) if shared_map else None
                        main_ent = sim.get_entity(main_id) if main_id else None
                        if main_ent is not None and main_ent is not ent and float(getattr(main_ent, "current_hp", 0.0)) > 0.0:
                            m_kit = getattr(main_ent, "kit", None)
                            actual_loss = (
                                m_kit.intercept_incoming_damage(main_id, brk_dmg)
                                if m_kit is not None and hasattr(m_kit, "intercept_incoming_damage")
                                else brk_dmg
                            )
                            if actual_loss > 0.0 and m_kit is not None and hasattr(m_kit, "intercept_hp_loss"):
                                actual_loss = m_kit.intercept_hp_loss(main_id, actual_loss)
                            main_ent.current_hp = max(0.0, float(main_ent.current_hp) - actual_loss)
                            sync_hp_shared_subtargets(sim, main_ent)
                        else:
                            kit = getattr(ent, "kit", None)
                            actual_loss = (
                                kit.intercept_incoming_damage(tid, brk_dmg)
                                if kit is not None and hasattr(kit, "intercept_incoming_damage")
                                else brk_dmg
                            )
                            if actual_loss > 0.0 and kit is not None and hasattr(kit, "intercept_hp_loss"):
                                actual_loss = kit.intercept_hp_loss(tid, actual_loss)
                            ent.current_hp = max(0.0, float(ent.current_hp) - actual_loss)
                            sync_hp_shared_subtargets(sim, ent)
                        ent.delay_action(0.25)
                        sm_be = getattr(sim, "status_mgr", None)
                        atk_be = float(getattr(atk_ent, "base_break_effect", 0.0) or 0.0) if atk_ent is not None else 0.0
                        if sm_be is not None and atk_id:
                            atk_be = sm_be.calculate_stat(atk_id, atk_be, StatType.BREAK_EFFECT)
                        entangle_applied = True
                        if st_elem == "Quantum":
                            ctrl_immune = False
                            if me.has_behavior_flag(tid, "Endurance") or me.has_behavior_flag(tid, "EnduranceLogicOnly"):
                                ctrl_immune = True
                            if not ctrl_immune:
                                debuff_res = getattr(ent, "debuff_resist", None)
                                if isinstance(debuff_res, dict) and float(debuff_res.get("STAT_CTRL", 0.0)) >= 1.0 - 1e-6:
                                    ctrl_immune = True
                            if ctrl_immune:
                                entangle_applied = False
                            else:
                                debuff_prov = getattr(sim, "debuff_hit_provider", None)
                                if callable(debuff_prov):
                                    entangle_applied = bool(
                                        debuff_prov(
                                            atk_ent,
                                            ent,
                                            "Quantum_Entanglement",
                                            round(float(getattr(sim, "current_av", 0.0)), 2),
                                        )
                                    )
                        emit_sim_event(
                            sim,
                            WeaknessBreakEvent(
                                av=round(float(getattr(sim, "current_av", 0.0)), 2),
                                cycle=int(getattr(sim, "current_cycle", 0)),
                                breaker_name=atk_id,
                                target_name=tid,
                                element=st_elem,
                                break_damage=brk_dmg,
                                action_delay_pct=0.25,
                                entangle_applied=entangle_applied,
                            ),
                        )
                        break

    def _op_destroy_battle_character(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        rt = self.rt
        sim = rt.sim
        me = rt.modifier_engine
        uniq = str(task.get("CharacterUniqueName") or "")
        if uniq:
            targets = list(rt.named_targets.get(uniq, ()))
            if not targets and sim.get_entity(uniq) is not None:
                targets = [uniq]
        elif "TargetType" in task:
            targets = self._resolve_targets(task.get("TargetType"), ctx)
        else:
            targets = []
        for tid in targets:
            ent = sim.get_entity(tid)
            if ent is not None:
                ent.current_hp = 0.0
                me.destroy_all_for_entity(tid)
                if hasattr(sim, "_ready_queue") and tid in sim._ready_queue:
                    sim._ready_queue = [x for x in sim._ready_queue if x != tid]
                if hasattr(sim, "remove_entity"):
                    sim.remove_entity(tid)
                elif (
                    (getattr(ent, "is_battle_event", False) or getattr(ent, "is_countdown", False))
                    and getattr(sim, "_current_turn_entity", None) is not ent
                    and ent in getattr(sim, "entities", ())
                ):
                    sim.entities.remove(ent)
            for k, v in list(rt.named_targets.items()):
                if tid in v:
                    new_v = [x for x in v if x != tid]
                    if new_v:
                        rt.named_targets[k] = new_v
                    else:
                        rt.named_targets.pop(k, None)
        if uniq:
            rt.named_targets.pop(uniq, None)

    def _op_lock_target_hp(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        sim = self.rt.sim
        targets = self._resolve_targets(task.get("TargetType"), ctx) or [ctx.modifier_owner_id or ctx.caster_id]
        lock_key = str(task.get("LockKey") or "default")
        thresh = self._eval_num(task.get("Threshold"), ctx, 1.0)
        for tid in targets:
            ent = sim.get_entity(tid)
            if ent is not None:
                locks = getattr(ent, "_locked_hp_thresholds", None)
                if locks is None:
                    locks = {}
                    setattr(ent, "_locked_hp_thresholds", locks)
                locks[lock_key] = max(1.0, float(thresh))

    def _op_unlock_target_hp(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        sim = self.rt.sim
        targets = self._resolve_targets(task.get("TargetType"), ctx) or [ctx.modifier_owner_id or ctx.caster_id]
        lock_key = str(task.get("LockKey") or "default")
        for tid in targets:
            ent = sim.get_entity(tid)
            if ent is not None:
                locks = getattr(ent, "_locked_hp_thresholds", None)
                if isinstance(locks, dict):
                    locks.pop(lock_key, None)

    def _op_disable_locked_hp(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        sim = self.rt.sim
        if str(task.get("MEPFOEEGBEA", "")) == "Disable":
            targets = self._resolve_targets(task.get("HILNFHCPEAD"), ctx) or [ctx.modifier_owner_id or ctx.caster_id]
            for tid in targets:
                ent = sim.get_entity(tid)
                if ent is not None:
                    locks = getattr(ent, "_locked_hp_thresholds", None)
                    if isinstance(locks, dict):
                        locks.clear()

    def _op_set_die_immediately(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        rt = self.rt
        sim = rt.sim
        targets = self._resolve_targets(task.get("TargetType"), ctx) or [ctx.modifier_owner_id or ctx.caster_id]
        active_dr = getattr(rt, "_active_deathrattle_entities", ())
        force_dead = bool(task.get("MakeDyingEntityDeadImmediately", False))
        for tid in targets:
            ent = sim.get_entity(tid)
            if ent is not None and getattr(ent, "_in_deathrattle_limbo", False):
                if not force_dead and (tid in active_dr or int(getattr(ent, "_pending_deathrattle_actions", 0) or 0) > 0):
                    setattr(ent, "_die_immediately_after_deathrattle", True)
                else:
                    rt.lifecycle._finalize_limbo_entity(ent, immediate_listen_die=force_dead)

    def _op_owner_entity_add_ability(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        rt = self.rt
        ab_name = _str_val(task.get("AbilityName"))
        if ab_name:
            targets = (
                self._resolve_targets(task.get("TargetType"), ctx)
                if "TargetType" in task
                else [ctx.modifier_owner_id or ctx.caster_id]
            )
            init_dyn: Dict[int, float] = {}
            for dk, dv in (task.get("DynamicValues") or {}).items():
                init_dyn[dotnet_hash(str(dk))] = self._eval_num(dv, ctx, 0.0)
            rt.loader.ensure_ability_index()
            ab_doc = rt.loader.get_ability(ab_name)
            for tid in targets:
                for kh, val in init_dyn.items():
                    rt.set_ability_dynamic_value(
                        tid,
                        ab_name,
                        kh,
                        val,
                        mirror_entity=(tid != "__LEVEL__"),
                    )
                if ab_doc:
                    sub_ctx = ctx.clone(
                        caster_id=tid,
                        ability_name=ab_name,
                        ability_target_ids=(tid,),
                        modifier_owner_id=tid,
                        local_dynamics=dict(init_dyn),
                    )
                    on_add = ab_doc.get("OnAdd")
                    if on_add:
                        self.execute_tasks(on_add, sub_ctx)

    def _op_infinite_wave_add_max_count(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        sim = self.rt.sim
        delta = int(round(self._eval_num(task.get("AddDelta"), ctx, 0.0)))
        runner = _get_stage_runner(sim)
        if runner is not None:
            runner.state.infinite_wave_max_count = max(
                0, runner.state.infinite_wave_max_count + delta
            )

    def _op_record_entity_formation_index(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        sim = self.rt.sim
        targets = self._resolve_targets(task.get("TargetType"), ctx)
        runner = _get_stage_runner(sim)
        if runner is not None:
            for tid in targets:
                runner.record_formation_slot(tid)

    def _op_infinite_wave_next_monster_id(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        rt = self.rt
        sim = rt.sim
        runner = _get_stage_runner(sim)
        if runner is not None:
            wave_bp = runner.built_stage.waves[runner.state.wave_index]
            cur = runner.state.infinite_wave_cursor
            limit = min(len(wave_bp.enemies), runner.state.infinite_wave_max_count)
            next_mid = float(wave_bp.enemies[cur].monster_id) if cur < limit else 0.0
            next_eg = float(wave_bp.enemies[cur].elite_group) if cur < limit else 0.0
            slot = (
                float(runner.state.recorded_formation_slots.pop())
                if runner.state.recorded_formation_slots
                else -1.0
            )
            for key_field, val in (
                ("MonsterIDKey", next_mid),
                ("EliteGroupKey", next_eg),
                ("MonsterSlotKey", slot),
            ):
                kname = _str_val(task.get(key_field))
                if kname:
                    kh = dotnet_hash(kname)
                    ctx.local_dynamics[kh] = val
                    rt.set_dynamic_value(ctx.caster_id, kh, val, ability_name=ctx.ability_name)

    def _op_clear_record_entity_formation(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        sim = self.rt.sim
        runner = _get_stage_runner(sim)
        if runner is not None:
            runner.clear_recorded_formation_slots()

    def _op_set_level_challenge_turn_limit(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        sim = self.rt.sim
        val = self._eval_num(task.get("LimitCount"), ctx, 0.0)
        runner = _get_stage_runner(sim)
        if runner is not None:
            runner.state.challenge_turn_limit = max(0, int(round(val)))

    def _op_level_challenge_turn_acc(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        sim = self.rt.sim
        runner = _get_stage_runner(sim)
        if runner is not None:
            runner.state.challenge_turns_elapsed += 1

    def _op_enable_negative_hp(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        sim = self.rt.sim
        targets = (
            self._resolve_targets(task.get("TargetType"), ctx)
            if task.get("TargetType") is not None
            else [ctx.modifier_owner_id or ctx.caster_id]
        )
        for tid in targets:
            ent = sim.get_entity(tid)
            if ent is not None:
                setattr(ent, "_negative_hp_enabled", True)
                if ctx.modifier_instance is not None:
                    setattr(ctx.modifier_instance, "_enabled_negative_hp", True)

    def _op_abort_insert_ability(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        sim = self.rt.sim
        ab_name = _str_val(task.get("AbilityName"))
        tgt_spec = task.get("TargetFilter") or task.get("TargetType")
        targets = self._resolve_targets(tgt_spec, ctx) if tgt_spec is not None else None
        sched = getattr(sim, "scheduler", None)
        if ab_name and sched is not None and hasattr(sched, "abort_pending_actions"):
            sched.abort_pending_actions(targets, ab_name)

    def _op_show_battle_card_buff_selection(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        """执行 RPG.GameCore.ShowBattleCardBuffSelection（解析候选组并按抉择应用光暗 MazeBuff 与 OnSelect）。"""
        groups = task.get("SelectItemGroups") or ()
        if not groups:
            return
        rt = self.rt
        sim = rt.sim

        candidates: List[Dict[str, Any]] = []
        for idx, grp in enumerate(groups):
            if not isinstance(grp, Mapping):
                continue
            l_sel = grp.get("LightSelection") or {}
            d_sel = grp.get("DarkSelection") or {}
            l_id = int(round(self._eval_num(l_sel.get("MazeBuffID"), ctx, 0.0)))
            d_id = int(round(self._eval_num(d_sel.get("MazeBuffID"), ctx, 0.0)))
            wt = self._eval_num(grp.get("AutoSelectWeight"), ctx, 0.0)
            candidates.append({
                "index": idx,
                "light_buff_id": l_id,
                "dark_buff_id": d_id,
                "weight": wt,
                "group": grp,
            })
        if not candidates:
            return

        chosen_idx = 0
        src = "default"
        prov = getattr(sim, "card_buff_selection_provider", None)
        picked = prov(ctx.caster_id, candidates, ctx) if callable(prov) else None
        if picked is not None and 0 <= int(picked) < len(groups):
            chosen_idx = int(picked)
            src = "oracle"
        else:
            best_c = max(candidates, key=lambda c: c["weight"])
            chosen_idx = best_c["index"]
            src = "weight"

        diag_cb = getattr(sim, "timeline_diag_cb", None)
        if callable(diag_cb):
            opts_desc = ", ".join(f"[{c['index']}]:L={c['light_buff_id']}/D={c['dark_buff_id']}(w={c['weight']})" for c in candidates)
            diag_cb("CARD_BUFF", f"{ctx.caster_id} pick={chosen_idx} src={src} opts=[{opts_desc}]")

        chosen_group = groups[chosen_idx]
        if not isinstance(chosen_group, Mapping):
            return

        runner = _get_stage_runner(sim)
        stage_loader = getattr(getattr(runner, "factory", None), "stage_loader", None)
        if stage_loader is None:
            stage_loader = getattr(rt, "_cached_stage_loader", None)
            if stage_loader is None:
                from ..stage_data_loader import StageDataLoader
                stage_loader = StageDataLoader(load_textmap=False)
                setattr(rt, "_cached_stage_loader", stage_loader)

        maze_buff_param_hashes = (462955996, 59671469, 1625755410, 866240523, -1862642832)

        def _apply_selection(sel: Any) -> None:
            if not isinstance(sel, Mapping):
                return
            mb_id = int(round(self._eval_num(sel.get("MazeBuffID"), ctx, 0.0)))
            if mb_id <= 0:
                return
            affixes = stage_loader.resolve_maze_buff_abilities((mb_id,))
            if not affixes:
                return
            targets = self._resolve_targets(sel.get("UseTarget"), ctx) if sel.get("UseTarget") else []
            if not targets:
                targets = [ctx.caster_id or "__LEVEL__"]
            rt.loader.ensure_ability_index()
            for tid in targets:
                for ab_name, params in affixes:
                    ab = rt.loader.get_ability(ab_name)
                    if not ab:
                        continue
                    init_dyn: Dict[int, float] = {}
                    for pidx, val in enumerate(params):
                        if pidx < len(maze_buff_param_hashes):
                            h = maze_buff_param_hashes[pidx]
                            init_dyn[h] = float(val)
                            rt.set_ability_dynamic_value(
                                tid,
                                ab_name,
                                h,
                                float(val),
                                mirror_entity=(tid != "__LEVEL__"),
                            )
                    before_uids = {m.uid for m in rt.modifier_engine.get_modifiers(tid)}
                    on_add = ab.get("OnAdd") or ()
                    if on_add:
                        from ..target_alias import ExecutionContext
                        a_ctx = ExecutionContext(
                            runtime=rt,
                            caster_id=tid,
                            ability_name=ab_name,
                            ability_target_ids=(tid,),
                            modifier_owner_id=tid,
                            local_dynamics=dict(init_dyn),
                        )
                        prev_mb_add = getattr(rt, "_in_maze_buff_on_add", False)
                        rt._in_maze_buff_on_add = True
                        try:
                            self.execute_tasks(on_add, a_ctx)
                        finally:
                            rt._in_maze_buff_on_add = prev_mb_add
                    for mod in rt.modifier_engine.get_modifiers(tid):
                        if mod.ability_name == ab_name and mod.uid not in before_uids:
                            for pidx, val in enumerate(params):
                                if pidx < len(maze_buff_param_hashes):
                                    mod.dynamic_values[maze_buff_param_hashes[pidx]] = float(val)

        _apply_selection(chosen_group.get("LightSelection"))
        for idx, grp in enumerate(groups):
            if idx != chosen_idx and isinstance(grp, Mapping):
                _apply_selection(grp.get("DarkSelection"))
        on_select = chosen_group.get("OnSelect") or ()
        if on_select:
            self.execute_tasks(on_select, ctx)

    def _op_set_stance_count(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        sim = self.rt.sim
        targets = (
            self._resolve_targets(task.get("TargetType"), ctx)
            if task.get("TargetType") is not None
            else [ctx.modifier_owner_id or ctx.caster_id]
        )
        targets = targets or [ctx.modifier_owner_id or ctx.caster_id]
        cnt_spec = (
            task.get("StanceCount")
            if "StanceCount" in task
            else (task.get("Count") if "Count" in task else task.get("Value"))
        )
        explicit_cnt = (
            max(0, int(round(self._eval_num(cnt_spec, ctx, 1.0))))
            if cnt_spec is not None
            else None
        )
        for tid in targets:
            ent = sim.get_entity(tid) if tid and tid != "__LEVEL__" else None
            if ent is None:
                continue
            if explicit_cnt is not None:
                ent.current_stance_count = explicit_cnt
                if explicit_cnt > 0:
                    ent.max_stance_count = max(int(getattr(ent, "max_stance_count", 1) or 1), explicit_cnt)
            else:
                ent.current_stance_count = max(1, int(getattr(ent, "max_stance_count", 1) or 1))

    def _op_trigger_break(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        from ...effects import ReduceToughnessEffect
        from ..stage_factory import normalize_element

        sim = self.rt.sim
        targets = (
            self._resolve_targets(task.get("TargetType"), ctx)
            if task.get("TargetType") is not None
            else [ctx.param_entity_id or ctx.modifier_owner_id or ctx.caster_id]
        )
        if not targets:
            return
        atk_targets = (
            self._resolve_targets(task.get("AttackerTargetType"), ctx)
            if task.get("AttackerTargetType") is not None
            else []
        )
        atk_id = atk_targets[0] if atk_targets else ctx.caster_id
        atk_ent = sim.get_entity(atk_id) if (atk_id and atk_id != "__LEVEL__") else None
        if atk_ent is None:
            atk_ent = next(
                (
                    e
                    for e in sim.entities
                    if not getattr(e, "is_enemy", False)
                    and not getattr(e, "is_countdown", False)
                    and not getattr(e, "is_battle_event", False)
                    and float(getattr(e, "current_hp", 0.0)) > 0.0
                ),
                None,
            )
        explicit_elem = ""
        dt_spec = task.get("DamageType")
        if isinstance(dt_spec, Mapping) and dt_spec.get("DamageType"):
            explicit_elem = normalize_element(str(dt_spec.get("DamageType")))
        elif dt_spec:
            explicit_elem = normalize_element(str(dt_spec))
        ignore_mute = bool(task.get("IgnoreMuteBreak", False) or task.get("ForceBreak", False))
        for tid in targets:
            ent = sim.get_entity(tid) if tid and tid != "__LEVEL__" else None
            if ent is None:
                continue
            if float(getattr(ent, "current_hp", 0.0)) <= 0.0 and not getattr(ent, "is_infinite_hp", False):
                continue
            if getattr(ent, "is_broken", False) or float(getattr(ent, "current_toughness", 0.0)) <= 0.0:
                continue
            prev_locked = bool(getattr(ent, "toughness_locked", False))
            if prev_locked and not ignore_mute:
                continue
            elem = (
                explicit_elem
                or (str(getattr(atk_ent, "element", "") or "") if atk_ent is not None else "")
                or (str(ent.weaknesses[0]) if getattr(ent, "weaknesses", None) else "")
                or "Physical"
            )
            eff_atk = atk_ent or ent
            if ignore_mute and prev_locked:
                ent.toughness_locked = False
            try:
                ent_cur_t = float(ent.current_toughness)
                ent_sc = max(1, int(getattr(ent, "current_stance_count", 1) or 1))
                break_amt = (
                    ent_cur_t
                    if ent_sc <= 1
                    else ent_cur_t + float(getattr(ent, "max_toughness", 0.0)) * (ent_sc - 1)
                )
                sim.resolver.enqueue(
                    ReduceToughnessEffect(
                        attacker=eff_atk,
                        target=ent,
                        amount=break_amt,
                        element=elem,
                        ignore_weakness=True,
                    )
                )
                sim.resolver.resolve_all()
            finally:
                if ignore_mute and prev_locked:
                    ent.toughness_locked = prev_locked

    def _op_add_weakness(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        from ..stage_factory import normalize_element

        sim = self.rt.sim
        me = self.rt.modifier_engine
        targets = (
            self._resolve_targets(task.get("TargetType"), ctx)
            if task.get("TargetType") is not None
            else [ctx.modifier_owner_id or ctx.caster_id]
        )
        targets = targets or [ctx.modifier_owner_id or ctx.caster_id]
        elem = normalize_element(str(task.get("DamageType") or ""))
        if not elem:
            return
        has_res_delta = "ResistanceDeltaValue" in task
        res_delta = self._eval_num(task.get("ResistanceDeltaValue"), ctx, 0.0) if has_res_delta else 0.0
        if ctx.modifier_instance is not None:
            for tid in targets:
                if not tid or tid == "__LEVEL__":
                    continue
                ctx.modifier_instance.stacked_weaknesses.setdefault(tid, []).append(("Add", (elem,)))
                me.recompute_entity_weaknesses(tid)
                if has_res_delta and abs(res_delta) > 1e-12:
                    ctx.modifier_instance.weak_resistance_deltas.setdefault(tid, []).append(("Delta", elem, res_delta))
                    me.recompute_entity_damage_res(tid)
        else:
            for tid in targets:
                ent = sim.get_entity(tid) if tid and tid != "__LEVEL__" else None
                if ent is None:
                    continue
                if elem not in getattr(ent, "weaknesses", []):
                    ent.weaknesses.append(elem)
                if hasattr(ent, "_base_weaknesses") and elem not in ent._base_weaknesses:
                    ent._base_weaknesses.append(elem)
                if has_res_delta and abs(res_delta) > 1e-12:
                    dres = dict(getattr(ent, "damage_res", {}) or {})
                    dres[elem] = float(dres.get(elem, 0.0)) + res_delta
                    ent.damage_res = dres
                    if hasattr(ent, "_base_damage_res"):
                        ent._base_damage_res[elem] = float(ent._base_damage_res.get(elem, 0.0)) + res_delta

    def _op_add_weak_by_team_attack_type(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        from ..stage_factory import normalize_element

        sim = self.rt.sim
        me = self.rt.modifier_engine
        targets = (
            self._resolve_targets(task.get("TargetType"), ctx)
            if task.get("TargetType") is not None
            else [ctx.modifier_owner_id or ctx.caster_id]
        )
        targets = targets or [ctx.modifier_owner_id or ctx.caster_id]
        has_res_delta = "ResistanceDeltaValue" in task
        res_delta = self._eval_num(task.get("ResistanceDeltaValue"), ctx, 0.0) if has_res_delta else 0.0
        max_count = max(1, int(round(self._eval_num(task.get("AddWeakCountMax"), ctx, 1.0))))
        ret_keys = [str(k) for k in (task.get("ReturnWeakType") or ()) if k]
        prefer_raw = task.get("PreferWeak")
        prefer_elem = normalize_element(
            str(prefer_raw.get("DamageType") if isinstance(prefer_raw, Mapping) else (prefer_raw or ""))
        )

        avatars = [
            e
            for e in sim.entities
            if not getattr(e, "is_enemy", False)
            and not getattr(e, "is_countdown", False)
            and not getattr(e, "is_battle_event", False)
            and not getattr(e, "is_memosprite", False)
        ]
        alive_avatars = [e for e in avatars if float(getattr(e, "current_hp", 0.0) or 0.0) > 0.0]
        team_elems: List[str] = []
        for av in (alive_avatars or avatars):
            el = normalize_element(str(getattr(av, "element", "") or ""))
            if el in _WEAK_ELEMENT_BITMASK and el not in team_elems:
                team_elems.append(el)

        caster_id = ctx.caster_id or (ctx.modifier_instance.caster_id if ctx.modifier_instance is not None else "")
        for tid in targets:
            if not tid or tid == "__LEVEL__":
                continue
            ent = sim.get_entity(tid)
            if ent is None:
                continue
            if ctx.modifier_instance is not None:
                had_prev = (
                    tid in ctx.modifier_instance.stacked_weaknesses
                    or tid in ctx.modifier_instance.weak_resistance_deltas
                )
                if had_prev:
                    ctx.modifier_instance.stacked_weaknesses.pop(tid, None)
                    ctx.modifier_instance.weak_resistance_deltas.pop(tid, None)
                    me.recompute_entity_weaknesses(tid)
                    me.recompute_entity_damage_res(tid)
            cur_weak = {normalize_element(str(w)) for w in getattr(ent, "weaknesses", ()) if w}
            missing = [el for el in team_elems if el not in cur_weak]
            if prefer_elem and prefer_elem in missing:
                missing = [prefer_elem] + [el for el in missing if el != prefer_elem]
            chosen = missing[:max_count]
            if caster_id and ret_keys:
                for idx, rk in enumerate(ret_keys):
                    val = float(_WEAK_ELEMENT_BITMASK[chosen[idx]]) if idx < len(chosen) else 0.0
                    self.rt.set_dynamic_value(caster_id, dotnet_hash(rk), val)
            if not chosen:
                self.execute_tasks(task.get("OnNoNewWeak", []), ctx)
                continue
            if ctx.modifier_instance is not None:
                for el in chosen:
                    ctx.modifier_instance.stacked_weaknesses.setdefault(tid, []).append(("Attach", (el,)))
                    if has_res_delta and abs(res_delta) > 1e-12:
                        ctx.modifier_instance.weak_resistance_deltas.setdefault(tid, []).append(
                            ("Delta", el, res_delta)
                        )
                me.recompute_entity_weaknesses(tid)
                if has_res_delta:
                    me.recompute_entity_damage_res(tid)
            else:
                for el in chosen:
                    if el not in getattr(ent, "weaknesses", []):
                        ent.weaknesses.append(el)
                    if hasattr(ent, "_base_weaknesses") and el not in ent._base_weaknesses:
                        ent._base_weaknesses.append(el)
                    if has_res_delta and abs(res_delta) > 1e-12:
                        dres = dict(getattr(ent, "damage_res", {}) or {})
                        dres[el] = float(dres.get(el, 0.0)) + res_delta
                        ent.damage_res = dres
                        if hasattr(ent, "_base_damage_res"):
                            ent._base_damage_res[el] = float(ent._base_damage_res.get(el, 0.0)) + res_delta

    def _op_remove_stage_ability_by_name(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        rt = self.rt
        sim = rt.sim
        me = rt.modifier_engine
        ab_name = _str_val(task.get("StageAbilityName") or task.get("AbilityName"))
        if not ab_name:
            return
        owner = "__LEVEL__"
        rt._added_abilities.discard((owner, ab_name))
        rt.equip_dynamics.pop((owner, ab_name), None)
        for mod in list(me.get_modifiers(owner)):
            if not mod._destroyed and mod.ability_name == ab_name:
                me.destroy_modifier(mod, reason="EXPLICIT")
        runner = _get_stage_runner(sim)
        if runner is not None and ab_name in getattr(runner.state, "stage_abilities", ()):
            runner.state.stage_abilities = [a for a in runner.state.stage_abilities if a != ab_name]

    def _op_trigger_custom_string(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        cs = _str_val(task.get("CustomString"))
        if not cs:
            return
        triggered = getattr(self.rt, "triggered_custom_strings", None)
        if triggered is None:
            triggered = []
            setattr(self.rt, "triggered_custom_strings", triggered)
        triggered.append(cs)
        runner = _get_stage_runner(self.rt.sim)
        if runner is not None:
            runner.emit_custom_event(cs)

    def _op_construct_body_part(self, task: Mapping[str, Any], ctx: ExecutionContext) -> None:
        rt = self.rt
        sim = rt.sim
        owner_id = ctx.modifier_owner_id or ctx.caster_id
        if not owner_id or owner_id == "__LEVEL__":
            return
        monster_id = int(round(self._eval_num(task.get("MonsterID"), ctx, 0.0)))
        existing_parts = rt.body_parts_by_owner.get(owner_id, {})
        if task.get("IdentifyType") is not None:
            raw_id = task["IdentifyType"]
            part_id = int(round(self._eval_num(raw_id, ctx, 1.0))) if isinstance(raw_id, Mapping) else int(raw_id)
        else:
            part_id = 1
            while part_id in existing_parts:
                part_id += 1
        part_name = str(task.get("PartName") or f"Part{part_id}")
        loc_off = int(task["TeamLocationOffset"]) if task.get("TeamLocationOffset") is not None else None
        linked_hit = bool(task.get("LinkedHitByPart", False))

        ent = None
        director = getattr(sim, "_stage_director", None)
        if director is not None and hasattr(director, "construct_body_part") and monster_id > 0:
            ent = director.construct_body_part(
                owner_id,
                monster_id=monster_id,
                part_id=part_id,
                part_name=part_name,
                team_location_offset=loc_off,
                linked_hit_by_part=linked_hit,
            )
        else:
            owner_ent = sim.get_entity(owner_id)
            base_name = f"{owner_id}_{part_name}"
            part_ent_name = base_name
            seq = 2
            while sim.get_entity(part_ent_name) is not None:
                part_ent_name = f"{base_name}_{seq}"
                seq += 1
            if monster_id > 0:
                try:
                    from ..stage_data_loader import StageDataLoader
                    from ..stage_factory import EnemyEntityBlueprint

                    sdl = StageDataLoader(rt.loader.data_root)
                    lvl = int(getattr(owner_ent, "level", 80) or 80) if owner_ent is not None else 80
                    m_spec = sdl.compile_monster(monster_id, level=lvl)
                    bp = EnemyEntityBlueprint.from_compiled_monster(m_spec)
                    part_ent_name = bp.name
                    seq = 2
                    while sim.get_entity(part_ent_name) is not None:
                        part_ent_name = f"{bp.name}_{seq}"
                        seq += 1
                    ent = bp.to_entity(name=part_ent_name)
                except Exception:
                    ent = None
            if ent is None:
                from ...entity import Entity

                mhp = float(getattr(owner_ent, "max_hp", 10000.0) or 10000.0) if owner_ent is not None else 10000.0
                spd = float(getattr(owner_ent, "base_speed", 100.0) or 100.0) if owner_ent is not None else 100.0
                atk = float(getattr(owner_ent, "base_atk", 500.0) or 500.0) if owner_ent is not None else 500.0
                tough = float(getattr(owner_ent, "max_toughness", 30.0) or 30.0) if owner_ent is not None else 30.0
                lvl = int(getattr(owner_ent, "level", 80) or 80) if owner_ent is not None else 80
                ent = Entity(
                    name=part_ent_name,
                    level=lvl,
                    base_speed=spd,
                    base_atk=atk,
                    max_hp=mhp,
                    current_hp=mhp,
                    max_toughness=tough,
                    current_toughness=tough,
                    is_enemy=bool(getattr(owner_ent, "is_enemy", True)) if owner_ent is not None else True,
                    weaknesses=list(getattr(owner_ent, "weaknesses", ()) or ()),
                )
            setattr(ent, "monster_id", monster_id)
            setattr(ent, "is_body_part", True)
            setattr(ent, "body_part_owner", owner_id)
            setattr(ent, "body_part_id", int(part_id))
            setattr(ent, "body_part_name", part_name)
            setattr(ent, "summoner_name", owner_id)
            setattr(ent, "_linked_hit_by_part", linked_hit)
            setattr(ent, "_team_location_offset", loc_off)
            sim.add_entity(ent, trigger_battle_start=False)
            if loc_off is not None:
                from ..stage_runner import StageRunner

                StageRunner.insert_relative_to_owner(sim.entities, ent, owner_id, loc_off)
                if hasattr(sim, "_rebuild_entity_cache"):
                    sim._rebuild_entity_cache()

        if ent is not None:
            rt.register_body_part(owner_id, part_id, ent.name, part_name=part_name)
            rt.named_targets["LastSummonMonsters"] = [ent.name]

