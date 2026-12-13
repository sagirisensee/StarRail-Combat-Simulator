"""官方 ConfigAbility 运行时协调器与 Kit/Relic/LightCone 适配器 (Phase 3/4)。

提供：
- `VMRuntime`：挂载于 `TurnSimulator` 的官方配置运行时，统一托管所有 VM 实体的 DynamicValues、
  ModifierEngine、TaskExecutor 与统一升序 `OnEnterBattle` 进场流水线；
- `ConfigAbilityKitAdapter`：完全实现 `KitHandler` 协议，令任意角色无缝接入 `TurnSimulator`；
- `ConfigAbilityEquipmentAdapter` / `ConfigAbilityRelicAdapter`：用官方配置替代手写光锥与遗器处理器。
"""
from __future__ import annotations

import math
from typing import Any, Dict, List, Mapping, Optional, Sequence, Set, Tuple

from ..actions import AbilityDefinition, ActionContext, ActionKind, ResourceCost, TargetMode
from ..entity import Entity
from ..events import (
    ActionEndEvent,
    ActionExecuteEvent,
    EnemyDefeatedEvent,
    HealAppliedEvent,
    HPLostEvent,
    SPChangeEvent,
    SpiritDespawnEvent,
    SpiritSummonedEvent,
    TurnBeginEvent,
    TurnEndEvent,
)
from ..lifecycle import AbilityFrameSpec, AfterAttackPayload, ExecutionLifecycle, emit_sim_event
from ..protocols import KitHandler, LightConeHandler, RelicSetHandler
from ..status import StatType
from .executor import TaskExecutor
from .expr import dotnet_hash
from .loader import CompiledCharacterSpec, GameDataLoader
from .modifier_engine import ModifierEngine, VMModifierInstance
from .target_alias import ExecutionContext


_BUILTIN_SKILL_STANCE_HASH_INDEX: Dict[int, int] = {
    1659254037: 0,
    1182064154: 1,
    -1315627076: 2,
}


_TPL_MISSING = object()


