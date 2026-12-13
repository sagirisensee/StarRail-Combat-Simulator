"""官方 TargetAlias / TargetType 组合表达式求值器。

支持官方配置中的全部集合组合语法：
- 原子锚点：`Caster`, `ModifierOwnerEntity`, `CasterSummoner`, `CasterServant`, `ParamEntity`, `ParamEntity2`,
  `AbilityTargetEntity`, `AbilityTargetAdjoinEntity`, `AbilityTargetGroup`, `SkillTargetEntityList`,
  `ParamEntitySkillTargetEntityList`, `AttackTargetList`, `CurrentTurnOwnerEntity`, `CurrentAimAtTarget`,
  `AllLightTeam`, `AllTeamMember`, `AllLightTeamWithAllLightTeamUnselectable`, `AllEnemy`, `AllDarkTeam`,
  `AllDarkTeamWithAllDarkTeamUnselectable`, `ServantEntityList`, `LightTeamCenter`, `DarkTeamCenter`, `AllTeamCenter`,
  `LeftToRightLightTeamTarget`, `LevelEntity`, 以及动态注册的 Partner 别名 (如 `RobinS_Partner02`)；
- 集合运算：`A + B`（保序去重并集）、`A - B`（集合差）；
- 链式修饰符：`.GetServant`, `.GetSummoner`, `.RemoveBattleEvent`, `.RemoveServant`,
  `.WithBattleEvent`, `.GetActualOwner`, `.GetDummyCharacter`。
"""
from __future__ import annotations

from functools import lru_cache
import re
from dataclasses import dataclass, field
from typing import Any, Dict, List, Mapping, Optional, Sequence, Tuple


@dataclass(slots=True)
class ExecutionContext:
    """一次 Ability / Modifier 回调或 Task 执行的运行时上下文。"""
    runtime: Any
    caster_id: str
    ability_name: str = ""
    modifier_owner_id: Optional[str] = None
    modifier_instance: Optional[Any] = None
    ability_target_ids: Tuple[str, ...] = ()
    skill_target_ids: Tuple[str, ...] = ()
    attack_target_ids: Tuple[str, ...] = ()
    param_entity_id: Optional[str] = None
    param_entity2_id: Optional[str] = None
    param_skill_targets: Tuple[str, ...] = ()
    template_param_targets: Tuple[str, ...] = ()
    template_param_target_spec: Optional[Any] = None
    template_param_parent_ctx: Optional["ExecutionContext"] = None
    local_dynamics: Dict[int, float] = field(default_factory=dict)
    damage_data: Optional[Dict[str, Any]] = None
    heal_data: Optional[Dict[str, Any]] = None
    callback_modifier_name: str = ""
    callback_behavior_flags: Tuple[str, ...] = ()
    callback_status_type: str = ""
    change_value: float = 0.0
    change_value2: float = 0.0
    param_flags: Tuple[str, ...] = ()
    current_skill_type: str = ""
    current_attack_type: str = ""
    template_dynamics: Optional[Dict[int, float]] = None
    callback_modifier_instance: Optional[Any] = None
    custom_strings: Dict[str, str] = field(default_factory=dict)
    template_param_sequences: Mapping[str, Any] = field(default_factory=dict)
    param_strings: Tuple[str, ...] = ()
    change_reason: str = ""
    custom_event_type: Tuple[int, int] = (0, 0)
    change_raw_delta: float = 0.0
    change_clamped_add: float = 0.0
    attack_attacker_id: Optional[str] = None
    param_entity_stack: Tuple[Optional[str], ...] = ()
    _set_delay_zero_batch: Optional[List[str]] = None
    _set_delay_zero_prev_av: Optional[Dict[str, float]] = None

    def clone(self, **overrides: Any) -> "ExecutionContext":
        cloned = object.__new__(ExecutionContext)
        cloned.runtime = self.runtime
        cloned.caster_id = self.caster_id
        cloned.ability_name = self.ability_name
        cloned.modifier_owner_id = self.modifier_owner_id
        cloned.modifier_instance = self.modifier_instance
        cloned.ability_target_ids = self.ability_target_ids
        cloned.skill_target_ids = self.skill_target_ids
        cloned.attack_target_ids = self.attack_target_ids
        cloned.param_entity_id = self.param_entity_id
        cloned.param_entity2_id = self.param_entity2_id
        cloned.param_skill_targets = self.param_skill_targets
        cloned.template_param_targets = self.template_param_targets
        cloned.template_param_target_spec = self.template_param_target_spec
        cloned.template_param_parent_ctx = self.template_param_parent_ctx
        cloned.local_dynamics = dict(self.local_dynamics) if self.local_dynamics else {}
        cloned.damage_data = self.damage_data
        cloned.heal_data = self.heal_data
        cloned.callback_modifier_name = self.callback_modifier_name
        cloned.callback_behavior_flags = self.callback_behavior_flags
        cloned.callback_status_type = self.callback_status_type
        cloned.change_value = self.change_value
        cloned.change_value2 = self.change_value2
        cloned.param_flags = self.param_flags
        cloned.current_skill_type = self.current_skill_type
        cloned.current_attack_type = self.current_attack_type
        cloned.template_dynamics = self.template_dynamics
        cloned.callback_modifier_instance = self.callback_modifier_instance
        cloned.custom_strings = dict(self.custom_strings) if self.custom_strings else {}
        cloned.template_param_sequences = self.template_param_sequences
        cloned.param_strings = self.param_strings
        cloned.change_reason = self.change_reason
        cloned.custom_event_type = self.custom_event_type
        cloned.change_raw_delta = self.change_raw_delta
        cloned.change_clamped_add = self.change_clamped_add
        cloned.attack_attacker_id = self.attack_attacker_id
        cloned._set_delay_zero_batch = self._set_delay_zero_batch
        cloned._set_delay_zero_prev_av = self._set_delay_zero_prev_av
        if "param_entity_id" in overrides and "param_entity_stack" not in overrides:
            cloned.param_entity_stack = self.param_entity_stack + (self.param_entity_id,)
        else:
            cloned.param_entity_stack = self.param_entity_stack
        if overrides:
            for key, val in overrides.items():
                setattr(cloned, key, val)
        return cloned


def _dedup_preserve(items: Sequence[str]) -> List[str]:
    n = len(items)
    if n == 0:
        return []
    if n == 1:
        x = items[0]
        return [x] if x else []
    seen = set()
    out: List[str] = []
    for x in items:
        if x and x not in seen:
            seen.add(x)
            out.append(x)
    return out


def _is_alive_entity(sim: Any, ent: Any) -> bool:
    if ent is None or getattr(ent, "_vm_limbo_pending", False):
        return False
    return bool(
        getattr(ent, "current_hp", 0.0) > 0
        or getattr(ent, "is_infinite_hp", False)
        or getattr(ent, "_in_deathrattle_limbo", False)
        or getattr(ent, "_in_servant_init", False)
    )


def _is_battle_event(ent: Any) -> bool:
    return bool(getattr(ent, "is_countdown", False) or getattr(ent, "is_battle_event", False))


def _is_unselectable_for_ctx(sim: Any, ent: Any, ctx: Optional[ExecutionContext] = None) -> bool:
    """判断目标相对当前执行上下文观测方是否处于全局、离场或分阵营不可选中状态。"""
    if ent is None:
        return False
    if (
        getattr(ent, "is_unselectable", False)
        or getattr(ent, "unselectable", False)
        or getattr(ent, "is_departed", False)
    ):
        return True
    team_unsel = getattr(ent, "_unselectable_by_teams", None)
    if not team_unsel or ctx is None:
        return False
    viewer_id = (
        ctx.caster_id
        if (ctx.caster_id and ctx.caster_id != "__LEVEL__")
        else (ctx.modifier_owner_id if (ctx.modifier_owner_id and ctx.modifier_owner_id != "__LEVEL__") else "")
    )
    if not viewer_id:
        return False
    viewer = sim.get_entity(viewer_id)
    if viewer is None:
        return False
    viewer_team = "TeamDark" if getattr(viewer, "is_enemy", False) else "TeamLight"
    return viewer_team in team_unsel