class VMRuntime:
    """挂载在 TurnSimulator 上的官方 ConfigAbility 统一运行时。"""

    def __init__(self, sim: Any, loader: Optional[GameDataLoader] = None, *, strict: bool = True) -> None:
        self.sim = sim
        self.loader = loader or GameDataLoader()
        self.modifier_engine = ModifierEngine(self)
        self.executor = TaskExecutor(self, strict=strict)
        self.entity_specs: Dict[str, CompiledCharacterSpec] = {}
        self._template_cache: Dict[Tuple[str, str], Any] = {}
        # entity_name -> {hash_int: float}
        self.entity_dynamics: Dict[str, Dict[int, float]] = {}
        # 动态注册目标名 (如 RobinS_Partner02 -> [entity_name])
        self.named_targets: Dict[str, List[str]] = {}
        # 已激活的装备 / 遗器能力上下文：(owner_id, ability_name) -> {hash_int: float}
        self.equip_dynamics: Dict[Tuple[str, str], Dict[int, float]] = {}
        self.global_target_aliases: Dict[str, Any] = {}
        self._global_aliases_loaded: bool = False
        self.lifecycle = ExecutionLifecycle(self)
        self._battle_entered: bool = False
        self._active_skill_sp_base: float = 0.0
        self._skill_sp_ratio_granted: bool = False
        self._added_abilities: Set[Tuple[str, str]] = set()
        self.elation_points: float = 0.0
        self._entity_is_enemy: Dict[str, bool] = {
            e.name: bool(getattr(e, "is_enemy", False))
            for e in getattr(sim, "entities", ())
            if getattr(e, "name", None)
        }

        # 订阅 TurnSimulator 核心事实事件，转发给官方 Modifier 引擎
        self.control_skill_mapping: Dict[Tuple[str, str], str] = {}
        self.turn_control_skill_snapshot: Dict[str, str] = {}
        self.dynamic_entity_params: Dict[Tuple[str, str], List[str]] = {}
        self.hp_shared_groups: Dict[str, str] = {}
        self.relation_groups: Dict[str, Dict[str, str]] = {"HPShare": self.hp_shared_groups}
        self.triggered_custom_strings: List[str] = []
        self.action_delay_links: Dict[str, List[Dict[str, Any]]] = {}
        self.skill_property_overrides: Dict[str, List[Dict[str, Any]]] = {}
        self.character_row_sp_need_overrides: Dict[str, float] = {}
        self.skill_row_sp_need_overrides: Dict[Tuple[str, str], float] = {}
        self.skill_row_param_overrides: Dict[Tuple[str, str], Dict[int, float]] = {}
        self.body_parts_by_owner: Dict[str, Dict[int, str]] = {}
        self.body_part_names_by_owner: Dict[str, Dict[str, str]] = {}
        self.entity_boost_points: Dict[str, float] = {}
        self.entity_skill_tags: Dict[str, Dict[str, Set[Tuple[int, int]]]] = {}
        self.entity_removed_skill_tags: Dict[str, Dict[str, Set[Tuple[int, int]]]] = {}
        self._pending_use_skill_one_more: Dict[str, List[str]] = {}
        self.in_elation_time: bool = False
        self.elation_time_override_points: float = 0.0
        self.elation_time_custom_tag: str = ""
        self.elation_time_units: List[str] = []
        self.has_paused_elation_time: bool = False
        self.entity_dynamic_strings: Dict[str, Dict[str, str]] = {}
        self.common_skills: Dict[Tuple[str, str], Dict[str, Any]] = {}
        self.auto_use_bound_ultra_skills: Dict[str, Set[str]] = {}
        self.auto_use_entity_ultra_skills: Dict[str, Any] = {}
        self.global_action_delay: float = 0.0
        self._skill_targets_by_action_id: Dict[int, Tuple[str, ...]] = {}
        self._skill_names_by_action_id: Dict[int, str] = {}
        if getattr(sim, "vm_runtime", None) is None:
            sim.vm_runtime = self

    @property
    def _attack_scope_depth(self) -> int:
        return self.lifecycle.attack_scope_depth

    @_attack_scope_depth.setter
    def _attack_scope_depth(self, value: int) -> None:
        self.lifecycle.attack_scope_depth = int(value)

    @property
    def _in_turn_phase1_end(self) -> bool:
        return self.lifecycle.in_turn_phase1_end

    @_in_turn_phase1_end.setter
    def _in_turn_phase1_end(self, value: bool) -> None:
        self.lifecycle.in_turn_phase1_end = bool(value)

    @property
    def _in_after_attack(self) -> bool:
        return self.lifecycle.in_after_attack

    @_in_after_attack.setter
    def _in_after_attack(self, value: bool) -> None:
        self.lifecycle.in_after_attack = bool(value)

    @property
    def _in_dying_batch(self) -> bool:
        return self.lifecycle.in_dying_batch

    @_in_dying_batch.setter
    def _in_dying_batch(self, value: bool) -> None:
        self.lifecycle.in_dying_batch = bool(value)

    @property
    def _flushing_listen_die(self) -> bool:
        return self.lifecycle.flushing_listen_die

    @_flushing_listen_die.setter
    def _flushing_listen_die(self, value: bool) -> None:
        self.lifecycle.flushing_listen_die = bool(value)

    @property
    def _pending_after_attack(self) -> Optional[AfterAttackPayload]:
        return self.lifecycle.pending_after_attack

    @_pending_after_attack.setter
    def _pending_after_attack(self, value: Any) -> None:
        if value is None or isinstance(value, AfterAttackPayload):
            self.lifecycle.pending_after_attack = value
        elif isinstance(value, tuple):
            atk_seq, caster_id, dmg_data, atk_type = value[:4]
            skill_type = value[4] if len(value) > 4 else atk_type
            self.lifecycle.pending_after_attack = AfterAttackPayload(
                atk_seq=int(atk_seq),
                caster_id=str(caster_id),
                dmg_data=dmg_data,
                atk_type=str(atk_type),
                skill_type=str(skill_type),
            )
        else:
            raise TypeError(f"Unsupported pending_after_attack payload: {type(value)!r}")

    @property
    def _after_attack_fired(self) -> Set[Tuple[int, str]]:
        return self.lifecycle.after_attack_fired

    @_after_attack_fired.setter
    def _after_attack_fired(self, value: Set[Tuple[int, str]]) -> None:
        self.lifecycle.after_attack_fired = value

    @property
    def _attack_targets_by_key(self) -> Dict[Tuple[int, str], List[str]]:
        return self.lifecycle.attack_targets_by_key

    @_attack_targets_by_key.setter
    def _attack_targets_by_key(self, value: Dict[Tuple[int, str], List[str]]) -> None:
        self.lifecycle.attack_targets_by_key = value

    @property
    def _attack_blocked_targets(self) -> Set[str]:
        return self.lifecycle.attack_blocked_targets

    @_attack_blocked_targets.setter
    def _attack_blocked_targets(self, value: Set[str]) -> None:
        self.lifecycle.attack_blocked_targets = value

    @property
    def _open_enemy_attack(self) -> Optional[str]:
        return self.lifecycle.open_enemy_attack

    @_open_enemy_attack.setter
    def _open_enemy_attack(self, value: Optional[str]) -> None:
        self.lifecycle.open_enemy_attack = value

    @property
    def _pending_dying_enemies(self) -> List[Tuple[str, str]]:
        return self.lifecycle.pending_dying_enemies

    @_pending_dying_enemies.setter
    def _pending_dying_enemies(self, value: List[Tuple[str, str]]) -> None:
        self.lifecycle.pending_dying_enemies = value

    @property
    def _pending_limbo_after_dying(self) -> List[Tuple[str, Optional[str]]]:
        return self.lifecycle.pending_limbo_after_dying

    @_pending_limbo_after_dying.setter
    def _pending_limbo_after_dying(self, value: List[Tuple[str, Optional[str]]]) -> None:
        self.lifecycle.pending_limbo_after_dying = value

    @property
    def _pending_level_kills(self) -> List[Tuple[str, str]]:
        return self.lifecycle.pending_level_kills

    @_pending_level_kills.setter
    def _pending_level_kills(self, value: List[Tuple[str, str]]) -> None:
        self.lifecycle.pending_level_kills = value

    @property
    def _pending_dead_enemies(self) -> List[str]:
        return self.lifecycle.pending_dead_enemies

    @_pending_dead_enemies.setter
    def _pending_dead_enemies(self, value: List[str]) -> None:
        self.lifecycle.pending_dead_enemies = value

    @property
    def _pending_listen_die(self) -> List[Tuple[str, str]]:
        return self.lifecycle.pending_listen_die

    @_pending_listen_die.setter
    def _pending_listen_die(self, value: List[Tuple[str, str]]) -> None:
        self.lifecycle.pending_listen_die = value

    @property
    def _active_deathrattle_entities(self) -> Set[str]:
        return self.lifecycle.active_deathrattle_entities

    @_active_deathrattle_entities.setter
    def _active_deathrattle_entities(self, value: Set[str]) -> None:
        self.lifecycle.active_deathrattle_entities = value

    def resolve_global_target_alias(self, alias_name: str) -> Optional[Dict[str, Any]]:
        return self.loader.get_global_target_alias(alias_name)

    def begin_attack_scope(self) -> None:
        self.lifecycle.begin_attack_scope()

    def trigger_or_defer_limbo(self, owner_id: str, param_entity_id: Optional[str]) -> bool:
        """若当前处于攻击作用域或死亡批处理（OnBeforeDying）中，将转阶段回血延后至结算完成后触发，防止附加/真伤或自伤误扣新阶段 HP。"""
        return self.lifecycle.trigger_or_defer_limbo(owner_id, param_entity_id)

    def flush_pending_after_attack(self) -> None:
        self.lifecycle.settle_attack_boundary()

    def flush_pending_listen_die(self) -> None:
        """Flush deferred OnListenCharacterDie callbacks after attack/after-attack hooks settle."""
        self.lifecycle.flush_listen_die()

    def drain_pending_dying_enemies(self) -> None:
        """Drain deferred dying enemies (OnBeforeDying / OnDeathrattle) after attack hooks settle."""
        self.lifecycle.drain_dying_batch()

    def finalize_dead_enemy(self, dead_tid: str) -> None:
        """Finalize a defeated enemy entity and cascade-cleanup any HP-shared subtargets."""
        self.lifecycle.finalize_dead_enemy(dead_tid)

    def end_attack_scope(self) -> None:
        self.lifecycle.end_attack_scope()

    def begin_being_attacked(self, attacker_name: str, target_ids: Sequence[str]) -> None:
        self.lifecycle.begin_being_attacked(attacker_name, target_ids)

    def end_being_attacked(self, attacker_name: Optional[str] = None) -> None:
        self.lifecycle.end_being_attacked(attacker_name)

    def record_entity_team(self, entity: Any) -> None:
        if entity is not None and getattr(entity, "name", None):
            self._entity_is_enemy[entity.name] = bool(getattr(entity, "is_enemy", False))

    def finalize_inline_deathrattle(self, entity_id: str) -> None:
        """若实体无异步亡语插入动作且 HP<=0，则立即结束亡语悬停态并销毁 Modifier。"""
        self.lifecycle.finalize_inline_deathrattle(entity_id)

    def is_enemy_entity_id(self, entity_id: Optional[str]) -> bool:
        if not entity_id or entity_id == "__LEVEL__":
            return False
        ent = self.sim.get_entity(entity_id)
        if ent is not None:
            is_en = bool(getattr(ent, "is_enemy", False))
            self._entity_is_enemy[entity_id] = is_en
            return is_en
        return self._entity_is_enemy.get(entity_id, False)

    def register_character(self, entity_name: str, spec: CompiledCharacterSpec) -> None:
        self.entity_specs[entity_name] = spec
        self._template_cache.clear()
        self.entity_dynamics[entity_name] = dict(spec.dynamic_floats)
        ent = self.sim.get_entity(entity_name)
        if ent is not None and getattr(spec, "uses_special_sp", False):
            ent.uses_special_sp = True
        if entity_name in self.character_row_sp_need_overrides and ent is not None:
            sp_val = float(self.character_row_sp_need_overrides[entity_name])
            ent.max_energy = sp_val
            if hasattr(ent, "max_special_sp"):
                setattr(ent, "max_special_sp", sp_val)
        elif (entity_name, "Skill03") in self.skill_row_sp_need_overrides and ent is not None:
            sp_val = float(self.skill_row_sp_need_overrides[(entity_name, "Skill03")])
            ent.max_energy = sp_val
            if hasattr(ent, "max_special_sp"):
                setattr(ent, "max_special_sp", sp_val)
        floats_cfg = (spec.config.get("DynamicValues") or {}).get("Floats") or {}
        for (ov_eid, ov_tkey), ov_params in self.skill_row_param_overrides.items():
            if ov_eid == entity_name and ov_params:
                self._sync_skill_param_dynamics(entity_name, floats_cfg, ov_tkey, ov_params)
        self.record_entity_team(ent)

    def get_skill_param_override(self, entity_id: str, trigger_key: str, index: int) -> Optional[float]:
        return self.skill_row_param_overrides.get((entity_id, trigger_key), {}).get(int(index))

    def get_skill_sp_need_override(self, entity_id: str, trigger_key: str) -> Optional[float]:
        ov = self.skill_row_sp_need_overrides.get((entity_id, trigger_key))
        if ov is not None:
            return ov
        if trigger_key == "Skill03" and entity_id in self.character_row_sp_need_overrides:
            return self.character_row_sp_need_overrides[entity_id]
        return None

    def _sync_skill_param_dynamics(
        self,
        target_id: str,
        floats_cfg: Mapping[str, Any],
        trigger_key: str,
        param_map: Mapping[int, float],
    ) -> None:
        if not isinstance(floats_cfg, Mapping):
            return
        spec = self.entity_specs.get(target_id)
        for h_str, entry in floats_cfg.items():
            if not isinstance(entry, Mapping):
                continue
            ri = entry.get("ReadInfo") or {}
            if ri.get("Type") != "SkillParam" or str(ri.get("TriggerKey") or "") != trigger_key:
                continue
            idx = int(ri.get("Index", 0) or 0)
            if idx not in param_map:
                continue
            try:
                h = int(h_str)
            except ValueError:
                continue
            val = float(param_map[idx])
            if spec is not None:
                spec.dynamic_floats[h] = val
            self.set_dynamic_value(target_id, h, val)

    def apply_character_row_data_override(
        self,
        entity_id: str,
        *,
        sp_need_set: Optional[float] = None,
        skill_overrides: Sequence[Tuple[str, Optional[float], Mapping[int, float]]] = (),
    ) -> None:
        if not entity_id:
            return
        ent = self.sim.get_entity(entity_id) if entity_id != "__LEVEL__" else None
        if sp_need_set is not None:
            sp_val = float(sp_need_set)
            self.character_row_sp_need_overrides[entity_id] = sp_val
            if ent is not None:
                ent.max_energy = sp_val
                if hasattr(ent, "max_special_sp"):
                    setattr(ent, "max_special_sp", sp_val)
        for tkey, sk_sp_need, raw_params in skill_overrides:
            if not tkey:
                continue
            if sk_sp_need is not None:
                sk_val = float(sk_sp_need)
                self.skill_row_sp_need_overrides[(entity_id, tkey)] = sk_val
                if tkey == "Skill03" and sp_need_set is None and ent is not None:
                    ent.max_energy = sk_val
                    if hasattr(ent, "max_special_sp"):
                        setattr(ent, "max_special_sp", sk_val)
            if raw_params:
                param_map = {int(k): float(v) for k, v in raw_params.items()}
                self.skill_row_param_overrides.setdefault((entity_id, tkey), {}).update(param_map)
                spec = self.entity_specs.get(entity_id)
                if spec is not None:
                    floats_cfg = (spec.config.get("DynamicValues") or {}).get("Floats") or {}
                    self._sync_skill_param_dynamics(entity_id, floats_cfg, tkey, param_map)
                for sv_ent in list(getattr(self.sim, "entities", ())):
                    if getattr(sv_ent, "master_name", None) == entity_id and sv_ent.name != entity_id:
                        sv_spec = self.entity_specs.get(sv_ent.name)
                        if sv_spec is not None:
                            sv_floats = (sv_spec.config.get("DynamicValues") or {}).get("Floats") or {}
                            self._sync_skill_param_dynamics(sv_ent.name, sv_floats, tkey, param_map)
                if ent is not None and getattr(ent, "is_enemy", False):
                    kit = getattr(ent, "kit", None)
                    runner = getattr(kit, "runner", None) if kit is not None else None
                    if runner is not None:
                        try:
                            mrs = runner.get_enemy_state(entity_id)
                            stage_loader = runner.factory.stage_loader
                            trow = stage_loader.monster_templates.get(mrs.blueprint.monster_template_id, {})
                            json_path = stage_loader.resolve_monster_json_config_path(trow)
                            if json_path:
                                char_cfg = stage_loader._load_char_config(json_path)
                                m_floats = (char_cfg.get("DynamicValues") or {}).get("Floats") or {}
                                self._sync_skill_param_dynamics(entity_id, m_floats, tkey, param_map)
                        except Exception:
                            pass

    def register_body_part(
        self,
        owner_id: str,
        part_id: int,
        part_entity_name: str,
        *,
        part_name: str = "",
    ) -> None:
        pid = int(part_id)
        self.body_parts_by_owner.setdefault(owner_id, {})[pid] = part_entity_name
        if part_name:
            self.body_part_names_by_owner.setdefault(owner_id, {})[part_name] = part_entity_name
        owner_ent = self.sim.get_entity(owner_id)
        if owner_ent is not None:
            setattr(owner_ent, "is_body_part_owner", True)
        part_ent = self.sim.get_entity(part_entity_name)
        if part_ent is not None:
            setattr(part_ent, "is_body_part", True)
            setattr(part_ent, "body_part_owner", owner_id)
            setattr(part_ent, "body_part_id", pid)
            if part_name:
                setattr(part_ent, "body_part_name", part_name)

    def get_body_part(self, owner_id: str, part_id: int) -> Optional[str]:
        pid = int(part_id)
        if pid == 0:
            return owner_id if self.sim.get_entity(owner_id) is not None else None
        return self.body_parts_by_owner.get(owner_id, {}).get(pid)

    def register_equip_ability(self, owner_id: str, ability_name: str, dyn_floats: Dict[int, float]) -> None:
        self.equip_dynamics[(owner_id, ability_name)] = dict(dyn_floats)

    def resolve_hash(
        self,
        caster_id: str,
        hash_val: int,
        *,
        ability_name: str = "",
        local_ctx: Optional[ExecutionContext] = None,
    ) -> float:
        if local_ctx is not None:
            if local_ctx.template_dynamics is not None and hash_val in local_ctx.template_dynamics:
                return local_ctx.template_dynamics[hash_val]
            if hash_val in local_ctx.local_dynamics:
                return local_ctx.local_dynamics[hash_val]
            if local_ctx.modifier_instance is not None:
                bound = local_ctx.modifier_instance.resolve_bound_value(hash_val)
                if bound is not None:
                    return bound
                if hash_val in local_ctx.modifier_instance.dynamic_values:
                    return local_ctx.modifier_instance.dynamic_values[hash_val]
        if hash_val == -1411713971 and local_ctx is not None:
            return float(getattr(local_ctx, "change_value", 0.0) or 0.0)
        if hash_val in (-1309888788, -1000084691):
            owner_id = (local_ctx.modifier_owner_id if local_ctx is not None else "") or caster_id
            owner_ent = self.sim.get_entity(owner_id) if owner_id else None
            if owner_ent is not None:
                if hash_val == -1309888788:
                    return float(self.sim.port.max_hp(owner_id))
                return float(getattr(owner_ent, "current_hp", 0.0) or 0.0)
            return 0.0
        if ability_name and hash_val in _BUILTIN_SKILL_STANCE_HASH_INDEX:
            st_idx = _BUILTIN_SKILL_STANCE_HASH_INDEX[hash_val]
            spec = self.entity_specs.get(caster_id)
            ssl = spec.ability_stance_lists.get(ability_name) if spec is not None else None
            if ssl is None:
                ent = self.sim.get_entity(caster_id)
                if ent is not None and getattr(ent, "master_name", None):
                    m_spec = self.entity_specs.get(ent.master_name)
                    ssl = m_spec.ability_stance_lists.get(ability_name) if m_spec is not None else None
            if ssl is not None and st_idx < len(ssl) and ssl[st_idx] > 0.0:
                return float(ssl[st_idx])
        eff_ab = ability_name or (
            getattr(local_ctx.modifier_instance, "ability_name", "")
            if local_ctx is not None and local_ctx.modifier_instance is not None
            else ""
        )
        if eff_ab:
            if (caster_id, eff_ab) in self.equip_dynamics:
                eq_map = self.equip_dynamics[(caster_id, eff_ab)]
                if hash_val in eq_map:
                    return eq_map[hash_val]
            ent = self.sim.get_entity(caster_id)
            if ent is not None and getattr(ent, "master_name", None):
                m_eq = self.equip_dynamics.get((ent.master_name, eff_ab))
                if m_eq and hash_val in m_eq:
                    return m_eq[hash_val]
        dyn = self.entity_dynamics.get(caster_id)
        if dyn and hash_val in dyn:
            return dyn[hash_val]
        # 若为忆灵且未找到（可能引用主人参数），尝试回溯主人上下文
        ent = self.sim.get_entity(caster_id)
        if ent is not None and getattr(ent, "master_name", None):
            m_dyn = self.entity_dynamics.get(ent.master_name)
            if m_dyn and hash_val in m_dyn:
                return m_dyn[hash_val]
        # 若为由其他实体（如 __LEVEL__）挂载光环/Modifier 产生的子状态，回溯至 modifier caster_id
        if local_ctx is not None and local_ctx.modifier_instance is not None:
            mod_caster = getattr(local_ctx.modifier_instance, "caster_id", None)
            if mod_caster:
                if eff_ab:
                    mc_eq = self.equip_dynamics.get((mod_caster, eff_ab))
                    if mc_eq and hash_val in mc_eq:
                        return mc_eq[hash_val]
                mc_dyn = self.entity_dynamics.get(mod_caster)
                if mc_dyn and hash_val in mc_dyn:
                    return mc_dyn[hash_val]
        return 0.0

    def get_dynamic_value(
        self,
        entity_id: str,
        key_hash: int,
        *,
        ability_name: str = "",
        local_ctx: Optional[ExecutionContext] = None,
    ) -> float:
        return self.resolve_hash(entity_id, key_hash, ability_name=ability_name, local_ctx=local_ctx)

    def set_ability_dynamic_value(
        self,
        entity_id: str,
        ability_name: str,
        key_hash: int,
        value: float,
        *,
        mirror_entity: bool = False,
    ) -> None:
        """写入能力私有作用域 (`equip_dynamics[(entity_id, ability_name)]`) 的动态值。"""
        ab_key = (entity_id, str(ability_name))
        eq_map = self.equip_dynamics.setdefault(ab_key, {})
        if key_hash in eq_map:
            old_val = eq_map[key_hash]
        else:
            old_val = self.entity_dynamics.get(entity_id, {}).get(key_hash, 0.0)
        new_val = float(value)
        eq_map[key_hash] = new_val
        if mirror_entity:
            self.entity_dynamics.setdefault(entity_id, {})[key_hash] = new_val
        self.modifier_engine.check_dynamic_value_changes(
            entity_id, key_hash, old_val, new_val, modifier=None
        )

    def set_dynamic_value(
        self,
        entity_id: str,
        key_hash: int,
        value: float,
        *,
        modifier: Optional[VMModifierInstance] = None,
        ability_name: str = "",
        scope: str = "",
    ) -> None:
        new_val = float(value)
        if modifier is not None:
            old_val = modifier.dynamic_values.get(key_hash, 0.0)
            modifier.dynamic_values[key_hash] = new_val
            self.modifier_engine.check_dynamic_value_changes(
                entity_id, key_hash, old_val, new_val, modifier=modifier
            )
            return
        if scope == "ContextAbility" and ability_name:
            self.set_ability_dynamic_value(
                entity_id, ability_name, key_hash, new_val, mirror_entity=False
            )
            return
        if ability_name and (entity_id, ability_name) in self.equip_dynamics:
            eq = self.equip_dynamics[(entity_id, ability_name)]
            if key_hash in eq:
                if entity_id == "__LEVEL__":
                    old_val = eq[key_hash]
                    eq[key_hash] = new_val
                    self.modifier_engine.check_dynamic_value_changes(
                        entity_id, key_hash, old_val, new_val, modifier=None
                    )
                    return
                eq[key_hash] = new_val
        dyn = self.entity_dynamics.setdefault(entity_id, {})
        old_val = dyn.get(key_hash, 0.0)
        dyn[key_hash] = new_val
        self.modifier_engine.check_dynamic_value_changes(
            entity_id, key_hash, old_val, new_val, modifier=None
        )

    def modify_elation_points(self, value: float, *, mode: str = "add", source: str = "") -> None:
        old_val = float(self.elation_points)
        raw_val = float(value)
        trunc_val = float(math.floor(raw_val + 1e-9)) if raw_val >= 0.0 else float(math.ceil(raw_val - 1e-9))
        if mode == "set":
            new_val = max(0.0, trunc_val)
        else:
            new_val = max(0.0, old_val + trunc_val)
        actual_delta = new_val - old_val
        self.elation_points = new_val
        diag_cb = getattr(self.sim, "timeline_diag_cb", None)
        if callable(diag_cb):
            src_s = f" ab={source}" if source else ""
            diag_cb("EP", f"mode={mode} val={float(value):g} {old_val:g}->{new_val:g}{src_s}")
        self.modifier_engine.check_elation_point_changes(old_val, new_val, actual_delta)

    def get_elation_points_for_query(self, owner_id: str, query_type: Optional[str] = None) -> float:
        if str(query_type or "") == "KGCEIIJFCKE":
            return float(self.elation_points or 0.0)
        if getattr(self, "in_elation_time", False):
            ov_pt = float(getattr(self, "elation_time_override_points", 0.0) or 0.0)
            if ov_pt > 0.0:
                return ov_pt
        if not getattr(self, "in_elation_time", False) and owner_id and owner_id != "__LEVEL__":
            echo_pt = float(self.modifier_engine.get_entity_property(owner_id, "ElationEchoPoint") or 0.0)
            if echo_pt > 0.0:
                return echo_pt
        return float(self.elation_points or 0.0)

    def find_template(self, tpl_name: str, ability_name: str = "") -> Optional[List[Dict[str, Any]]]:
        cache_key = (ability_name, tpl_name)
        cached = self._template_cache.get(cache_key)
        if cached is not None:
            return None if cached is _TPL_MISSING else cached

        found: Optional[List[Dict[str, Any]]] = None
        if ability_name:
            ab = self.loader.get_ability(ability_name)
            if ab:
                for tpl in ab.get("TaskListTemplate", []):
                    if tpl.get("Name") == tpl_name:
                        found = tpl.get("TaskList", [])
                        break
        if found is None:
            for spec in self.entity_specs.values():
                for ab in spec.abilities.values():
                    for tpl in ab.get("TaskListTemplate", []):
                        if tpl.get("Name") == tpl_name:
                            found = tpl.get("TaskList", [])
                            break
                    if found is not None:
                        break
                if found is not None:
                    break
        if found is None:
            found = self.loader.get_global_template(tpl_name)
        self._template_cache[cache_key] = _TPL_MISSING if found is None else found
        return found

    def execute_tasks(self, tasks: Sequence[Mapping[str, Any]], ctx: ExecutionContext) -> None:
        self.executor.execute_tasks(tasks, ctx)

    def trigger_ability(
        self,
        *,
        caster_id: str,
        ability_name: str,
        target_ids: Tuple[str, ...] = (),
        skill_target_ids: Tuple[str, ...] = (),
        current_skill_type: str = "",
        current_attack_type: str = "",
        local_dynamics: Optional[Dict[int, float]] = None,
        custom_strings: Optional[Dict[str, str]] = None,
    ) -> None:
        ab = self.loader.get_ability(ability_name)
        if ab is None:
            return
        tgt_info = (ab.get("TargetInfo") or {}).get("TargetType", "")
        eff_targets = skill_target_ids if (tgt_info == "SkillTargetEntityList" and skill_target_ids) else target_ids
        init_local_dyn = self.loader.resolve_ability_local_dynamic_floats(ab)
        if local_dynamics:
            init_local_dyn.update(local_dynamics)
        ctx = ExecutionContext(
            runtime=self,
            caster_id=caster_id,
            ability_name=ability_name,
            ability_target_ids=eff_targets,
            skill_target_ids=skill_target_ids or eff_targets,
            current_skill_type=current_skill_type,
            current_attack_type=current_attack_type,
            local_dynamics=init_local_dyn,
            custom_strings=dict(custom_strings) if custom_strings else {},
        )
        has_add = bool(ab.get("OnAdd"))
        has_start = "OnStart" in ab
        if has_add:
            add_key = (caster_id, ability_name)
            if add_key not in self._added_abilities:
                self._added_abilities.add(add_key)
                self.executor.execute_tasks(ab.get("OnAdd", []), ctx)
        if has_start:
            self.executor.execute_tasks(ab.get("OnStart", []), ctx)

    def collect_hit_modifiers(
        self,
        attacker_id: str,
        target_ids: Tuple[str, ...],
        *,
        attack_type: str = "ElementDamage",
        element: str = "",
    ) -> Dict[str, Any]:
        """收集非 TaskExecutor._execute_damage 发起的命中（如弱点击破 / 量子纠缠）在 VM 中的 OnBeforeHitAll 修饰。"""
        dmg_data: Dict[str, Any] = {
            "Element": element,
            "CustomName": "",
            "DamageTag": ("BreakDamage",) if attack_type == "Break" else (),
        }
        tid0 = target_ids[0] if target_ids else None
        self.modifier_engine.dispatch_event(
            "OnBeforeHitAll",
            owner_id=attacker_id,
            param_entity_id=tid0,
            attack_target_ids=target_ids,
            damage_data=dmg_data,
            current_attack_type=attack_type,
        )
        self.modifier_engine.dispatch_event(
            "OnListenBeforeHitAll",
            param_entity_id=attacker_id,
            param_entity2_id=tid0,
            attack_target_ids=target_ids,
            damage_data=dmg_data,
            current_attack_type=attack_type,
        )
        return dmg_data

    def collect_target_being_hit_modifiers(
        self,
        attacker_id: str,
        target_id: str,
        *,
        attack_type: str = "Break",
        element: str = "",
    ) -> Dict[str, Any]:
        """收集非 TaskExecutor._execute_damage 发起的命中（如弱点击破）在目标侧的 OnBeforeBeingHitAll 修饰。"""
        tgt_hit_data: Dict[str, Any] = {
            "Element": element,
            "CustomName": "",
            "DamageTag": ("BreakDamage",) if attack_type == "Break" else (),
        }
        self.modifier_engine.dispatch_event(
            "OnBeforeBeingHitAll",
            owner_id=target_id,
            param_entity_id=attacker_id,
            damage_data=tgt_hit_data,
            current_attack_type=attack_type,
        )
        return tgt_hit_data

    def enter_battle(self) -> None:
        """统一执行所有 VM 实体的进场被动、装备/遗器初始化，并按官方 Priority 升序触发 OnEnterBattle。"""
        if self._battle_entered:
            return
        self._battle_entered = True
        # 0. 先执行编队准备能力（如 LineupPrepareAbilityList 中的 SkillAha 等级加成），再进行属性/进场回调
        for eid, spec in list(self.entity_specs.items()):
            if spec.is_servant:
                continue
            for prep_ab in spec.config.get("LineupPrepareAbilityList") or ():
                if prep_ab:
                    self.trigger_ability(caster_id=eid, ability_name=str(prep_ab), target_ids=(eid,))
        # 1. 进场前先刷新一次常驻属性区间监听（如风堇行迹 PointB3 速度转治疗加成），确保秘技/进场技能生效时享受足额面板
        for e in list(self.sim.entities):
            self.modifier_engine.check_property_changes(e.name)
        # 2. 触发 OnEnterBattle
        self.modifier_engine.dispatch_event("OnEnterBattle")
        # 3. 进场结算完成后再次刷新所有实体的属性区间监听（如风堇速度 > 200 暴风停歇）
        for e in list(self.sim.entities):
            self.modifier_engine.check_property_changes(e.name)

    def summon_servant(
        self,
        master_id: str,
        servant_id: int,
        *,
        init_dynamics: Optional[Dict[int, float]] = None,
    ) -> Optional[Entity]:
        """由官方 CreateServant 任务调用：按 AvatarServantConfig 继承公式生成并挂载伴生忆灵。"""
        master = self.sim.get_entity(master_id)
        if master is None:
            return None
        spec_master = self.entity_specs.get(master_id)
        eidolon = spec_master.eidolon if spec_master else int(getattr(master, "eidolon", 0))
        inh = self.loader.get_servant_base_inheritance(servant_id, eidolon=eidolon)
        sv_spec = self.loader.load_servant(servant_id, owner_avatar_id=spec_master.unit_id if spec_master else None, eidolon=eidolon)

        from ..golden.models import SERVANT_NAMES
        sv_name = SERVANT_NAMES.get(servant_id, f"Servant_{servant_id}")

        master_base_hp = float(getattr(master, "base_max_hp", 0.0) or self.sim.port.max_hp(master_id))
        master_white_hp = float(getattr(master, "base_white_hp", 0.0) or master_base_hp)
        sv_max_hp = inh["hp_base"] + master_base_hp * inh["hp_inherit"]
        sv_white_hp = master_white_hp * inh["hp_inherit"]
        sv_speed = inh["speed_base"] + float(master.base_speed) * inh["speed_inherit"]
        sv_white_speed = float(inh["speed_base"]) + float(getattr(master, "base_white_speed", 0.0) or 0.0) * float(inh["speed_inherit"])

        sv_entity = self.sim.get_entity(sv_name)
        if sv_entity is None:
            sv_entity = Entity(
                name=sv_name,
                base_speed=max(1.0, sv_speed) if sv_speed > 0 else 1.0,
                base_atk=master.base_atk,
                base_crit_rate=master.base_crit_rate,
                base_crit_dmg=master.base_crit_dmg,
                base_outgoing_healing=getattr(master, "base_outgoing_healing", 0.0),
                max_hp=sv_max_hp,
                current_hp=sv_max_hp,
                base_white_hp=sv_white_hp,
                base_white_speed=sv_white_speed,
                base_white_atk=getattr(master, "base_white_atk", 0.0),
                base_white_def=getattr(master, "base_white_def", 0.0),
                base_def=master.base_def,
                base_effect_res=getattr(master, "base_effect_res", 0.10),
                base_effect_hit_rate=getattr(master, "base_effect_hit_rate", 0.0),
                base_break_effect=getattr(master, "base_break_effect", 0.0),
                base_err=getattr(master, "base_err", 1.0),
                base_dmg_boost=getattr(master, "base_dmg_boost", 0.0),
                base_elem_dmg_boost=getattr(master, "base_elem_dmg_boost", 0.0),
                base_elation=getattr(master, "base_elation", 0.0),
                element=master.element,
                path=master.path,
                max_energy=0.0,
                is_memosprite=True,
                master_name=master_id,
                avatar_id=servant_id,
                eidolon=eidolon,
                kit=ConfigAbilityKitAdapter(sv_name, servant_id, eidolon=eidolon, runtime=self, is_servant=True),
            )
            self.sim.add_entity(sv_entity, trigger_battle_start=False)
        else:
            sv_entity.base_max_hp = sv_max_hp
            sv_entity.base_white_hp = sv_white_hp
            sv_entity.base_white_speed = sv_white_speed
            sv_entity.base_dmg_boost = getattr(master, "base_dmg_boost", 0.0)
            sv_entity.base_elem_dmg_boost = getattr(master, "base_elem_dmg_boost", 0.0)
            sv_entity.base_elation = getattr(master, "base_elation", 0.0)
            sv_entity.max_energy = 0.0
            sv_entity.energy = 0.0
            sv_entity.current_hp = sv_max_hp
            sv_entity.master_name = master_id

        self.register_character(sv_name, sv_spec)
        if getattr(sv_entity, "kit", None) is not None:
            if hasattr(sv_entity.kit, "_registered"):
                sv_entity.kit._registered = True
            if hasattr(sv_entity.kit, "_passives_triggered"):
                sv_entity.kit._passives_triggered = True
        if init_dynamics:
            self.entity_dynamics[sv_name].update(init_dynamics)

        # 清理旧的技能槽映射，再触发忆灵自身被动与入场能力（SkillP* 仅触发 EntryAbility / 被动，禁止误触 _Resummon/_Insert）
        for k in [k for k in self.control_skill_mapping if k[0] == sv_name]:
            self.control_skill_mapping.pop(k, None)
        self.turn_control_skill_snapshot.pop(sv_name, None)
        setattr(sv_entity, "_reinit_property_bounds", {})
        setattr(sv_entity, "_hp_explicitly_set", False)
        setattr(sv_entity, "_in_servant_init", True)
        seen_init: set[str] = set()
        try:
            for ab_name in sv_spec.config.get("AbilityList", []):
                if "PassiveSkill" in ab_name and ab_name not in seen_init:
                    seen_init.add(ab_name)
                    self.trigger_ability(caster_id=sv_name, ability_name=ab_name, target_ids=(sv_name,))
            sv_entry_map = {
                s.get("Name", ""): s.get("EntryAbility", "")
                for s in sv_spec.config.get("SkillList", [])
                if isinstance(s, dict)
            }
            for item in sv_spec.config.get("SkillAbilityList", []):
                sk = item.get("Skill", "")
                if sk.startswith("SkillP"):
                    entry_ab = sv_entry_map.get(sk, "")
                    candidates = [entry_ab] if entry_ab else [
                        a for a in item.get("AbilityList", [])
                        if ("Passive" in a or "BattleCry" in a or "DeathRattle" in a)
                        and not any(bad in a for bad in ("Insert", "Resummon", "Camera"))
                    ]
                    for ab_name in candidates:
                        if ab_name and ab_name not in seen_init:
                            seen_init.add(ab_name)
                            self.trigger_ability(caster_id=sv_name, ability_name=ab_name, target_ids=(sv_name,))
        finally:
            setattr(sv_entity, "_in_servant_init", False)

        # 基础速度为 0 的忆灵不进入自然跑道（由官方 AvatarServantConfig.SpeedBase=0 / SpeedOverride 决定）
        if float(getattr(sv_entity, "base_speed", 0.0)) <= 0.0:
            sv_entity.distance_remaining = 1e12

        # 通知全队光环 / OnListenCharacterCreate，并按最新光环刷新满血上限
        self.modifier_engine.on_entity_created(sv_name)
        full_hp = float(self.sim.port.max_hp(sv_name))
        if full_hp > 0:
            if not getattr(sv_entity, "_hp_explicitly_set", False):
                sv_entity.current_hp = full_hp
            elif sv_entity.current_hp > full_hp:
                sv_entity.current_hp = full_hp

        # 发布官方 SpiritSummonedEvent 并通知关卡机制插件 (如血噬)
        emit_sim_event(self.sim, SpiritSummonedEvent(
            av=round(getattr(self.sim, "current_av", 0.0), 2),
            cycle=getattr(self.sim, "current_cycle", 0),
            owner_name=master_id,
            spirit_name=sv_name,
        ))
        for plugin in getattr(self.sim, "stage_plugins", []):
            if hasattr(plugin, "on_entity_summoned"):
                plugin.on_entity_summoned(sv_entity, self.sim)
        return sv_entity

    # ------------------------------------------------------------------
    # 微内核事实路由入口（由 TurnSimulator.emit_event 显式顺序调用）
    # ------------------------------------------------------------------
    def on_turn_begin(self, evt: TurnBeginEvent) -> None:
        # 实机日志已证实 (184845 [961..966], 204943 [637..640], 155925 [304..305])：
        # TurnPhase1 顺序：OnPhase1 -> OnListenTurnBegin -> OnListenTurnPhase1Begin
        # -> OnListenBeforeTurnPhase1End (血嗜等回合开始扣血 & 伴生小伊卡回血，此时 Phase1End 到期光环仍在！)
        # -> ModifierPhase1End (回合开始到期光环结算) -> OnActionPhaseBegin；
        # 终结技/追击等额外行动不经过 TurnBegin，不触发 OnPhase1。
        self.modifier_engine.dispatch_event("OnListenTurnBegin", param_entity_id=evt.actor_name)
        self.modifier_engine.dispatch_event("OnPhase1", owner_id=evt.actor_name)
        actor_ent_brk = self.sim.get_entity(evt.actor_name)
        if (
            actor_ent_brk is not None
            and getattr(actor_ent_brk, "is_enemy", False)
            and getattr(actor_ent_brk, "is_broken", False)
            and hasattr(self.sim, "recover_enemy_break_on_turn_begin")
        ):
            self.sim.recover_enemy_break_on_turn_begin(actor_ent_brk)
        self.modifier_engine.dispatch_event("OnListenTurnPhase1Begin", param_entity_id=evt.actor_name)
        self.turn_control_skill_snapshot[evt.actor_name] = self.control_skill_mapping.get((evt.actor_name, "ControlSkill01"), "Skill01")
        with self.lifecycle.turn_phase1_end_scope():
            self.modifier_engine.dispatch_event("OnListenBeforeTurnPhase1End", param_entity_id=evt.actor_name)
        actor_ent = self.sim.get_entity(evt.actor_name)
        if actor_ent is not None and not getattr(actor_ent, "is_enemy", False):
            sched = getattr(self.sim, "scheduler", None)
            if sched is not None and sched.has_pending():
                sched.drain_at_boundary()
                director = getattr(self.sim, "_stage_director", None)
                if director is not None and hasattr(director, "sync_spawned_entities"):
                    director.sync_spawned_entities()
        self.modifier_engine.tick_life_step("ModifierPhase1End", evt.actor_name)
        self.modifier_engine.dispatch_event("OnActionPhaseBegin", owner_id=evt.actor_name)
        if actor_ent is not None and not getattr(actor_ent, "is_enemy", False):
            sched = getattr(self.sim, "scheduler", None)
            if sched is not None and sched.has_pending():
                sched.drain_at_boundary()
                director = getattr(self.sim, "_stage_director", None)
                if director is not None and hasattr(director, "sync_spawned_entities"):
                    director.sync_spawned_entities()
        director_allow = getattr(self.sim, "_stage_director", None)
        _wave_transition_pending = bool(
            director_allow is not None
            and hasattr(director_allow, "is_next_wave_ready_for_transition")
            and director_allow.is_next_wave_ready_for_transition()
        )
        _can_allow_action = (
            actor_ent is not None
            and (
                float(getattr(actor_ent, "current_hp", 0.0)) > 0.0
                or getattr(actor_ent, "is_infinite_hp", False)
            )
            and not bool(getattr(actor_ent, "_action_state_false_keys", None))
            and not self.modifier_engine.has_behavior_flag(evt.actor_name, "DisableAction")
            and not (
                getattr(actor_ent, "is_countdown", False)
                and not getattr(actor_ent, "is_dummy", False)
            )
            and not _wave_transition_pending
        )
        if _can_allow_action:
            self.modifier_engine.dispatch_event("OnListenAllowAction", param_entity_id=evt.actor_name)

    def on_turn_end(self, evt: TurnEndEvent) -> None:
        self.turn_control_skill_snapshot.pop(evt.actor_name, None)
        self.end_being_attacked()
        with self.lifecycle.turn_phase1_end_scope():
            self.modifier_engine.dispatch_event("OnListenBeforeTurnPhase1End", param_entity_id=evt.actor_name)
            self.modifier_engine.dispatch_event("OnListenTurnEnd", param_entity_id=evt.actor_name)
            self.modifier_engine.tick_life_step("TurnEnd", evt.actor_name)
        ent = self.sim.get_entity(evt.actor_name)
        if (
            ent is not None
            and (not getattr(ent, "is_countdown", False) or getattr(ent, "is_battle_event", False))
            and getattr(ent, "current_hp", 0.0) > 0.0
        ):
            self.modifier_engine.dispatch_event("OnPhase2", owner_id=evt.actor_name, param_entity_id=evt.actor_name)
            sched_p2 = getattr(self.sim, "scheduler", None)
            if sched_p2 is not None:
                sched_p2.drain_at_boundary()
            self.end_being_attacked()

    @staticmethod
    def _normalize_skill_type(evt: Any) -> str:
        kind = getattr(evt, "action_kind", None)
        if kind == ActionKind.BASIC:
            return "Normal"
        if kind == ActionKind.SKILL:
            return "Skill"
        if kind == ActionKind.ULTIMATE:
            return "Ultra"
        if kind == ActionKind.MEMOSPRITE_SKILL:
            return "Servant"
        if kind == ActionKind.FOLLOW_UP:
            return "Pursued"
        if kind == ActionKind.TECHNIQUE:
            return "Maze"
        at = str(getattr(evt, "action_type", ""))
        if "Basic" in at or at == "普攻":
            return "Normal"
        if "Skill" in at or at == "战技":
            return "Skill"
        if "Ult" in at or at == "终结技":
            return "Ultra"
        if "Memo" in at or "Servant" in at or at == "忆灵技":
            return "Servant"
        return at

    def on_action_execute(self, evt: ActionExecuteEvent) -> None:
        sk_type = self._normalize_skill_type(evt)
        if evt.actor_name in self.entity_specs:
            ent = self.sim.get_entity(evt.actor_name)
            if isinstance(getattr(ent, "kit", None), ConfigAbilityKitAdapter):
                return
            self.modifier_engine.dispatch_event(
                "OnBeforeSkillUse",
                owner_id=evt.actor_name,
                current_skill_type=sk_type,
            )
        else:
            self.modifier_engine.dispatch_event(
                "OnListenBeforeSkillUse",
                param_entity_id=evt.actor_name,
                current_skill_type=sk_type,
            )

    def on_action_end(self, evt: ActionEndEvent) -> None:
        self.end_being_attacked()
        act_id = int(getattr(evt, "action_id", 0) or 0)
        if act_id > 0 and self.lifecycle.consume_action_end_handled(act_id):
            return
        sk_type = self._normalize_skill_type(evt)
        sk_tgts = self._skill_targets_by_action_id.pop(act_id, ())
        sk_name = self._skill_names_by_action_id.pop(act_id, "")
        if not sk_tgts:
            sk_tgts = tuple(getattr(evt, "target_ids", ()) or ())
        in_hold = bool(getattr(getattr(self.sim, "scheduler", None), "continuous_action_hold", False))
        prev_sk_name = getattr(self, "_current_skill_name", "")
        if sk_name:
            self._current_skill_name = sk_name
        try:
            if evt.actor_name in self.entity_specs:
                self.modifier_engine.dispatch_event(
                    "OnAfterSkillUse",
                    owner_id=evt.actor_name,
                    current_skill_type=sk_type,
                    skill_target_ids=sk_tgts,
                    param_skill_targets=sk_tgts,
                )
                if not in_hold:
                    self.modifier_engine.dispatch_event("OnActionEnd", owner_id=evt.actor_name)
            self.modifier_engine.dispatch_event(
                "OnListenAfterSkillUse",
                param_entity_id=evt.actor_name,
                current_skill_type=sk_type,
                skill_target_ids=sk_tgts,
                param_skill_targets=sk_tgts,
            )
            if not in_hold:
                self.modifier_engine.dispatch_event("OnListenActionEnd", param_entity_id=evt.actor_name)
                self.modifier_engine.dispatch_event(
                    "CheckParamFlagCallBack",
                    param_entity_id=evt.actor_name,
                    param_flags=("CallBack_SettleSkillOrInsertAbility",),
                )
                if evt.actor_name in self.entity_specs:
                    self.modifier_engine.dispatch_event("OnAfterAction", owner_id=evt.actor_name)
                self.modifier_engine.dispatch_event("OnListenAfterAction", param_entity_id=evt.actor_name)
        finally:
            if sk_name:
                self._current_skill_name = prev_sk_name

    def on_hp_lost(self, evt: HPLostEvent) -> None:
        is_atk = getattr(evt, "cause", "") == "attack_damage"
        atk_id = getattr(self, "_active_damage_attacker_id", None) if is_atk else None
        atk_type = str(getattr(self, "_active_damage_attack_type", "") or "") if is_atk else ""
        pflags = ("IsHPChangeByDamage",) if is_atk else ()
        self.modifier_engine.dispatch_event(
            "OnHPChange",
            owner_id=evt.entity_name,
            param_entity_id=atk_id,
            change_value=-evt.amount,
            current_attack_type=atk_type,
            param_flags=pflags,
        )
        self.modifier_engine.dispatch_event("OnListenHPChange", param_entity_id=evt.entity_name, change_value=-evt.amount)

    def on_heal_applied(self, evt: HealAppliedEvent) -> None:
        if evt.amount > 0.0:
            self.modifier_engine.dispatch_event("OnHPChange", owner_id=evt.target_name, change_value=float(evt.amount))
            self.modifier_engine.dispatch_event("OnListenHPChange", param_entity_id=evt.target_name, change_value=float(evt.amount))

    def on_sp_change(self, evt: SPChangeEvent) -> None:
        if evt.delta != 0:
            self.modifier_engine.dispatch_event(
                "OnListenBpChange",
                param_entity_id=evt.actor_name,
                change_value=float(evt.delta),
            )

    def on_spirit_despawn(self, evt: SpiritDespawnEvent) -> None:
        done_set = getattr(self, "_pre_despawn_trigger_death_done", None)
        if done_set and evt.spirit_name in done_set:
            done_set.discard(evt.spirit_name)
        elif self.modifier_engine.has_modifier(evt.spirit_name, "MMonster_W4_Griffin_00_Debuff_Avatar_Status"):
            self.modifier_engine.dispatch_event("OnTriggerDeath", owner_id=evt.spirit_name, param_entity_id=evt.spirit_name)
        elif evt.owner_name and self.modifier_engine.has_modifier(evt.owner_name, "MMonster_W4_Griffin_00_Debuff_Avatar_Status"):
            self.modifier_engine.dispatch_event("OnTriggerDeath", owner_id=evt.owner_name, param_entity_id=evt.spirit_name)
        self.modifier_engine.destroy_all_for_entity(evt.spirit_name)

    def on_enemy_defeated(self, evt: EnemyDefeatedEvent) -> None:
        killer_id = str(getattr(evt, "attacker_name", ""))
        dead_id = str(getattr(evt, "target_name", ""))
        if dead_id:
            self._entity_is_enemy.setdefault(dead_id, True)
        killer_ent = self.sim.get_entity(killer_id) if killer_id else None
        if killer_ent is not None:
            self.record_entity_team(killer_ent)
        if (
            killer_ent is not None
            and self.modifier_engine.has_modifier(killer_id, "MMonster_W4_Griffin_00_Debuff_Avatar_Status")
        ):
            self.modifier_engine.dispatch_event("OnTriggerDeath", owner_id=killer_id, param_entity_id=dead_id)
        elif killer_ent is not None and getattr(killer_ent, "is_enemy", False):
            self.modifier_engine.dispatch_event("OnTriggerDeath", owner_id=killer_id, param_entity_id=dead_id)
        else:
            if killer_ent is not None and (
                float(getattr(killer_ent, "current_hp", 0.0)) > 0.0
                or getattr(killer_ent, "is_infinite_hp", False)
            ):
                self.modifier_engine.dispatch_event("OnTriggerDeath", owner_id=killer_id, param_entity_id=dead_id)
            owner_prov = getattr(self.sim, "on_trigger_death_owner_provider", None)
            picked_owner = owner_prov(killer_id, dead_id) if callable(owner_prov) else None
            if picked_owner and self.modifier_engine.has_modifier(picked_owner, "MMonster_W4_Griffin_00_Debuff_Avatar_Status"):
                self.modifier_engine.dispatch_event("OnTriggerDeath", owner_id=picked_owner, param_entity_id=dead_id)
            else:
                for e in getattr(self.sim, "entities", ()):
                    if not getattr(e, "is_enemy", False) and getattr(e, "current_hp", 0.0) > 0.0:
                        if self.modifier_engine.has_modifier(e.name, "MMonster_W4_Griffin_00_Debuff_Avatar_Status"):
                            self.modifier_engine.dispatch_event("OnTriggerDeath", owner_id=e.name, param_entity_id=dead_id)
                            break
        self.lifecycle.defer_or_dispatch_listen_die(dead_id, killer_id=killer_id, defer_in_after_attack=True)

    def on_global_action_delay_changed(self, delta_av: float, delay_add: float) -> None:
        if delta_av <= 0.0 and delay_add <= 0.0:
            return
        self.global_action_delay += float(delay_add)
        self.modifier_engine.dispatch_event(
            "OnListenGlobalActionDelayChanged",
            change_value=float(delay_add),
            change_value2=float(self.global_action_delay),
        )
        diag_cb = getattr(self.sim, "timeline_diag_cb", None)
        if callable(diag_cb) and self.auto_use_entity_ultra_skills:
            ep_str = ", ".join(
                f"{tid}={float(getattr(self.sim.get_entity(tid), 'energy', 0.0)):.4f}/{float(getattr(self.sim.get_entity(tid), 'max_energy', 0.0)):.1f}"
                for tid in self.auto_use_entity_ultra_skills
                if self.sim.get_entity(tid) is not None
            )
            diag_cb("BE_EP", f"delay_add={delay_add:.4f} global={self.global_action_delay:.4f} {ep_str}")

    def trigger_auto_use_ultra_skills(self) -> None:
        if not self.auto_use_entity_ultra_skills:
            return
        from ..actions import ActionKind
        from ..events import ActionExecuteEvent
        from ..lifecycle import AbilityFrameSpec, emit_sim_event
        from .target_alias import ExecutionContext

        sim = self.sim
        me = self.modifier_engine
        diag_cb = getattr(sim, "timeline_diag_cb", None)
        for tid, tgt_spec in list(self.auto_use_entity_ultra_skills.items()):
            ent = sim.get_entity(tid)
            if ent is None or getattr(ent, "_in_auto_ultra", False):
                continue
            if (
                not getattr(ent, "is_enemy", False)
                and not getattr(ent, "is_battle_event", False)
                and not getattr(ent, "is_countdown", False)
                and not getattr(ent, "is_dummy", False)
                and not getattr(ent, "is_memosprite", False)
            ):
                continue
            if not getattr(ent, "is_countdown", False) and float(getattr(ent, "current_hp", 0.0)) <= 0.0:
                continue
            max_ep = float(getattr(ent, "max_energy", 0.0) or 0.0)
            cur_ep = float(getattr(ent, "energy", 0.0) or 0.0)
            if callable(diag_cb):
                dis = me.is_skill_type_disabled(tid, "Ultra")
                ctrl = me.has_behavior_flag(tid, "STAT_CTRL")
                diag_cb("AUTO_U", f"{tid} ep={cur_ep:.4f}/{max_ep:.1f} dis_ultra={dis} ctrl={ctrl}")
            if max_ep <= 0.0 or cur_ep < max_ep - 1e-6:
                continue
            if me.is_skill_type_disabled(tid, "Ultra") or me.has_behavior_flag(tid, "STAT_CTRL"):
                continue
            spec = self.entity_specs.get(tid)
            if spec is None:
                continue
            ultra_sk = None
            for sk in spec.config.get("SkillList") or ():
                if isinstance(sk, Mapping) and str(sk.get("SkillType") or "") == "Ultra":
                    ultra_sk = sk
                    break
            if ultra_sk is None:
                continue
            entry_ab = str(ultra_sk.get("EntryAbility") or "")
            if not entry_ab:
                continue
            sk_name = str(ultra_sk.get("Name") or "Skill03")
            setattr(ent, "_in_auto_ultra", True)
            try:
                ent.energy = 0.0
                me.dispatch_event("OnUltraSkillPrepare", owner_id=tid, param_entity_id=tid)
                eff_spec = tgt_spec if tgt_spec is not None else (ultra_sk.get("TargetInfo") or {"Alias": "AllEnemy"})
                exec_ctx = ExecutionContext(
                    runtime=self,
                    caster_id=tid,
                    ability_name=entry_ab,
                    modifier_owner_id=tid,
                )
                eff_tgts = tuple(self.executor._resolve_targets(eff_spec, exec_ctx))
                if not eff_tgts:
                    eff_tgts = tuple(
                        e.name for e in sim.entities
                        if getattr(e, "is_enemy", False)
                        and not getattr(e, "is_countdown", False)
                        and not getattr(e, "is_unselectable", False)
                        and float(getattr(e, "current_hp", 0.0)) > 0.0
                    )
                sim._action_seq += 1
                sim._av_batch_seq += 1
                sk_id = int(getattr(ent, "avatar_id", 0) or 0) * 100 + 1
                emit_sim_event(
                    sim,
                    ActionExecuteEvent(
                        av=round(sim.current_av, 2),
                        cycle=sim.current_cycle,
                        actor_id=tid,
                        actor_name=tid,
                        action_type=sk_name,
                        description=f"自动施放战意/支援超必杀【{sk_name}】",
                        action_kind=ActionKind.ULTIMATE,
                        skill_config_id=sk_id,
                        action_id=sim._action_seq,
                        target_ids=eff_tgts,
                    ),
                )
                self.lifecycle.run_ability_frame(
                    AbilityFrameSpec(
                        caster_id=tid,
                        ability_name=entry_ab,
                        target_ids=eff_tgts,
                        skill_target_ids=eff_tgts,
                        skill_type="Ultra",
                        attack_type="Ultra",
                        skill_name=sk_name,
                        sp_base=0.0,
                        energy_cause="",
                        emit_before_skill=True,
                        emit_listen_before_skill=True,
                        pass_skill_targets_to_before_hooks=True,
                        emit_after_skill=True,
                        emit_action_end_hooks=True,
                        emit_settle_callback=True,
                    )
                )
                director = getattr(sim, "_stage_director", None)
                if director is not None and hasattr(director, "sync_spawned_entities"):
                    director.sync_spawned_entities()
            finally:
                setattr(ent, "_in_auto_ultra", False)

    def find_common_skill(self, actor_id: str, skill_id: int) -> Optional[Tuple[str, Dict[str, Any]]]:
        """按实体名与 SkillID 查找已注册的 ConfigCommonSkillPool 技能。"""
        target_sid = int(skill_id or 0)
        if not actor_id or target_sid <= 0:
            return None
        for (tid, sk_name), info in self.common_skills.items():
            if tid == actor_id and int(info.get("skill_id") or 0) == target_sid:
                return sk_name, info
        return None

    def can_cast_common_skill(self, actor_id: str, skill_id: int) -> bool:
        """检查绑定共通技能当前是否存活且满足全部 UsableConditions。"""
        ent = self.sim.get_entity(actor_id)
        if ent is None or (
            float(getattr(ent, "current_hp", 0.0)) <= 0.0
            and not getattr(ent, "is_infinite_hp", False)
        ):
            return False
        found = self.find_common_skill(actor_id, skill_id)
        if found is None:
            return False
        sk_name, info = found
        return self.executor._is_common_skill_usable(actor_id, sk_name, info)

    def cast_common_skill(self, actor_id: str, skill_id: int) -> bool:
        """手动/回放施放已注册的绑定共通技能，并在安全边界排空派生调度。"""
        found = self.find_common_skill(actor_id, skill_id)
        if found is None:
            return False
        sk_name, info = found
        if not self.executor._execute_common_skill(actor_id, sk_name, info, require_auto_bound=False):
            return False
        sched = getattr(self.sim, "scheduler", None)
        if sched is not None and sched.can_auto_drain():
            sched.drain()
        return True