def _resolve_single_token(token: str, ctx: ExecutionContext) -> List[str]:
    """解析去除空白和 +/- 后的单个原子或带点修饰符表达式。"""
    parts = [p.strip() for p in token.split(".") if p.strip()]
    if not parts:
        return []

    base = parts[0]
    rt = ctx.runtime
    sim = rt.sim

    def _alive_avatars(include_unselectable: bool = False) -> List[str]:
        res = []
        for e in sim.entities:
            if getattr(e, "is_enemy", False) or getattr(e, "is_memosprite", False):
                continue
            if not _is_alive_entity(sim, e):
                continue
            if _is_battle_event(e):
                continue
            if not include_unselectable and (_is_unselectable_for_ctx(sim, e, ctx) or getattr(e, "is_proxy", False)):
                continue
            res.append(e.name)
        return res

    def _alive_allies(include_unselectable: bool = False, include_countdown: bool = True) -> List[str]:
        res = []
        for e in sim.entities:
            if getattr(e, "is_enemy", False):
                continue
            if not _is_alive_entity(sim, e):
                continue
            if not include_countdown and _is_battle_event(e):
                continue
            if not include_unselectable and (_is_unselectable_for_ctx(sim, e, ctx) or getattr(e, "is_proxy", False)):
                continue
            res.append(e.name)
        return res

    def _alive_enemies(
        include_unselectable: bool = False,
        include_countdown: bool = True,
        spatial_order: bool = False,
        include_pending_dead: bool = False,
    ) -> List[str]:
        include_limbo = bool(getattr(rt, "_include_limbo", False))
        has_limbo_suffix = "GetAliveOrLimbo" in parts[1:]
        include_phase_limbo = bool(getattr(rt, "_include_phase_limbo", False)) or has_limbo_suffix
        has_living_wave_enemy = include_limbo and any(
            getattr(x, "is_enemy", False) and not _is_battle_event(x) and _is_alive_entity(sim, x)
            for x in sim.entities
        )
        matched = []
        for idx, e in enumerate(sim.entities):
            if not getattr(e, "is_enemy", False):
                continue
            if not _is_alive_entity(sim, e):
                pending_dead = (
                    getattr(getattr(rt, "lifecycle", None), "pending_dead_enemies", None)
                    or getattr(rt, "_pending_dead_enemies", None)
                    or ()
                )
                if not (
                    (
                        include_pending_dead
                        and (e.name in pending_dead)
                        and not getattr(e, "_not_in_formation", False)
                    )
                    or (
                        (
                            has_living_wave_enemy
                            or (include_limbo and (e.name in pending_dead or getattr(e, "_in_deathrattle_limbo", False)))
                            or (
                                include_phase_limbo
                                and (
                                    getattr(e, "_vm_limbo_pending", False)
                                    or (has_limbo_suffix and getattr(e, "_in_deathrattle_limbo", False))
                                )
                            )
                        )
                        and bool(rt.modifier_engine.by_owner.get(e.name))
                    )
                ):
                    continue
            if not include_countdown and _is_battle_event(e):
                continue
            if not include_unselectable and _is_unselectable_for_ctx(sim, e, ctx):
                continue
            matched.append((idx, e))
        if not spatial_order:
            matched.sort(key=lambda pair: (getattr(pair[1], "_spawn_seq", pair[0]), pair[0]))
        elif any(getattr(e, "_formation_index", None) is not None for _, e in matched):
            matched.sort(
                key=lambda pair: (
                    float(getattr(pair[1], "_formation_index"))
                    if getattr(pair[1], "_formation_index", None) is not None
                    else 2.0,
                    pair[0],
                )
            )
        return [e.name for _, e in matched]

    def _servants_of(eid: str) -> List[str]:
        return [
            e.name
            for e in sim.entities
            if getattr(e, "is_memosprite", False)
            and getattr(e, "master_name", None) == eid
            and _is_alive_entity(sim, e)
        ]

    def _dummies_of(eid: str) -> List[str]:
        res: List[str] = []
        for e in sim.entities:
            if not getattr(e, "is_dummy", False) or not _is_alive_entity(sim, e):
                continue
            owner = getattr(e, "summoner_name", None) or getattr(e, "master_name", None)
            if owner == eid or getattr(e, "master_name", None) == eid:
                res.append(e.name)
        return res

    def _summoner_of(eid: str) -> List[str]:
        ent = sim.get_entity(eid)
        if ent is not None:
            owner_name = getattr(ent, "master_name", None) or getattr(ent, "summoner_name", None)
            if owner_name:
                m = sim.get_entity(owner_name)
                if m is not None:
                    return [m.name]
        return []

    def _actual_owner_of(eid: str) -> str:
        ent = sim.get_entity(eid)
        if (
            ent is not None
            and not getattr(ent, "is_memosprite", False)
            and getattr(ent, "master_name", None)
            and sim.get_entity(ent.master_name) is not None
        ):
            return ent.master_name
        return eid

    def _adjoin_of(anchor_id: str, direction: str = "both") -> List[str]:
        anchor = sim.get_entity(anchor_id) if anchor_id else None
        if anchor is None:
            return []
        pool = (
            _alive_enemies(include_countdown=False, spatial_order=True)
            if getattr(anchor, "is_enemy", False)
            else _alive_allies(include_countdown=False)
        )
        if anchor.name not in pool:
            rel_idx = 0
            found_anchor = False
            pool_set = set(pool)
            for e in sim.entities:
                if e.name == anchor.name:
                    found_anchor = True
                    break
                if e.name in pool_set:
                    rel_idx += 1
            if not found_anchor:
                return []
            pool.insert(rel_idx, anchor.name)
        idx = pool.index(anchor.name)
        left = pool[idx - 1] if idx - 1 >= 0 else ""
        right = pool[idx + 1] if idx + 1 < len(pool) else ""
        if direction == "left":
            return [left] if left else []
        if direction == "right":
            return [right] if right else []
        return [x for x in (left, right) if x]

    def _caster_is_enemy() -> bool:
        if not ctx.caster_id:
            return False
        if rt is not None and hasattr(rt, "is_enemy_entity_id"):
            return bool(rt.is_enemy_entity_id(ctx.caster_id))
        caster_ent = sim.get_entity(ctx.caster_id)
        return bool(caster_ent is not None and getattr(caster_ent, "is_enemy", False))

    # 1. 基础锚点求值
    if base == "Caster":
        cur = [ctx.caster_id] if ctx.caster_id else []
    elif base == "SnapshotPropertyEntity":
        eid = ctx.modifier_instance.caster_id if ctx.modifier_instance is not None else ctx.caster_id
        cur = [eid] if eid else []
    elif base == "SnapshotEntityActualOwner":
        eid = ctx.modifier_instance.caster_id if ctx.modifier_instance is not None else ctx.caster_id
        cur = [_actual_owner_of(eid)] if eid else []
    elif base == "ModifierOwnerEntity":
        eid = ctx.modifier_owner_id or ctx.caster_id
        cur = [eid] if eid else []
    elif base == "ModifierOwnerSummoner":
        eid = ctx.modifier_owner_id or ctx.caster_id
        cur = _summoner_of(eid) if eid else []
    elif base == "CasterSummoner":
        cur = _summoner_of(ctx.caster_id) if ctx.caster_id else []
    elif base == "CasterServant":
        cur = _servants_of(ctx.caster_id) if ctx.caster_id else []
    elif base in ("CasterSummonedMinions", "CasterSummonMonster"):
        include_limbo = bool(getattr(rt, "_include_limbo", False))
        minions = [
            e
            for e in sim.entities
            if getattr(e, "is_enemy", False)
            and getattr(e, "summoner_name", None) == ctx.caster_id
            and (
                _is_alive_entity(sim, e)
                or (include_limbo and any(m.owner_id == e.name for m in rt.modifier_engine.all_modifiers()))
            )
        ]
        minions.sort(key=lambda e: int(getattr(e, "_runner_spawn_order", 0)))
        cur = [e.name for e in minions]
    elif base == "ParamEntity":
        cur = [ctx.param_entity_id] if ctx.param_entity_id else []
    elif base == "ProjectileHitEntity":
        cur = [ctx.param_entity_id] if ctx.param_entity_id else list(ctx.ability_target_ids)
    elif base == "ParamEntity2":
        cur = [ctx.param_entity2_id] if ctx.param_entity2_id else []
    elif base in ("AbilityTargetEntity", "InherentTargetEntity"):
        cur = list(ctx.ability_target_ids) if ctx.ability_target_ids else ([ctx.caster_id] if ctx.caster_id else [])
    elif base == "AbilityTargetServantOrSummoner":
        base_targets = list(ctx.ability_target_ids) if ctx.ability_target_ids else ([ctx.caster_id] if ctx.caster_id else [])
        related: List[str] = []
        for eid in base_targets:
            ent = sim.get_entity(eid)
            if ent is not None and getattr(ent, "is_memosprite", False):
                related.extend(_summoner_of(eid))
            else:
                related.extend(_servants_of(eid))
        cur = _dedup_preserve(related)
    elif base == "AbilityTargetGroup":
        cur = list(ctx.ability_target_ids)
    elif base == "AbilityTargetAndAdjoinEntity":
        prim_list = _resolve_single_token("AbilityTargetEntity", ctx)
        adj_list = _resolve_single_token("AbilityTargetAdjoinEntity", ctx)
        cur = _dedup_preserve(prim_list + adj_list)
    elif base in ("AbilityTargetAdjoinEntity", "AbilityTargetLeftEntity", "AbilityTargetRightEntity"):
        # 相邻目标（在敌/友阵营列表里取主目标左右相邻存活单位）
        if not ctx.ability_target_ids:
            cur = []
        else:
            primary = sim.get_entity(ctx.ability_target_ids[0])
            if primary is None:
                cur = []
            else:
                blast_fn = getattr(sim, "blast_target_provider", None)
                caster_ent = sim.get_entity(ctx.caster_id) if ctx.caster_id else None
                pool = (
                    _alive_enemies(include_countdown=False, spatial_order=True, include_pending_dead=True)
                    if primary.is_enemy
                    else _alive_allies(include_countdown=False)
                )
                p_idx = pool.index(primary.name) if primary.name in pool else -1
                if (
                    not primary.is_enemy
                    and caster_ent is not None
                    and getattr(caster_ent, "is_enemy", False)
                    and callable(blast_fn)
                ):
                    living_allies = [
                        e for e in sim.entities
                        if not e.is_enemy and not getattr(e, "is_countdown", False) and getattr(e, "current_hp", 0.0) > 0.0
                    ]
                    provided = blast_fn(caster_ent, primary, living_allies)
                    if provided is not None:
                        adjoin = [e.name for e in provided if e is not None and getattr(e, "current_hp", 0.0) > 0.0]
                    else:
                        adjoin = []
                        if p_idx >= 0:
                            if p_idx - 1 >= 0:
                                adjoin.append(pool[p_idx - 1])
                            if p_idx + 1 < len(pool):
                                adjoin.append(pool[p_idx + 1])
                else:
                    adjoin = []
                    if p_idx >= 0:
                        if p_idx - 1 >= 0:
                            adjoin.append(pool[p_idx - 1])
                        if p_idx + 1 < len(pool):
                            adjoin.append(pool[p_idx + 1])
                if base == "AbilityTargetAdjoinEntity" or p_idx < 0:
                    cur = adjoin
                elif base == "AbilityTargetLeftEntity":
                    cur = [n for n in adjoin if n in pool and pool.index(n) < p_idx]
                else:
                    cur = [n for n in adjoin if n in pool and pool.index(n) > p_idx]
    elif base in ("SkillTargetEntityList",):
        cur = list(ctx.skill_target_ids or ctx.ability_target_ids)
    elif base == "SkillSubTargetEntityList":
        cur = list(ctx.skill_target_ids[1:]) if len(ctx.skill_target_ids) > 1 else []
    elif base == "CurrentDamageAttackerEntity":
        aid = (ctx.damage_data or {}).get("AttackerID")
        if not aid and ctx.param_entity_id and ctx.param_entity_id != ctx.modifier_owner_id:
            aid = ctx.param_entity_id
        if not aid:
            aid = getattr(rt, "_active_damage_attacker_id", None) or getattr(rt, "_current_attacker_id", None)
        if not aid:
            aid = ctx.caster_id
        cur = [aid] if aid else []
    elif base == "ParamEntitySkillTargetEntityList":
        cur = list(ctx.param_skill_targets or ctx.skill_target_ids)
    elif base == "TemplateParamEntityList":
        if ctx.template_param_targets:
            cur = list(ctx.template_param_targets)
        else:
            cur = [ctx.param_entity_id] if ctx.param_entity_id else []
    elif base == "ParamEntityList":
        if ctx.template_param_targets:
            cur = list(ctx.template_param_targets)
        elif ctx.param_skill_targets or ctx.skill_target_ids:
            cur = list(ctx.param_skill_targets or ctx.skill_target_ids)
        elif ctx.attack_target_ids:
            cur = list(ctx.attack_target_ids)
        else:
            cur = [ctx.param_entity_id] if ctx.param_entity_id else []
    elif base in ("AttackTargetList", "ParamEntityAttackTargetList", "AbilityAttackTargetList"):
        cur = list(ctx.attack_target_ids or ctx.ability_target_ids)
    elif base == "CurrentTurnOwnerEntity":
        t = getattr(sim, "current_turn_entity", None)
        cur = [t.name] if t is not None else []
    elif base == "CurrentAimAtTarget":
        cur = list(ctx.ability_target_ids[:1])
    elif base in ("AllLightTeam", "AllLightMember"):
        cur = _alive_allies(include_unselectable=False, include_countdown=False)
    elif base == "AllLightTeamIgnoreServant":
        cur = _alive_avatars(include_unselectable=False)
    elif base == "AllDarkTeamDyingCharacter":
        dying_pairs = [
            (idx, e)
            for idx, e in enumerate(sim.entities)
            if getattr(e, "is_enemy", False)
            and (getattr(e, "_in_deathrattle_limbo", False) or getattr(e, "_vm_limbo_pending", False))
        ]
        dying_pairs.sort(key=lambda pair: (getattr(pair[1], "_spawn_seq", pair[0]), pair[0]))
        cur = [e.name for _, e in dying_pairs]
    elif base == "CurrentTurnActionEntity":
        t = getattr(sim, "current_turn_entity", None)
        if t is not None:
            cur = [t.name]
        else:
            ov_id = getattr(rt, "_override_turn_action_entity_id", None)
            cur = [ov_id] if ov_id else []
    elif base == "DamageAttackerEntity":
        cur = [ctx.caster_id] if ctx.caster_id else []
    elif base == "DamageDefenderEntity":
        cur = [ctx.param_entity_id] if ctx.param_entity_id else list(ctx.attack_target_ids[:1] or ctx.ability_target_ids[:1])
    elif base == "DarkTeamEntity":
        cur = _alive_enemies(include_unselectable=False, include_countdown=False)[:1]
    elif base == "LightTeamEntity":
        cur = ["__LIGHT_TEAM__"]
    elif base == "BattleAllEntity":
        cur = _dedup_preserve(
            _alive_allies(include_unselectable=True, include_countdown=True)
            + _alive_enemies(include_unselectable=True, include_countdown=True)
        )
    elif base == "LightTeamLeftWithoutServant":
        cur = _alive_avatars(include_unselectable=False)[:1]
    elif base == "DarkTeamLeft":
        cur = _alive_enemies(include_unselectable=False, include_countdown=False, spatial_order=True)[:1]
    elif base == "DarkTeamRight":
        cur = _alive_enemies(include_unselectable=False, include_countdown=False, spatial_order=True)[-1:]
    elif base == "ModifierOwnerSummonedMinions":
        own_id = ctx.modifier_owner_id or ctx.caster_id
        minions = [
            e
            for e in sim.entities
            if getattr(e, "is_enemy", False)
            and getattr(e, "summoner_name", None) == own_id
            and _is_alive_entity(sim, e)
        ]
        minions.sort(key=lambda e: int(getattr(e, "_runner_spawn_order", 0)))
        cur = [e.name for e in minions]
    elif base == "ParamEntityActualOwner":
        pid = ctx.param_entity_id
        cur = [_actual_owner_of(pid)] if pid else []
    elif base == "CasterAdjoinEntity":
        cur = _adjoin_of(ctx.caster_id, "both")
    elif base == "CasterLeftEntity":
        cur = _adjoin_of(ctx.caster_id, "left")
    elif base == "CasterRightEntity":
        cur = _adjoin_of(ctx.caster_id, "right")
    elif base in ("ModifierOwnerAdjoinEntity", "ModifierOwnerEntityAdjoinEntity"):
        cur = _adjoin_of(ctx.modifier_owner_id or ctx.caster_id, "both")
    elif base == "ModifierOwnerEntityAndAdjoinEntity":
        oid = ctx.modifier_owner_id or ctx.caster_id
        cur = _dedup_preserve(([oid] if oid else []) + _adjoin_of(oid, "both"))
    elif base in ("ParamEntityAdjoinEntity", "ProjectileHitEntityAdjoinEntity"):
        cur = _adjoin_of(ctx.param_entity_id, "both")
    elif base in ("AllPartEntity", "CasterPartEntityList"):
        owner_id = ctx.modifier_owner_id or ctx.caster_id
        owner_ent = sim.get_entity(owner_id) if owner_id else None
        if owner_ent is not None and getattr(owner_ent, "is_body_part", False):
            owner_id = getattr(owner_ent, "body_part_owner", owner_id) or owner_id
        parts_map = getattr(rt, "body_parts_by_owner", {}).get(owner_id, {})
        cur = [
            pname
            for _, pname in sorted(parts_map.items())
            if (e := sim.get_entity(pname)) is not None and _is_alive_entity(sim, e)
        ]
    elif base.startswith("PartEntity") and base[10:].isdigit():
        pid = int(base[10:])
        owner_id = ctx.modifier_owner_id or ctx.caster_id
        owner_ent = sim.get_entity(owner_id) if owner_id else None
        if owner_ent is not None and getattr(owner_ent, "is_body_part", False):
            owner_id = getattr(owner_ent, "body_part_owner", owner_id) or owner_id
        pname = rt.get_body_part(owner_id, pid) if hasattr(rt, "get_body_part") else None
        cur = [pname] if (pname and sim.get_entity(pname) is not None) else []
    elif base in ("GridFight_AllBackEnd", "GridFight_AllBackEndActived", "GridFight_AllBackEndActivedRoleOnly"):
        cur = []
    elif base == "AllTeamMember":
        if _caster_is_enemy():
            cur = _alive_enemies(include_unselectable=False, include_countdown=False)
        else:
            cur = _alive_allies(include_unselectable=False, include_countdown=False)
    elif base in ("AllTeammate", "AllTeammateOnlyAddSPOnceForServant"):
        if _caster_is_enemy():
            team_list = _alive_enemies(include_unselectable=False, include_countdown=False)
        else:
            team_list = _alive_allies(include_unselectable=False, include_countdown=False)
        filtered = [eid for eid in team_list if eid != ctx.caster_id]
        if base == "AllTeammateOnlyAddSPOnceForServant":
            seen_masters: Set[str] = set()
            deduped: List[str] = []
            for eid in filtered:
                ent = sim.get_entity(eid)
                master = getattr(ent, "master_name", None) if ent is not None else None
                if getattr(ent, "is_memosprite", False) and master:
                    if master == ctx.caster_id or master in seen_masters or master in filtered:
                        continue
                    seen_masters.add(master)
                else:
                    seen_masters.add(eid)
                deduped.append(eid)
            cur = deduped
        else:
            cur = filtered
    elif base in ("LeftToRightLightTeamTarget", "RightToLeftLightTeamTarget"):
        allies = _alive_allies(include_unselectable=False, include_countdown=False)
        avatars = [n for n in allies if not getattr(sim.get_entity(n), "is_memosprite", False)]
        avatar_rank = {n: idx for idx, n in enumerate(avatars)}
        memos = [n for n in allies if getattr(sim.get_entity(n), "is_memosprite", False)]
        memos.sort(key=lambda m: avatar_rank.get(getattr(sim.get_entity(m), "master_name", "") or "", 99))
        ordered = avatars + memos
        cur = list(reversed(ordered)) if base == "LeftToRightLightTeamTarget" else ordered
    elif base == "LeftToRightDarkTeamTarget":
        cur = _alive_enemies(include_unselectable=False, include_countdown=False, spatial_order=True)
    elif base == "RightToLeftDarkTeamTarget":
        cur = list(reversed(_alive_enemies(include_unselectable=False, include_countdown=False, spatial_order=True)))
    elif base == "AllTeammateWithUnselectable":
        if _caster_is_enemy():
            team_list = _alive_enemies(include_unselectable=True, include_countdown=False)
        else:
            team_list = _alive_allies(include_unselectable=True, include_countdown=False)
        self_id = (
            ctx.caster_id
            if (ctx.caster_id and ctx.caster_id != "__LEVEL__")
            else ctx.modifier_owner_id
        )
        cur = [eid for eid in team_list if eid != self_id]
    elif base in (
        "AllLightTeamWithAllLightTeamUnselectable",
        "AllLightTeamWithAllUnselectableLightTeam",
        "AllTeamMemberWithUnselectable",
        "TeamFormation",
    ):
        cur = _alive_allies(include_unselectable=True, include_countdown=False)
    elif base == "AllDarkTeam":
        cur = _alive_enemies(include_unselectable=False, include_countdown=False)
    elif base == "AllEnemy":
        if _caster_is_enemy():
            cur = _alive_allies(include_unselectable=False, include_countdown=False)
        else:
            cur = _alive_enemies(include_unselectable=False, include_countdown=False)
    elif base == "AllEnemyIgnoreServant":
        if _caster_is_enemy():
            cur = _alive_avatars(include_unselectable=False)
        else:
            cur = [
                eid
                for eid in _alive_enemies(include_unselectable=False, include_countdown=False)
                if not getattr(sim.get_entity(eid), "is_memosprite", False)
            ]
    elif base == "TauntOrRandomEnemyWithoutServant":
        if _caster_is_enemy():
            cur = _alive_avatars(include_unselectable=False)
        else:
            cur = [
                eid
                for eid in _alive_enemies(include_unselectable=False, include_countdown=False)
                if not getattr(sim.get_entity(eid), "is_memosprite", False)
            ]
    elif base == "TauntOrRandomEnemy":
        if _caster_is_enemy():
            cur = _alive_allies(include_unselectable=False, include_countdown=False)
        else:
            cur = _alive_enemies(include_unselectable=False, include_countdown=False)
    elif base == "AllDarkTeamWithAllDarkTeamUnselectable":
        cur = _alive_enemies(include_unselectable=True, include_countdown=False)
    elif base == "AllEnemyWithUnSelectable":
        if _caster_is_enemy():
            cur = _alive_allies(include_unselectable=True, include_countdown=False)
        else:
            cur = _alive_enemies(include_unselectable=True, include_countdown=False)
    elif base == "AllEnemyWithUnSelectableIgnoreServant":
        if _caster_is_enemy():
            cur = _alive_avatars(include_unselectable=True)
        else:
            cur = [
                eid
                for eid in _alive_enemies(include_unselectable=True, include_countdown=False)
                if not getattr(sim.get_entity(eid), "is_memosprite", False)
            ]
    elif base == "ServantEntityList":
        cur = [
            e.name
            for e in sim.entities
            if getattr(e, "is_memosprite", False) and not getattr(e, "is_enemy", False) and _is_alive_entity(sim, e)
        ]
    elif base in ("LightTeamCenter", "DarkTeamCenter", "AllTeamCenter", "LevelEntity"):
        cur = ["__LEVEL__"]
    elif base == "RobinS_Rank01_HighestHPEnemy":
        enemies = [sim.get_entity(n) for n in _alive_enemies(include_countdown=False)]
        enemies = [e for e in enemies if e is not None]
        cur = [max(enemies, key=lambda e: e.current_hp).name] if enemies else []
    elif base == "BattleEventCaster":
        owner_id = None
        for cand_id in (ctx.modifier_owner_id, ctx.caster_id):
            if not cand_id:
                continue
            cand_ent = sim.get_entity(cand_id)
            if cand_ent is not None and _is_battle_event(cand_ent):
                mname = getattr(cand_ent, "master_name", None)
                if mname and sim.get_entity(mname) is not None:
                    owner_id = mname
                    break
        if owner_id is not None:
            cur = [owner_id]
        else:
            named = rt.named_targets.get(base)
            cur = [n for n in named if sim.get_entity(n) is not None] if named else []
    else:
        # 检查动态注册的 Named Target / Partner (如 RobinS_Partner02, RobinS_Partner03)
        named = rt.named_targets.get(base)
        if named:
            cur = [n for n in named if sim.get_entity(n) is not None]
        else:
            global_alias = rt.loader.get_global_target_alias(base) if hasattr(rt, "loader") else None
            if global_alias is not None:
                cur = rt.executor._resolve_targets(global_alias, ctx)
            else:
                ent = sim.get_entity(base)
                if ent is not None:
                    cur = [ent.name]
                else:
                    cur_turn = getattr(sim, "_current_turn_entity", None) or getattr(sim, "current_turn_entity", None)
                    cur = [
                        e.name
                        for e in sim.entities
                        if (base in getattr(e, "custom_value_tags", ()) or getattr(e, "unique_name", "") == base)
                        and (
                            _is_alive_entity(sim, e)
                            or getattr(e, "_in_deathrattle_limbo", False)
                            or getattr(e, "_vm_limbo_pending", False)
                            or e is cur_turn
                        )
                    ]

    # 2. 链式后缀变换
    for mod in parts[1:]:
        if mod == "GetServant":
            nxt: List[str] = []
            for eid in cur:
                nxt.extend(_servants_of(eid))
            cur = _dedup_preserve(nxt)
        elif mod in ("GetSummoner", "GetCreator"):
            nxt = []
            for eid in cur:
                nxt.extend(_summoner_of(eid))
            cur = _dedup_preserve(nxt)
        elif mod == "RemoveBattleEvent":
            cur = [eid for eid in cur if eid != "__LEVEL__" and not _is_battle_event(sim.get_entity(eid))]
        elif mod == "RemoveUnselectable":
            cur = [
                eid for eid in cur
                if not _is_unselectable_for_ctx(sim, sim.get_entity(eid), ctx)
            ]
        elif mod == "GetCharacterChangeTarget":
            nxt = []
            for eid in cur:
                ent = sim.get_entity(eid)
                tid = getattr(ent, "_avatar_change_target_id", None) if ent is not None else None
                if tid and sim.get_entity(tid) is not None:
                    nxt.append(tid)
            cur = _dedup_preserve(nxt)
        elif mod == "GetCharacterChangeSource":
            nxt = []
            for eid in cur:
                ent = sim.get_entity(eid)
                sid = getattr(ent, "_avatar_change_source_id", None) if ent is not None else None
                if sid and sim.get_entity(sid) is not None:
                    nxt.append(sid)
            cur = _dedup_preserve(nxt)
        elif mod == "GetBattleEvent":
            nxt = []
            for eid in cur:
                for e in sim.entities:
                    if getattr(e, "is_countdown", False) and getattr(e, "master_name", None) == eid and _is_alive_entity(sim, e):
                        nxt.append(e.name)
            cur = _dedup_preserve(nxt)
        elif mod == "GetAliveOnly":
            cur = [
                eid
                for eid in cur
                if (e := sim.get_entity(eid)) is not None
                and not getattr(e, "_vm_limbo_pending", False)
                and not getattr(e, "_in_deathrattle_limbo", False)
                and (getattr(e, "current_hp", 0.0) > 0.0 or getattr(e, "is_infinite_hp", False))
            ]
        elif mod == "GetAliveOrLimbo":
            cur = [
                eid
                for eid in cur
                if (e := sim.get_entity(eid)) is not None
                and (
                    getattr(e, "current_hp", 0.0) > 0.0
                    or getattr(e, "is_infinite_hp", False)
                    or getattr(e, "_vm_limbo_pending", False)
                    or getattr(e, "_in_deathrattle_limbo", False)
                )
            ]
        elif mod in ("RemoveServant", "RemoveBackupServant"):
            cur = [
                eid
                for eid in cur
                if not getattr(sim.get_entity(eid), "is_memosprite", False)
                and not getattr(sim.get_entity(eid), "is_backup", False)
            ]
        elif mod == "WithBattleEvent":
            # 保留既有并允许倒计时/场地事件实体
            cur = list(cur)
        elif mod == "GetActualOwner":
            cur = _dedup_preserve([_actual_owner_of(eid) for eid in cur])
        elif mod == "RemovePartReplaceWithOwner":
            nxt = []
            for eid in cur:
                ent = sim.get_entity(eid)
                if ent is not None and getattr(ent, "is_body_part", False):
                    owner = (
                        getattr(ent, "body_part_owner", None)
                        or getattr(ent, "master_name", None)
                        or getattr(ent, "summoner_name", None)
                    )
                    if owner and sim.get_entity(owner) is not None:
                        nxt.append(owner)
                else:
                    nxt.append(eid)
            cur = _dedup_preserve(nxt)
        elif mod == "GetDummyCharacter":
            nxt = []
            for eid in cur:
                if getattr(sim.get_entity(eid), "is_dummy", False):
                    nxt.append(eid)
                else:
                    nxt.extend(_dummies_of(eid))
            cur = _dedup_preserve(nxt)
        elif mod == "GetServantAndDummyCharacter":
            nxt = []
            for eid in cur:
                nxt.extend(_servants_of(eid))
                nxt.extend(_dummies_of(eid))
            cur = _dedup_preserve(nxt)
        elif mod == "RemoveNonSelfCreateBattleEvent":
            nxt = []
            for eid in cur:
                ent = sim.get_entity(eid)
                if ent is None or not _is_battle_event(ent):
                    nxt.append(eid)
                    continue
                creator = getattr(ent, "_creator_id", None) or getattr(ent, "master_name", None)
                owner = getattr(ent, "summoner_name", None) or getattr(ent, "master_name", None)
                if not creator or not owner or creator == owner:
                    nxt.append(eid)
            cur = nxt
        elif mod == "WithSummoner":
            nxt = list(cur)
            for eid in cur:
                ent = sim.get_entity(eid)
                if ent is not None:
                    summoner = getattr(ent, "master_name", None) or getattr(ent, "summoner_name", None)
                    if summoner and sim.get_entity(summoner) is not None:
                        nxt.append(summoner)
            cur = _dedup_preserve(nxt)
        elif mod == "WithServant":
            nxt = list(cur)
            for eid in cur:
                nxt.extend(_servants_of(eid))
            cur = _dedup_preserve(nxt)
        elif mod == "GetSkillAllTarget":
            raw_tgts = ctx.skill_target_ids or ctx.param_skill_targets or ctx.ability_target_ids
            cur = _dedup_preserve(list(raw_tgts))
        elif mod == "SortByHP":
            cur = sorted(
                cur,
                key=lambda eid: float(getattr(sim.get_entity(eid), "current_hp", 0.0) or 0.0),
            )
        elif mod == "SortByHPRatio":
            def _hp_ratio(eid: str) -> float:
                ent = sim.get_entity(eid)
                if ent is None:
                    return 0.0
                mhp = float(getattr(ent, "max_hp", 0.0) or 0.0)
                chp = float(getattr(ent, "current_hp", 0.0) or 0.0)
                return (chp / mhp) if mhp > 0.0 else 0.0
            cur = sorted(cur, key=_hp_ratio)
        elif mod == "SortByBreakDamageAddedRatio":
            cur = sorted(
                cur,
                key=lambda eid: float(rt.modifier_engine.get_entity_property(eid, "BreakDamageAddedRatio")),
            )
        elif mod == "Reverse":
            cur = list(reversed(cur))
        elif mod == "Shuffle":
            cur = list(cur)
            rng = getattr(sim, "rng", None)
            if rng is not None and hasattr(rng, "shuffle"):
                rng.shuffle(cur)
        elif mod == "SortByFormation":
            ent_order = {e.name: i for i, e in enumerate(sim.entities)}
            def _form_key(eid: str) -> Tuple[int, float, int]:
                ent = sim.get_entity(eid)
                pos_idx = ent_order.get(eid, 9999)
                f_idx = getattr(ent, "_formation_index", None) if ent is not None else None
                if f_idx is not None:
                    return (0, float(f_idx), pos_idx)
                return (1, float(pos_idx), pos_idx)
            cur = sorted(cur, key=_form_key)
        elif mod == "SelectFirst":
            cur = cur[:1] if cur else []
        elif mod == "SelectLast":
            cur = cur[-1:] if cur else []
        elif mod == "GetAllTeamMember":
            nxt = []
            for eid in cur:
                if eid == "__LEVEL__":
                    continue
                ent = sim.get_entity(eid)
                if ent is None:
                    continue
                if getattr(ent, "is_enemy", False):
                    nxt.extend(_alive_enemies(include_unselectable=True, include_countdown=True))
                else:
                    nxt.extend(_alive_allies(include_unselectable=True, include_countdown=True))
            cur = _dedup_preserve(nxt)
        elif (m_sel := re.fullmatch(r"Select(\d+)", mod)):
            idx = int(m_sel.group(1)) - 1
            cur = [cur[idx]] if 0 <= idx < len(cur) else []
        else:
            raise ValueError(f"未支持的 TargetAlias 后缀修饰符: .{mod} (完整表达式: {token})")

    return cur