def ensure_vm_runtime(sim: Any, *, loader: Optional[GameDataLoader] = None, strict: bool = True) -> VMRuntime:
    rt = getattr(sim, "vm_runtime", None)
    if rt is None:
        rt = VMRuntime(sim, loader=loader, strict=strict)
        sim.vm_runtime = rt
    return rt


class ConfigAbilityKitAdapter(KitHandler):
    """基于官方 ConfigAbility VM 的通用角色/忆灵 KitHandler 适配器。"""

    def __init__(
        self,
        owner_id: str,
        avatar_or_servant_id: int,
        port: Any = None,
        *,
        eidolon: int = 0,
        skill_levels: Optional[Mapping[str, int]] = None,
        runtime: Optional[VMRuntime] = None,
        loader: Optional[GameDataLoader] = None,
        is_servant: bool = False,
        enhanced: bool = False,
        disabled_traces: Optional[Sequence[str]] = None,
    ) -> None:
        super().__init__(owner_id, port, eidolon=eidolon, skill_levels=(dict(skill_levels) if skill_levels is not None else None))
        self.unit_id = int(avatar_or_servant_id)
        self.is_servant = is_servant
        self.enhanced = bool(enhanced)
        self._runtime = runtime
        self._loader = loader or (runtime.loader if runtime else GameDataLoader())
        if is_servant:
            self.spec = self._loader.load_servant(self.unit_id, eidolon=eidolon, trained_levels=skill_levels)
        else:
            load_kwargs: Dict[str, Any] = {
                "eidolon": eidolon,
                "trained_levels": skill_levels,
                "enhanced": self.enhanced,
            }
            if disabled_traces:
                load_kwargs["disabled_traces"] = disabled_traces
            self.spec = self._loader.load_character(self.unit_id, **load_kwargs)
        self.is_player_controlled: bool = bool(self.spec.config.get("IsPlayerControlled", False))
        self._skill_abilities: Dict[str, List[str]] = {
            item.get("Skill", ""): list(item.get("AbilityList", []))
            for item in self.spec.config.get("SkillAbilityList", [])
        }
        self._skill_entries: Dict[str, str] = {
            item.get("Name", ""): item.get("EntryAbility", "")
            for item in self.spec.config.get("SkillList", [])
            if isinstance(item, dict) and item.get("Name")
        }
        self._skill_target_infos: Dict[str, Dict[str, Any]] = {
            item.get("Name", ""): dict(item.get("TargetInfo") or {})
            for item in self.spec.config.get("SkillList", [])
            if isinstance(item, dict) and item.get("Name")
        }
        self._hold_turn_skills: set[str] = {
            item.get("Name", "")
            for item in self.spec.config.get("SkillList", [])
            if isinstance(item, dict)
            and item.get("Name")
            and "FakeSkillConfig" in item
        }
        self._registered = False
        self._passives_triggered = False

    def _rt(self) -> VMRuntime:
        if self._runtime is not None:
            return self._runtime
        sim = getattr(self.port, "sim", None)
        if sim is None:
            raise RuntimeError("ConfigAbilityKitAdapter 需要绑定到 TurnSimulator")
        self._runtime = ensure_vm_runtime(sim, loader=self._loader)
        return self._runtime

    def _ensure_registered(self, *, trigger_passives: bool = True) -> VMRuntime:
        rt = self._rt()
        if not self._registered:
            self._registered = True
            rt.register_character(self.owner_id, self.spec)
        if trigger_passives and not self._passives_triggered:
            self._passives_triggered = True
            seen_init: set[str] = set()
            # 官方引擎按 ability_use_id 先挂载 SkillTree/Rank 行迹与星魂能力，再挂载角色自身 PassiveSkill
            for ab_name in getattr(self.spec, "extra_passive_abilities", ()):
                if ab_name and ab_name not in seen_init:
                    seen_init.add(ab_name)
                    rt.trigger_ability(caster_id=self.owner_id, ability_name=ab_name, target_ids=(self.owner_id,))
            for ab_name in self.spec.config.get("AbilityList", []):
                if "PassiveSkill" in ab_name and ab_name not in seen_init:
                    seen_init.add(ab_name)
                    rt.trigger_ability(caster_id=self.owner_id, ability_name=ab_name, target_ids=(self.owner_id,))
            for sk, ab_list in self._skill_abilities.items():
                if sk.startswith("SkillP"):
                    entry_ab = self._skill_entries.get(sk, "")
                    candidates = [entry_ab] if entry_ab else [
                        a for a in ab_list
                        if ("Passive" in a or "BattleCry" in a or "DeathRattle" in a)
                        and not any(bad in a for bad in ("Insert", "Resummon", "Camera"))
                    ]
                    for ab_name in candidates:
                        if ab_name and ab_name not in seen_init:
                            seen_init.add(ab_name)
                            rt.trigger_ability(caster_id=self.owner_id, ability_name=ab_name, target_ids=(self.owner_id,))
            for sk_cfg in self.spec.config.get("SkillList", ()):
                if not isinstance(sk_cfg, Mapping):
                    continue
                if sk_cfg.get("SkillType") == "Passive" or sk_cfg.get("UseType") == "Passive":
                    ab_name = str(sk_cfg.get("EntryAbility") or "")
                    if ab_name and ab_name not in seen_init:
                        seen_init.add(ab_name)
                        rt.trigger_ability(caster_id=self.owner_id, ability_name=ab_name, target_ids=(self.owner_id,))
        return rt

    def _has_runtime_modifier(self, mod_name: str) -> bool:
        rt = self._runtime
        if rt is None and self.port and getattr(self.port, "sim", None) is not None:
            rt = getattr(self.port.sim, "vm_runtime", None)
        return bool(rt is not None and rt.modifier_engine.has_modifier(self.owner_id, mod_name))

    def _resolve_control_skill_key(self, ctrl_type: str, default_key: str) -> str:
        rt = self._runtime or (getattr(self.port.sim, "vm_runtime", None) if (self.port and getattr(self.port, "sim", None)) else None)
        if rt is not None:
            if self.is_servant and ctrl_type == "ControlSkill01":
                cur_turn = getattr(rt.sim, "_current_turn_entity", None)
                if cur_turn is not None and getattr(cur_turn, "name", None) == self.owner_id:
                    snap = rt.turn_control_skill_snapshot.get(self.owner_id)
                    if snap and snap in self._skill_abilities:
                        return snap
            mapped = rt.control_skill_mapping.get((self.owner_id, ctrl_type))
            if mapped and mapped in self._skill_abilities and (self.owner_id, mapped) not in rt.common_skills:
                return mapped
        return default_key

    def _has_servant_skill02(self) -> bool:
        """检查当前忆灵是否配置或映射了 Skill02 / ControlSkill02。"""
        if not self.is_servant:
            return False
        if "Skill02" in self._skill_abilities:
            return True
        rt = self._runtime or (
            getattr(self.port.sim, "vm_runtime", None)
            if (self.port and getattr(self.port, "sim", None))
            else None
        )
        if rt is not None:
            mapped = rt.control_skill_mapping.get((self.owner_id, "ControlSkill02"))
            if mapped and mapped in self._skill_abilities and (self.owner_id, mapped) not in rt.common_skills:
                return True
        return False

    def _resolve_skill_row(self, sk_key: str) -> Optional[Dict[str, Any]]:
        if self.is_servant:
            self._loader._ensure_servants()
            self._loader._ensure_servant_skills()
            sv = self._loader._servants.get(self.unit_id, {})
            for sid in sv.get("SkillIDList", []):
                row = self._loader._servant_skills.get((int(sid), 1))
                if row and row.get("SkillTriggerKey") == sk_key:
                    return row
            return None
        self._loader._ensure_avatar_skills()
        av = self._loader.get_avatar_config(self.unit_id, enhanced=self.enhanced)
        for sid in av.get("SkillList", []):
            row = self._loader._avatar_skills.get((int(sid), 1))
            if row and row.get("SkillTriggerKey") == sk_key:
                return row
        return None

    def _resolve_skill_id(self, sk_key: str, fallback_slot: int) -> int:
        row = self._resolve_skill_row(sk_key)
        if row and row.get("SkillID"):
            return int(row["SkillID"])
        return self.unit_id * 100 + fallback_slot

    def _resolve_target_mode(self, sk_key: str, default: TargetMode) -> TargetMode:
        info = self._skill_target_infos.get(sk_key) or {}
        tt = str(info.get("TargetType", ""))
        sub = str(info.get("SubTargetType", ""))
        if tt == "EnemySelect":
            return TargetMode.BLAST if sub == "TargetAdjoinEntity" else TargetMode.SINGLE_ENEMY
        if tt == "AllEnemy":
            return TargetMode.ALL_ENEMIES
        if tt == "Caster":
            return TargetMode.SELF
        if tt == "AllTeamMember":
            return TargetMode.ALL_ALLIES
        if tt == "FriendSelect":
            return TargetMode.SINGLE_ALLY
        return default

    def _resolve_sp_cost(self, sk_key: str, default_sp: int = 0) -> ResourceCost:
        if self.is_servant:
            if self.unit_id == 11512 and sk_key == "Skill01":
                return ResourceCost(sp=-1)
            return ResourceCost(sp=0)
        sp_val = default_sp
        row = self._resolve_skill_row(sk_key)
        if row is not None:
            bp_need = row.get("BPNeed")
            bp_add = row.get("BPAdd")
            if isinstance(bp_need, dict) and float(bp_need.get("Value", 0.0)) > 0:
                sp_val = int(round(float(bp_need["Value"])))
            elif isinstance(bp_add, dict) and float(bp_add.get("Value", 0.0)) > 0:
                sp_val = -int(round(float(bp_add["Value"])))
            elif isinstance(bp_need, dict) and float(bp_need.get("Value", 0.0)) < 0 and not row.get("HideInUI", False):
                sp_val = int(round(float(bp_need["Value"])))
            else:
                sp_val = 0
        rt = self._runtime or (
            getattr(self.port.sim, "vm_runtime", None)
            if (self.port and getattr(self.port, "sim", None))
            else None
        )
        if rt is not None and sp_val > 0:
            for ov in rt.skill_property_overrides.get(self.owner_id, ()):
                if ov.get("PropertyType") == "BPNeed" and (
                    not ov.get("SkillName") or ov.get("SkillName") == sk_key
                ):
                    op = str(ov.get("OperatorType", "Set"))
                    if op == "Unset":
                        continue
                    val = float(ov.get("Value", 0.0))
                    if op == "Mul":
                        sp_val = int(round(sp_val * val))
                    elif op == "Add":
                        sp_val = int(round(sp_val + val))
                    else:
                        sp_val = int(round(val))
        return ResourceCost(sp=sp_val)

    def ultimate_energy_cost(self, entity: Any) -> float:
        """返回角色施放终结技实际消耗的能量（优先读取 Skill03/ControlSkill03 的 SPNeed）。"""
        max_ep = float(getattr(entity, "max_energy", 120.0) or 0.0)
        if self.is_servant or max_ep <= 0.0:
            return max_ep
        sk_key = self._resolve_control_skill_key("ControlSkill03", "Skill03")
        row = self._resolve_skill_row(sk_key)
        if row is not None and isinstance(row.get("SPNeed"), dict):
            val = float(row["SPNeed"].get("Value", 0.0) or 0.0)
            if val > 0.0:
                return min(max_ep, val)
        return max_ep

    def ultimate_energy_required(self, entity: Any) -> float:
        """返回施放终结技所需的门槛能量（取 SPNeed 与动态 SpecialSPNeed 的较大值）。"""
        cost = self.ultimate_energy_cost(entity)
        if self.is_servant or cost <= 0.0:
            return cost
        rt = self._runtime or (
            getattr(self.port.sim, "vm_runtime", None)
            if (self.port and getattr(self.port, "sim", None))
            else None
        )
        if rt is not None:
            dyn_need = float(rt.get_dynamic_value(self.owner_id, dotnet_hash("SpecialSPNeed")) or 0.0)
            if dyn_need > 0.0:
                return max(cost, dyn_need)
        return cost

    def can_cast_ultimate(self, entity: Any) -> bool:
        req = self.ultimate_energy_required(entity)
        return req > 0.0 and float(getattr(entity, "energy", 0.0)) >= (req - 1e-4)

    def consume_ultimate_cost(self, entity: Any) -> bool:
        if not self.can_cast_ultimate(entity):
            return False
        cost = self.ultimate_energy_cost(entity)
        max_ep = float(getattr(entity, "max_energy", 0.0) or 0.0)
        old_ep = float(getattr(entity, "energy", 0.0))
        if self.spec.uses_special_sp and 0.0 < cost < max_ep - 1e-6:
            entity.energy = max(0.0, old_ep - cost)
            rt = self._runtime or (
                getattr(self.port.sim, "vm_runtime", None)
                if (self.port and getattr(self.port, "sim", None))
                else None
            )
            if rt is not None:
                rt.modifier_engine.record_property_delta(
                    self.owner_id,
                    "CurrentSpecialSP",
                    raw_delta=float(entity.energy) - old_ep,
                    clamped_add=0.0,
                    was_clamped=False,
                )
                if rt.modifier_engine._apc_defer_depth > 0:
                    rt.modifier_engine._dirty_apc_entities.add(self.owner_id)
                else:
                    rt.modifier_engine.check_property_changes(self.owner_id)
            return True
        entity.energy = 0.0
        return True

    def definition(self, kind: ActionKind) -> AbilityDefinition:
        if self.is_servant:
            if kind == ActionKind.SKILL and self._has_servant_skill02():
                sk_key = self._resolve_control_skill_key("ControlSkill02", "Skill02")
                sk_id = self._resolve_skill_id(sk_key, 2)
                cost = self._resolve_sp_cost(sk_key, 0)
                t_mode = self._resolve_target_mode(sk_key, TargetMode.SINGLE_ALLY)
                return AbilityDefinition(kind=kind, name="忆灵技", target_mode=t_mode, cost=cost, is_auto=False, skill_id=sk_id)
            if kind in (ActionKind.BASIC, ActionKind.SKILL, ActionKind.MEMOSPRITE_SKILL):
                sk_key = self._resolve_control_skill_key("ControlSkill01", "Skill01")
                sk_id = self._resolve_skill_id(sk_key, 7 if sk_key == "Skill11" else 1)
                cost = self._resolve_sp_cost(sk_key, 0)
                name = "忆灵爆发" if sk_key == "Skill11" else "忆灵技"
                return AbilityDefinition(kind=kind, name=name, target_mode=TargetMode.ALL_ENEMIES, cost=cost, is_auto=True, skill_id=sk_id)
            return AbilityDefinition(kind=kind, name=str(kind.name), target_mode=TargetMode.ALL_ENEMIES, cost=ResourceCost(sp=0), is_auto=True)

        if kind == ActionKind.BASIC:
            sk_key = self._resolve_control_skill_key("ControlSkill01", "Skill01")
            sk_id = self._resolve_skill_id(sk_key, 1)
            return AbilityDefinition(
                kind=kind,
                name="普攻",
                target_mode=self._resolve_target_mode(sk_key, TargetMode.SINGLE_ENEMY),
                cost=self._resolve_sp_cost(sk_key, -1),
                skill_id=sk_id,
            )
        if kind == ActionKind.SKILL:
            sk_key = self._resolve_control_skill_key("ControlSkill02", "Skill02")
            sk_id = self._resolve_skill_id(sk_key, 9 if sk_key == "Skill21" else 2)
            return AbilityDefinition(
                kind=kind,
                name="战技",
                target_mode=self._resolve_target_mode(sk_key, TargetMode.ALL_ALLIES),
                cost=self._resolve_sp_cost(sk_key, 1),
                skill_id=sk_id,
            )
        if kind == ActionKind.ULTIMATE:
            sk_key = self._resolve_control_skill_key("ControlSkill03", "Skill03")
            sk_id = self._resolve_skill_id(sk_key, 3)
            return AbilityDefinition(
                kind=kind,
                name="终结技",
                target_mode=self._resolve_target_mode(sk_key, TargetMode.ALL_ALLIES),
                cost=ResourceCost(),
                skill_id=sk_id,
            )
        if kind == ActionKind.TECHNIQUE:
            sk_id = self._resolve_skill_id("SkillMaze", 7)
            return AbilityDefinition(kind=kind, name="秘技", target_mode=TargetMode.SELF, priority=1, skill_id=sk_id)
        if kind == ActionKind.FOLLOW_UP:
            if any("Insert" in a for a in self._skill_abilities.get("SkillP01", [])):
                sk_id = self._resolve_skill_id("SkillP01", 4)
                return AbilityDefinition(kind=kind, name="追击", target_mode=TargetMode.ALL_ENEMIES, cost=ResourceCost(), skill_id=sk_id)
            return None  # type: ignore[return-value]
        if kind == ActionKind.MEMOSPRITE_SKILL:
            return AbilityDefinition(kind=kind, name="忆灵技", target_mode=TargetMode.ALL_ENEMIES, cost=ResourceCost())
        return AbilityDefinition(kind=kind, name=str(kind.name), target_mode=TargetMode.SINGLE_ENEMY)

    def use_technique(self) -> None:
        rt = self._ensure_registered(trigger_passives=False)
        entry_ab = self._skill_entries.get("SkillMaze", "")
        ab_list = [entry_ab] if entry_ab else list(self._skill_abilities.get("SkillMaze", []))
        for ab_name in ab_list:
            if ab_name:
                rt.trigger_ability(caster_id=self.owner_id, ability_name=ab_name, target_ids=(self.owner_id,), current_skill_type="Maze")

    def on_battle_start(self) -> None:
        self._ensure_registered()

    def execute(self, ctx: ActionContext) -> None:
        rt = self._ensure_registered()
        if self.is_servant:
            if ctx.kind == ActionKind.SKILL and self._has_servant_skill02():
                sk_key = self._resolve_control_skill_key("ControlSkill02", "Skill02")
                sk_type = "Servant"
            elif ctx.kind in (ActionKind.BASIC, ActionKind.SKILL, ActionKind.MEMOSPRITE_SKILL):
                sk_key = self._resolve_control_skill_key("ControlSkill01", "Skill01")
                sk_type = "Servant"
            else:
                sk_key, sk_type = ("Skill01", "Servant")
        else:
            sk_map = {
                ActionKind.BASIC: ("ControlSkill01", "Skill01", "Normal"),
                ActionKind.SKILL: ("ControlSkill02", "Skill02", "BPSkill"),
                ActionKind.ULTIMATE: ("ControlSkill03", "Skill03", "Ultra"),
                ActionKind.MEMOSPRITE_SKILL: ("ControlSkill01", "Skill01", "Servant"),
            }
            ctrl_t, def_key, sk_type = sk_map.get(ctx.kind, ("ControlSkill01", "Skill01", "Normal"))
            sk_key = self._resolve_control_skill_key(ctrl_t, def_key)
            if ctx.kind in (ActionKind.BASIC, ActionKind.SKILL):
                rt.sim.scheduler.continuous_action_hold = (sk_key in self._hold_turn_skills)

        ab_list = self._skill_abilities.get(sk_key, [])
        if self.owner_id in rt.skill_property_overrides:
            rt.skill_property_overrides[self.owner_id] = [
                ov
                for ov in rt.skill_property_overrides[self.owner_id]
                if ov.get("Persistent") or (ov.get("SkillName") and ov.get("SkillName") != sk_key)
            ]
            if not rt.skill_property_overrides[self.owner_id]:
                rt.skill_property_overrides.pop(self.owner_id, None)
        t_info = self._skill_target_infos.get(sk_key) or {}
        t_type = str(t_info.get("TargetType", ""))
        if t_type == "EnemySelect":
            picked_ents = [
                e for e in rt.sim.entities
                if getattr(e, "is_enemy", False)
                and not getattr(e, "is_countdown", False)
                and not getattr(e, "is_unselectable", False)
                and float(getattr(e, "current_hp", 0.0)) > 0.0
            ]
            chosen_ent = None
            explicit_ult_targets: Tuple[str, ...] = ()
            if ctx.kind == ActionKind.ULTIMATE and ctx.target_ids:
                picked_names = {e.name for e in picked_ents}
                norm_ctx_tids = tuple(
                    getattr(rt.sim.get_entity(tid), "name", tid) for tid in ctx.target_ids
                )
                alive_ctx_tids = tuple(tid for tid in norm_ctx_tids if tid in picked_names)
                if alive_ctx_tids:
                    explicit_ult_targets = alive_ctx_tids[:1]
            if explicit_ult_targets:
                eff_targets = explicit_ult_targets
            else:
                tp = getattr(rt.sim, "target_provider", None)
                if tp is not None and picked_ents and sk_key not in self._hold_turn_skills:
                    actor_ent = rt.sim.get_entity(self.owner_id)
                    if actor_ent is not None:
                        chosen_ent = tp(actor_ent, picked_ents, 0)
                if chosen_ent is not None and chosen_ent in picked_ents:
                    eff_targets = (chosen_ent.name,)
                elif ctx.target_ids:
                    norm_ctx_tids = tuple(
                        getattr(rt.sim.get_entity(tid), "name", tid) for tid in ctx.target_ids
                    )
                    if str(t_info.get("SubTargetType", "")) == "TargetAdjoinEntity" and len(norm_ctx_tids) >= 2:
                        pos_map = {e.name: idx for idx, e in enumerate(picked_ents)}
                        valid_tids = [tid for tid in norm_ctx_tids if tid in pos_map]
                        valid_tids.sort(key=lambda tid: pos_map[tid])
                        if len(valid_tids) == 3:
                            eff_targets = (valid_tids[1],)
                        elif len(valid_tids) == 2:
                            if pos_map[valid_tids[0]] == 0:
                                eff_targets = (valid_tids[0],)
                            elif pos_map[valid_tids[1]] == len(picked_ents) - 1:
                                eff_targets = (valid_tids[1],)
                            else:
                                eff_targets = (norm_ctx_tids[0],)
                        else:
                            eff_targets = norm_ctx_tids[:1]
                    else:
                        eff_targets = norm_ctx_tids[:1]
                else:
                    chosen_ent = max(
                        picked_ents,
                        key=lambda e: (
                            bool(getattr(e, "is_boss", False)),
                            float(getattr(e, "max_hp", 0.0)),
                            float(getattr(e, "current_hp", 0.0)),
                        ),
                    ) if picked_ents else None
                    eff_targets = (chosen_ent.name,) if chosen_ent is not None else ()
        elif t_type == "FriendSelect" and ctx.target_ids:
            eff_targets = ctx.target_ids[:1]
            diag_cb_fs = getattr(rt.sim, "timeline_diag_cb", None)
            if callable(diag_cb_fs):
                diag_cb_fs("FSEL", f"{self.owner_id} sk={sk_key} src=ctx targets={eff_targets}")
        elif t_type == "FriendSelect" and not ctx.target_ids:
            avoid_self = bool(t_info.get("AvoidSelf", False))
            forbid_sv = str(t_info.get("AllowFriendServant", "")) == "Forbidden"
            picked: List[str] = []
            t_filter = t_info.get("TargetFilter")
            if isinstance(t_filter, dict):
                entry_ab_fs = self._skill_entries.get(sk_key, "")
                filt_ab = entry_ab_fs or (ab_list[0] if ab_list else "")
                raw_picked = rt.executor._resolve_targets(
                    t_filter,
                    ExecutionContext(runtime=rt, caster_id=self.owner_id, ability_name=filt_ab),
                )
                for tid_fs in raw_picked:
                    cand_ent = rt.sim.get_entity(tid_fs)
                    if (
                        cand_ent is not None
                        and not getattr(cand_ent, "is_countdown", False)
                        and (float(getattr(cand_ent, "current_hp", 0.0)) > 0.0 or getattr(cand_ent, "is_infinite_hp", False))
                        and (not avoid_self or cand_ent.name != self.owner_id)
                        and (not forbid_sv or not getattr(cand_ent, "is_memosprite", False))
                    ):
                        picked.append(cand_ent.name)
            if not picked:
                picked = [
                    e.name for e in rt.sim.entities
                    if not getattr(e, "is_enemy", False)
                    and not getattr(e, "is_countdown", False)
                    and float(getattr(e, "current_hp", 0.0)) > 0.0
                    and (not avoid_self or e.name != self.owner_id)
                    and (not forbid_sv or not getattr(e, "is_memosprite", False))
                ]
            if len(picked) > 1:
                fs_prov = getattr(rt.sim, "friend_select_provider", None)
                if callable(fs_prov):
                    sk_id_fs = self._resolve_skill_id(sk_key, 2 if sk_key == "Skill02" else 1)
                    chosen_fs = fs_prov(self.owner_id, sk_id_fs, list(picked))
                    eff_targets = (chosen_fs,) if chosen_fs in picked else (picked[0],)
                else:
                    eff_targets = (picked[0],)
            else:
                eff_targets = (picked[0],) if picked else ((self.owner_id,) if not avoid_self else ())
            diag_cb_fs = getattr(rt.sim, "timeline_diag_cb", None)
            if callable(diag_cb_fs):
                diag_cb_fs("FSEL", f"{self.owner_id} sk={sk_key} src=prov targets={eff_targets} picked={picked}")
        elif t_type == "AllEnemy":
            eff_targets = tuple(
                e.name
                for e in sorted(
                    (
                        e
                        for e in rt.sim.entities
                        if getattr(e, "is_enemy", False)
                        and not getattr(e, "is_countdown", False)
                        and not getattr(e, "is_unselectable", False)
                        and float(getattr(e, "current_hp", 0.0)) > 0.0
                    ),
                    key=lambda x: getattr(x, "_spawn_seq", 0),
                )
            )
        elif t_type == "AllTeamMember" and not ctx.target_ids:
            eff_targets = tuple(
                e.name for e in rt.sim.entities
                if not getattr(e, "is_enemy", False)
                and not getattr(e, "is_countdown", False)
                and not getattr(e, "is_unselectable", False)
                and float(getattr(e, "current_hp", 0.0)) > 0.0
            )
        elif t_type == "Caster" and not ctx.target_ids:
            eff_targets = (self.owner_id,)
        else:
            eff_targets = ctx.target_ids

        # 读取官方 ExcelOutput SPBase 能量基数
        row = self._resolve_skill_row(sk_key)
        sp_obj = (row.get("SPBase") or {}) if row else {}
        base_en = float(sp_obj.get("Value", 0.0)) if isinstance(sp_obj, dict) else 0.0

        on_tgts = getattr(rt.sim, "_on_action_targets_resolved", None)
        if callable(on_tgts):
            cur_aid = int(getattr(ctx, "action_id", 0) or getattr(rt.sim, "_action_seq", 0) or 0)
            row_eff = str(row.get("SkillEffect") or "") if isinstance(row, Mapping) else ""
            on_tgts(
                cur_aid,
                tuple(eff_targets),
                str(t_type or ""),
                str(t_info.get("SubTargetType") or ""),
                row_eff,
            )

        # 只执行 Phase01/Phase02（跳过 _Camera）
        entry_ab = self._skill_entries.get(sk_key, "")
        entry = [entry_ab] if (entry_ab and not entry_ab.endswith("_Camera")) else (
            [a for a in ab_list if a.endswith("_Phase01")] or [a for a in ab_list if not a.endswith("_Camera")]
        )
        rt.lifecycle.run_ability_frame(
            AbilityFrameSpec(
                caster_id=self.owner_id,
                ability_name=(entry[0] if entry else ""),
                target_ids=eff_targets,
                skill_target_ids=eff_targets,
                skill_type=sk_type,
                attack_type=sk_type,
                skill_name=sk_key,
                sp_base=base_en,
                energy_cause=f"技能回能 {sk_key}",
                emit_ultra_prepare=(ctx.kind == ActionKind.ULTIMATE),
                emit_before_skill=True,
                emit_listen_before_skill=True,
                pass_skill_targets_to_before_hooks=True,
            )
        )