_COMPOUND_SPLIT_RE = re.compile(r"(\s*[+\|\-]\s*)")


@lru_cache(maxsize=2048)
def _parse_compound_alias(alias: str) -> Tuple[Tuple[str, str], ...]:
    tokens = _COMPOUND_SPLIT_RE.split(alias)
    terms: List[Tuple[str, str]] = []
    op = "+"
    for tok in tokens:
        part = tok.strip()
        if not part:
            continue
        if part in ("+", "-", "|"):
            op = part
            continue
        terms.append((op, part))
    return tuple(terms)


def resolve_target_alias(alias: str, ctx: ExecutionContext) -> List[str]:
    """求值完整 TargetAlias 组合表达式（支持 `+` 与 `-`）。"""
    if not alias:
        return []
    s = alias.strip()
    if not s:
        return []
    if s == "Caster":
        return [ctx.caster_id] if ctx.caster_id else []
    if s == "ParamEntity":
        return [ctx.param_entity_id] if ctx.param_entity_id else []
    if s == "ModifierOwnerEntity":
        eid = ctx.modifier_owner_id or ctx.caster_id
        return [eid] if eid else []
    if s == "ParamEntity2":
        return [ctx.param_entity2_id] if ctx.param_entity2_id else []
    if s == "SnapshotPropertyEntity":
        eid = ctx.modifier_instance.caster_id if ctx.modifier_instance is not None else ctx.caster_id
        return [eid] if eid else []
    if s in ("AbilityTargetEntity", "InherentTargetEntity"):
        return _dedup_preserve(ctx.ability_target_ids) if ctx.ability_target_ids else ([ctx.caster_id] if ctx.caster_id else [])
    if s == "AbilityTargetGroup":
        return _dedup_preserve(ctx.ability_target_ids)
    if "+" not in s and "-" not in s and "|" not in s:
        return _dedup_preserve(_resolve_single_token(s, ctx))
    result: List[str] = []
    for op, term in _parse_compound_alias(s):
        items = _resolve_single_token(term, ctx)
        if op == "|":
            if not result:
                result = _dedup_preserve(items)
        elif op == "+":
            result = _dedup_preserve(result + items)
        else:
            drop = set(items)
            result = [x for x in result if x not in drop]
    return result


def resolve_target_type(target_spec: Any, ctx: ExecutionContext) -> List[str]:
    """统一求值官方 TargetType 字段（支持字符串、TargetAlias、TargetFetchPartner、TargetConcat、TargetSequence）。"""
    if target_spec is None:
        return [ctx.caster_id] if ctx.caster_id else []
    if isinstance(target_spec, str):
        return resolve_target_alias(target_spec, ctx)
    if type(target_spec) is not dict and not isinstance(target_spec, Mapping):
        return []

    t = target_spec.get("$type", "")
    if t == "RPG.GameCore.TargetAlias" or ("Alias" in target_spec and not t):
        return resolve_target_alias(str(target_spec.get("Alias", "")), ctx)
    if t == "RPG.GameCore.TargetConcat":
        acc: List[str] = []
        for sub in target_spec.get("Targets", []):
            acc = _dedup_preserve(acc + resolve_target_type(sub, ctx))
        return acc
    if t == "RPG.GameCore.TargetFetchPartner":
        # 查找指定 AvatarID / Partner 实体
        bases = resolve_target_type(target_spec.get("BaseTarget") or {"Alias": "Caster"}, ctx)
        partner_id = target_spec.get("PartnerID") or target_spec.get("AvatarID")
        out: List[str] = []
        for b in bases:
            for e in ctx.runtime.sim.entities:
                if not getattr(e, "is_enemy", False):
                    if partner_id and str(getattr(e, "avatar_id", "")) == str(partner_id):
                        out.append(e.name)
        return _dedup_preserve(out)
    if t == "RPG.GameCore.TargetSequence":
        if "Sequence" in target_spec and hasattr(ctx.runtime, "executor"):
            return ctx.runtime.executor._resolve_targets(target_spec, ctx)
        for sub in target_spec.get("Targets", []):
            r = resolve_target_type(sub, ctx)
            if r:
                return r
        return []
    if t == "RPG.GameCore.TargetFetchUniqueNameEntity":
        un_obj = target_spec.get("UniqueName")
        if type(un_obj) is dict or isinstance(un_obj, Mapping):
            uname = str(un_obj.get("RawString") or un_obj.get("Value") or "")
        else:
            uname = str(un_obj or "")
        if not uname:
            return []
        rt = getattr(ctx, "runtime", None)
        sim = getattr(rt, "sim", None) if rt is not None else None
        out: List[str] = []
        if rt is not None:
            for tid in rt.named_targets.get(uname, ()):
                if sim is None or sim.get_entity(tid) is not None:
                    out.append(tid)
        if not out and sim is not None:
            director = getattr(sim, "_stage_director", None)
            runner = getattr(director, "runner", None) if director is not None else None
            if runner is not None and hasattr(runner, "resolve_unique_name_entities"):
                out = [e.name for e in runner.resolve_unique_name_entities(uname)]
        return _dedup_preserve(out)
    if t == "RPG.GameCore.TargetFetchElationTimeAllTargets":
        return list(getattr(ctx.runtime, "elation_time_units", ()))
    if t == "RPG.GameCore.TargetFetchCurrentInsertTurnSource":
        return [ctx.caster_id] if ctx.caster_id else []
    if t == "RPG.GameCore.TargetFetchCaster":
        return [ctx.caster_id] if ctx.caster_id else []
    if t == "RPG.GameCore.TargetFetchMonsterByID":
        mid_spec = target_spec.get("MonsterID")
        if type(mid_spec) is dict or isinstance(mid_spec, Mapping):
            from .expr import eval_dynamic_float

            target_mid = int(
                round(
                    eval_dynamic_float(
                        mid_spec,
                        lambda h: ctx.runtime.resolve_hash(
                            ctx.caster_id,
                            h,
                            ability_name=ctx.ability_name,
                            local_ctx=ctx,
                        ),
                        0.0,
                    )
                )
            )
        else:
            target_mid = int(mid_spec or 0)
        if target_mid <= 0:
            return []
        rt = ctx.runtime
        sim = rt.sim
        director = getattr(sim, "_stage_director", None)
        runner = (
            getattr(director, "runner", None)
            if director is not None
            else getattr(sim, "_stage_runner", None)
        )
        alive_only = bool(target_spec.get("AliveOnly", True))
        out: List[str] = []
        for e in sim.entities:
            if _is_battle_event(e) or not getattr(e, "is_enemy", False):
                continue
            eid_mid = int(getattr(e, "monster_id", 0) or 0)
            if eid_mid <= 0 and runner is not None:
                try:
                    eid_mid = int(runner.get_enemy_state(e.name).blueprint.monster_id)
                except KeyError:
                    eid_mid = 0
            if eid_mid != target_mid:
                continue
            if alive_only and (not _is_alive_entity(sim, e) or _is_unselectable_for_ctx(sim, e, ctx)):
                continue
            out.append(e.name)
        return _dedup_preserve(out)
    if t == "RPG.GameCore.TargetFetchParamEntityByIndex":
        idx = int(target_spec.get("Index", 0) or 0)
        if idx <= 0:
            return [ctx.param_entity_id] if ctx.param_entity_id else []
        if len(ctx.param_entity_stack) >= idx:
            val = ctx.param_entity_stack[-idx]
            return [val] if val else []
        if idx == 1 and ctx.param_entity2_id:
            return [ctx.param_entity2_id]
        return []
    if t == "RPG.GameCore.TargetFetchRelationGroupMember":
        rel = str(target_spec.get("Relation", "") or "HPShare")
        rel_groups = getattr(ctx.runtime, "relation_groups", None) or {}
        rel_map = rel_groups.get(rel)
        if rel_map is None and rel == "HPShare":
            rel_map = getattr(ctx.runtime, "hp_shared_groups", None) or {}
        if not rel_map:
            return []
        anchor = ctx.modifier_owner_id or ctx.caster_id
        if not anchor:
            return []
        if anchor in rel_map:
            main_id = rel_map[anchor]
        elif anchor in rel_map.values():
            main_id = anchor
        else:
            return []
        mtype = str(target_spec.get("MemberType", ""))
        if mtype == "Main":
            return [main_id]
        if mtype == "Sub":
            return [sid for sid, mid in rel_map.items() if mid == main_id]
        return []
    if t == "RPG.GameCore.TargetQuery":
        sim = ctx.runtime.sim
        team_mask = str(target_spec.get("TeamTypeMask") or "")
        alive_mask = str(target_spec.get("AliveStateMask") or "")
        want_enemy = ("TeamDark" in team_mask) if team_mask else None
        dying_query = "Bit_Dying" in alive_mask or "Bit_Deathrattle" in alive_mask or alive_mask == "Dead"
        matched_ents: List[Tuple[int, Any]] = []
        for idx, e in enumerate(sim.entities):
            if getattr(e, "is_countdown", False) or getattr(e, "is_battle_event", False):
                continue
            if want_enemy is not None and bool(getattr(e, "is_enemy", False)) != want_enemy:
                continue
            if dying_query:
                if getattr(e, "current_hp", 0.0) <= 0.0 and (
                    getattr(e, "_in_deathrattle_limbo", False) or getattr(e, "_vm_limbo_pending", False)
                ):
                    matched_ents.append((idx, e))
            elif getattr(e, "current_hp", 0.0) > 0.0 or getattr(e, "is_infinite_hp", False):
                if not _is_unselectable_for_ctx(sim, e, ctx):
                    matched_ents.append((idx, e))
        if dying_query and len(matched_ents) >= 2:
            matched_ents.sort(key=lambda pair: (getattr(pair[1], "_spawn_seq", pair[0]), pair[0]))
        return [e.name for _, e in matched_ents]
    # 默认回退：若含 Alias 字段
    if "Alias" in target_spec:
        return resolve_target_alias(str(target_spec["Alias"]), ctx)
    return []