class ConfigAbilityRelicAdapter(RelicSetHandler):
    """基于官方 ConfigAbility VM 的遗器处理器。"""

    def __init__(self, owner_id: str, set_id: int, port: Any = None, *, pieces: int = 4, spec: Any = None) -> None:
        super().__init__(owner_id, port, pieces=pieces, spec=spec)
        self.set_id = int(set_id)
        self._battle_started: bool = False

    def on_battle_start(self) -> None:
        if self._battle_started:
            return
        if not self.port or not hasattr(self.port, "sim"):
            return
        self._battle_started = True
        rt = ensure_vm_runtime(self.port.sim)
        res = rt.loader.get_relic_ability(self.set_id, self.pieces)
        if res is None:
            return
        ab, dyn = res
        rt.register_equip_ability(self.owner_id, ab["Name"], dyn)
        rt.trigger_ability(caster_id=self.owner_id, ability_name=ab["Name"], target_ids=(self.owner_id,))


class ConfigAbilityLightConeAdapter(LightConeHandler):
    """基于官方 ConfigAbility VM 的光锥处理器。"""

    def __init__(self, owner_id: str, equip_id: int, port: Any = None, *, superimposition: int = 1, spec: Any = None) -> None:
        super().__init__(owner_id, port, superimposition=superimposition, spec=spec)
        self.equip_id = int(equip_id)
        self._battle_started: bool = False

    def on_battle_start(self) -> None:
        if self._battle_started:
            return
        if not self.port or not hasattr(self.port, "sim"):
            return
        self._battle_started = True
        rt = ensure_vm_runtime(self.port.sim)
        owner_spec = rt.entity_specs.get(self.owner_id)
        if owner_spec is not None and not owner_spec.is_servant and int(owner_spec.unit_id or 0) > 0:
            rt.loader._ensure_equipments()
            eq_row = (rt.loader._equipments or {}).get(int(self.equip_id))
            eq_path = str((eq_row or {}).get("AvatarBaseType") or "")
            av_row = rt.loader.get_avatar_config(
                int(owner_spec.unit_id),
                enhanced=getattr(owner_spec, "enhanced", False),
            )
            av_path = str((av_row or {}).get("AvatarBaseType") or "")
            if eq_path and av_path and eq_path != av_path:
                return
        res = rt.loader.get_equipment_ability(self.equip_id, self.superimposition)
        if res is None:
            return
        ab, dyn = res
        rt.register_equip_ability(self.owner_id, ab["Name"], dyn)
        rt.trigger_ability(caster_id=self.owner_id, ability_name=ab["Name"], target_ids=(self.owner_id,))
