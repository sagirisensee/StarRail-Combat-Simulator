# coding: utf-8
"""纯数据驱动关卡导演（DataDrivenStageDirector）与构建入口（从 stage_sim_adapter.py 拆分）。"""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any, Dict, List, Mapping, Optional, Sequence, Tuple, Union

from simulator.core import Entity, TurnSimulator
from simulator.events import (
    EnemyDefeatedEvent,
    HPLostEvent,
    TurnBeginEvent,
)
from simulator.lifecycle import emit_sim_event
from simulator.vm.enemy_port import BaseEnemyCombatPortImpl
from simulator.vm.wave_modes import AnomalyWaveMode, MoCWaveMode
from simulator.status import StatType
from simulator.vm.enemy_kit import DataDrivenEnemyKit
from simulator.vm.stage_ai import CompiledMonsterAISpec, StageAILoader
from simulator.vm.stage_factory import StageFactory
from simulator.vm.stage_runner import StageRunner
from simulator.vm.target_alias import ExecutionContext


def _resolve_stage_invasion_affixes(
    stage_loader: Any,
    stage_id: int,
) -> Tuple[Optional[Any], List[Tuple[str, Tuple[float, ...]]]]:
    """解析关卡关联的 Invasion（外援/强袭）MazeBuff 信息与能力条目。"""
    if stage_loader is None or not stage_id or not hasattr(stage_loader, "resolve_stage_invasion"):
        return None, []
    info = stage_loader.resolve_stage_invasion(stage_id)
    extra: List[Tuple[str, Tuple[float, ...]]] = []
    if isinstance(info, Mapping):
        inv_mb_id = int(info.get("maze_buff_id") or 0)
        if inv_mb_id and hasattr(stage_loader, "resolve_maze_buff_abilities"):
            extra.extend(stage_loader.resolve_maze_buff_abilities((inv_mb_id,)))
    return info, extra


@dataclass
class StageBootstrapState:
    """关卡 7 阶段启动生命周期状态跟踪（由 DataDrivenStageDirector 统一维护）。"""

    completed_phases: List[str] = field(default_factory=list)
    pre_tech_active: bool = False
    entry_element: Optional[str] = None
    entry_toughness: float = 0.0
    use_vm_enter_battle_stance: bool = False
    elation_mounted: bool = False
    elation_mount_phase: str = ""
    elation_trigger_reason: str = ""
    mounted_affix_abilities: List[str] = field(default_factory=list)
    mounted_battle_event_abilities: List[str] = field(default_factory=list)
    active_wave0_ability: Optional[str] = None
    initialized_wave0_enemies: set[str] = field(default_factory=set)
    char_create_dispatched: set[str] = field(default_factory=set)
    entered_battle_enemies: set[str] = field(default_factory=set)
    pre_setup_level_uids: set[int] = field(default_factory=set)

    def mark_phase(self, phase_name: str) -> None:
        if phase_name not in self.completed_phases:
            self.completed_phases.append(phase_name)


def _sync_entity_full_hp(sim: Any, ent: Any, *, was_full: bool = True) -> None:
    """在 MaxHP Buff 挂载后仅将满血实体的 current_hp 对齐至上限，不反向修改 base_max_hp。"""
    if not was_full or not hasattr(sim, "port"):
        return
    new_max = float(sim.port.max_hp(ent.name))
    if new_max > ent.current_hp:
        ent.current_hp = new_max


def _mount_level_affix_abilities(
    rt: Any,
    affixes: Sequence[Tuple[str, Tuple[float, ...]]],
) -> List[Any]:
    """在 __LEVEL__ 挂载尚未挂载的关卡/MazeBuff 能力，并返回新增的 __LEVEL__ Modifier 列表。"""
    if not affixes or rt is None:
        return []
    maze_buff_param_hashes = (462955996, 59671469, 1625755410, 866240523, -1862642832)
    rt.loader.ensure_ability_index()
    before_uids = {m.uid for m in rt.modifier_engine.get_modifiers("__LEVEL__")}
    mounted_level_abs = {m.ability_name for m in rt.modifier_engine.get_modifiers("__LEVEL__")}
    from simulator.vm.target_alias import ExecutionContext

    for ab_name, params in affixes:
        if ab_name in mounted_level_abs:
            continue
        ab = rt.loader.get_ability(ab_name)
        if not ab:
            continue
        mounted_level_abs.add(ab_name)
        init_dyn: Dict[int, float] = {}
        for idx, val in enumerate(params):
            if idx < len(maze_buff_param_hashes):
                h = maze_buff_param_hashes[idx]
                init_dyn[h] = float(val)
                rt.set_ability_dynamic_value(
                    "__LEVEL__", str(ab_name), h, float(val), mirror_entity=False
                )
        on_add = ab.get("OnAdd") or []
        if on_add:
            ctx = ExecutionContext(
                runtime=rt,
                caster_id="__LEVEL__",
                ability_name=ab_name,
                ability_target_ids=("__LEVEL__",),
                modifier_owner_id="__LEVEL__",
                local_dynamics=dict(init_dyn),
            )
            rt.executor.execute_tasks(on_add, ctx)
        # 将每个 MazeBuff 专属的 ParamList 写入对应 Modifier 实例，避免共用 __LEVEL__ 参数互覆
        for mod in rt.modifier_engine.get_modifiers("__LEVEL__"):
            if mod.ability_name == ab_name:
                for idx, val in enumerate(params):
                    if idx < len(maze_buff_param_hashes):
                        mod.dynamic_values[maze_buff_param_hashes[idx]] = float(val)
    return [m for m in rt.modifier_engine.get_modifiers("__LEVEL__") if m.uid not in before_uids]


def _collect_avatar_global_buff_abilities(
    rt: Any,
    entities: Sequence[Any],
    extra_maze_buff_ids: Sequence[int] = (),
) -> List[Tuple[str, Tuple[float, ...]]]:
    """从官方 AvatarGlobalBuffConfig / AvatarMazeBuff 收集并记录 AppendAvatarToBattle=True 的编队全局技能。"""
    loader = getattr(rt, "loader", None)
    if loader is None:
        return []
    avatar_ids = {
        int(getattr(e, "avatar_id", 0) or 0)
        for e in entities
        if not getattr(e, "is_enemy", False)
        and not getattr(e, "is_countdown", False)
        and not getattr(e, "is_memosprite", False)
        and float(getattr(e, "current_hp", 0.0)) > 0.0
        and int(getattr(e, "avatar_id", 0) or 0) > 0
    }
    extra_mb_ids = {int(mid) for mid in (extra_maze_buff_ids or ()) if int(mid) > 0}
    if not avatar_ids and not extra_mb_ids:
        return []
    try:
        global_rows = loader._read_excel("AvatarGlobalBuffConfig.json")
    except Exception:
        return []
    appended_ids = set(getattr(rt, "appended_global_avatar_ids", None) or ())
    wanted_mb_ids: List[int] = []
    for row in global_rows or ():
        if not isinstance(row, Mapping):
            continue
        if not bool(row.get("AppendAvatarToBattle", False)):
            continue
        aid = int(row.get("AvatarID") or 0)
        mb_id = int(row.get("MazeBuffID") or 0)
        if aid in avatar_ids or (mb_id > 0 and mb_id in extra_mb_ids):
            if aid > 0:
                appended_ids.add(aid)
        if aid in avatar_ids:
            if mb_id > 0 and mb_id not in wanted_mb_ids:
                wanted_mb_ids.append(mb_id)
    setattr(rt, "appended_global_avatar_ids", appended_ids)
    if not wanted_mb_ids:
        return []
    try:
        amb_rows = loader._read_excel("AvatarMazeBuff.json")
    except Exception:
        return []
    amb_by_id = {int(r.get("ID") or 0): r for r in (amb_rows or ()) if isinstance(r, Mapping)}
    out: List[Tuple[str, Tuple[float, ...]]] = []
    for mb_id in wanted_mb_ids:
        mb = amb_by_id.get(mb_id)
        if not mb:
            continue
        ab_key = str(mb.get("InBattleBindingKey") or "")
        if not ab_key:
            continue
        params = tuple(
            float(p.get("Value", 0.0)) if isinstance(p, Mapping) else float(p)
            for p in (mb.get("ParamList") or ())
        )
        out.append((ab_key, params))
    return out


class DataDrivenStageDirector:
    """Pure data-driven ``StageDirector`` bridging ``StageRunner`` & ``StageAILoader`` to ``TurnSimulator``."""

    def __init__(
        self,
        sim: TurnSimulator,
        runner: StageRunner,
        ai_loader: StageAILoader,
        *,
        ai_by_monster_id: Optional[Mapping[int, CompiledMonsterAISpec]] = None,
        auto_init: bool = True,
    ) -> None:
        self.sim = sim
        self.runner = runner
        self.ai_loader = ai_loader
        self.port = BaseEnemyCombatPortImpl(sim)
        self.stage_id = runner.built_stage.stage_id
        self.max_waves = runner.built_stage.num_waves
        source_spec = runner.built_stage.source_spec
        self.challenge_mode: str = getattr(source_spec, "challenge_mode", "Other")
        self._is_moc = (
            self.challenge_mode == "MoC"
            if self.challenge_mode != "Other"
            else (
                source_spec.stage_infinite_group_id is None
                and runner.built_stage.stage_type == "Challenge"
            )
        )
        self._has_cycle_aha_extra_turn: bool = bool(
            getattr(source_spec, "has_cycle_aha_extra_turn", False)
        )
        self._wave_mode = (
            MoCWaveMode(max_waves=self.max_waves)
            if self._is_moc
            else AnomalyWaveMode(max_waves=self.max_waves)
        )
        self._ai_cache: Dict[int, CompiledMonsterAISpec] = dict(ai_by_monster_id or {})
        self._last_cycle: int = sim.current_cycle
        self.aha_special_damage: float = 0.0
        self._pending_aha_turn: bool = False
        self._published_aha_turn_avs: set[float] = set()
        self._wave_start_av: float = 0.0
        self._triggered_aha_cycles: set[tuple[int, int]] = set()
        self.aha_extra_turns: list[dict[str, Any]] = []
        self.laugh_points: int = 0
        self._fired_aha_interrupts: set[int] = set()
        self._battle_event_timers: Dict[str, Tuple[str, str]] = {}
        self._triggered_aha_137: bool = False
        self._triggered_aha_150: bool = False

        setattr(self.sim, "_stage_director", self)
        self.bootstrap_state = StageBootstrapState()
        self._active_wave_ability: Optional[str] = None
        if auto_init:
            self.init_stage_abilities()

    def init_stage_abilities(self) -> None:
        """挂载关卡全局词条、BattleEvent 与当前波次能力（支持预构 Director 后延后激活）。"""
        if self.bootstrap_state.active_wave0_ability:
            self._active_wave_ability = self.bootstrap_state.active_wave0_ability
        self._init_stage_affix_abilities()
        self._init_stage_battle_events()
        if not self._active_wave_ability:
            self._apply_wave_ability(self.runner.state.wave_index)

    def _collect_stage_affixes(
        self,
        *,
        extra_maze_buff_ids: Sequence[int] = (),
        entities: Optional[Sequence[Any]] = None,
    ) -> List[Tuple[str, Tuple[float, ...]]]:
        """按官方固定顺序聚合关卡词条、外援 Invasion Buff、编队全局光环与额外 MazeBuff。"""
        affixes = list(getattr(self.runner.built_stage.source_spec, "stage_affix_abilities", ()))
        stage_loader = getattr(self.runner.factory, "stage_loader", None)
        stage_id = int(getattr(self.runner.built_stage.source_spec, "stage_id", 0) or 0)
        self._stage_invasion_info, inv_affixes = _resolve_stage_invasion_affixes(stage_loader, stage_id)
        if self._stage_invasion_info is not None:
            setattr(self.sim, "_stage_invasion_info", self._stage_invasion_info)
        seen_abs = {ab for ab, _ in affixes}
        for inv_ab, inv_params in inv_affixes:
            if inv_ab not in seen_abs:
                affixes.append((inv_ab, inv_params))
                seen_abs.add(inv_ab)
        rt = getattr(self.sim, "vm_runtime", None)
        target_entities = list(self.sim.entities) if entities is None else list(entities)
        if rt is not None:
            affixes.extend(
                _collect_avatar_global_buff_abilities(
                    rt, target_entities, extra_maze_buff_ids=extra_maze_buff_ids
                )
            )
        if extra_maze_buff_ids and stage_loader is not None and hasattr(stage_loader, "resolve_maze_buff_abilities"):
            affixes.extend(stage_loader.resolve_maze_buff_abilities(extra_maze_buff_ids))
        return affixes

    def _init_stage_affix_abilities(
        self,
        extra_maze_buff_ids: Sequence[int] = (),
        *,
        entities: Optional[Sequence[Any]] = None,
        dispatch_create: bool = True,
        dispatch_enter_battle: bool = True,
    ) -> List[Any]:
        """挂载官方 ChallengePeakConfig -> MazeBuff 及可选额外 MazeBuff（如贪饕临时增益）。"""
        affixes = self._collect_stage_affixes(
            extra_maze_buff_ids=extra_maze_buff_ids,
            entities=entities,
        )
        rt = getattr(self.sim, "vm_runtime", None)
        if rt is None or not affixes:
            return []
        already_mounted = set(self.bootstrap_state.mounted_affix_abilities)
        pending_affixes = [(ab, params) for ab, params in affixes if ab not in already_mounted]
        if not pending_affixes:
            return []
        before_all_uids = set(rt.modifier_engine.by_uid.keys())
        new_level_mods = _mount_level_affix_abilities(rt, pending_affixes)
        for ab_name, _ in pending_affixes:
            if ab_name not in self.bootstrap_state.mounted_affix_abilities and rt.loader.get_ability(ab_name) is not None:
                self.bootstrap_state.mounted_affix_abilities.append(ab_name)
        if dispatch_create:
            # 对已入场实体补发一次 OnListenCharacterCreate，使所有新挂载环境词条挂到全部现有角色与敌方
            for ent in list(self.sim.entities):
                if getattr(ent, "is_countdown", False):
                    continue
                prev_max = float(self.sim.port.max_hp(ent.name)) if hasattr(self.sim, "port") else float(ent.max_hp)
                was_full = abs(float(ent.current_hp) - prev_max) <= 1.0
                if new_level_mods:
                    rt.modifier_engine.dispatch_event_to_modifiers(
                        new_level_mods,
                        "OnListenCharacterCreate",
                        param_entity_id=ent.name,
                    )
                _sync_entity_full_hp(self.sim, ent, was_full=was_full)
        if dispatch_enter_battle and getattr(rt, "_battle_entered", False):
            new_mods = [m for m in rt.modifier_engine.by_uid.values() if m.uid not in before_all_uids]
            if new_mods:
                rt.modifier_engine.dispatch_event_to_modifiers(new_mods, "OnEnterBattle")
        return new_level_mods

    def _init_stage_battle_events(
        self,
        *,
        only_infinite_spawners: bool = False,
        dispatch_create: bool = True,
        dispatch_enter_battle: bool = True,
    ) -> List[Any]:
        """挂载关卡级 BattleEvent（统一承接 pre-tech 无限补怪与进战后计时警告事件）。"""
        rt = getattr(self.sim, "vm_runtime", None)
        if rt is None:
            return []
        battle_events = list(getattr(self.runner.built_stage, "battle_events", ()))
        if not battle_events:
            return []
        rt.loader.ensure_ability_index()
        from simulator.vm.loader import CompiledCharacterSpec
        from simulator.vm.target_alias import ExecutionContext

        before_all_uids = set(rt.modifier_engine.by_uid.keys())
        already_mounted_be = set(self.bootstrap_state.mounted_battle_event_abilities)
        for be in battle_events:
            sub_type = str(getattr(be, "event_sub_type", "") or "")
            if getattr(be, "team", "") not in ("", "TeamNeutral") or sub_type in (
                "AssistEvent",
                "DummyCharacter",
            ):
                continue
            param_list = [float(p) for p in getattr(be, "param_list", ())]
            be_id = int(getattr(be, "battle_event_id", 0) or 0)
            be_spd = float(getattr(be, "effective_speed", 0.0) or 0.0)
            if only_infinite_spawners and sub_type == "BattleVersusBarWarningEvent" and be_spd > 0.0:
                continue
            raw_abilities = [str(ab_name) for ab_name in getattr(be, "ability_names", ())]
            target_abilities = [
                ab_name
                for ab_name in raw_abilities
                if ab_name not in already_mounted_be
                and ((not only_infinite_spawners) or ("SummonMonsterInfinite" in ab_name))
            ]
            if not target_abilities:
                continue
            use_countdown_entity = bool(
                (not only_infinite_spawners)
                and sub_type == "BattleVersusBarWarningEvent"
                and be_id > 0
                and be_spd > 0.0
            )
            host_id = "__LEVEL__"
            if use_countdown_entity:
                host_id = f"BattleEvent_{be_id}"
                be_ent = self.sim.get_entity(host_id)
                if be_ent is None:
                    be_ent = Entity(
                        name=host_id,
                        level=0,
                        base_speed=be_spd,
                        base_atk=100.0,
                        max_hp=1000.0,
                        current_hp=1000.0,
                        is_enemy=False,
                        is_memosprite=False,
                        is_countdown=True,
                        master_name="__LEVEL__",
                        avatar_id=be_id,
                    )
                    be_ent.is_battle_event = True  # type: ignore[attr-defined]
                    be_ent._battle_event_sub_type = sub_type  # type: ignore[attr-defined]
                    be_ent.is_unselectable = True
                    self.sim.add_entity(be_ent, trigger_battle_start=False)
                be_abilities: Dict[str, Dict[str, Any]] = {}
                be_dyn: Dict[int, float] = {}
                for ab_name in raw_abilities:
                    for check_ab_name in (ab_name, f"{ab_name}_Insert"):
                        chk_doc = rt.loader.get_ability(check_ab_name)
                        if not isinstance(chk_doc, dict):
                            continue
                        be_abilities[check_ab_name] = chk_doc
                        floats = (chk_doc.get("DynamicValues") or {}).get("Floats") or {}
                        if isinstance(floats, Mapping):
                            for h_str, entry in floats.items():
                                if not isinstance(entry, Mapping):
                                    continue
                                ri = entry.get("ReadInfo") or {}
                                if ri.get("Type") == "BattleEvent":
                                    idx = int(ri.get("Index", 0) or 0)
                                    if 0 <= idx < len(param_list):
                                        be_dyn[int(h_str)] = param_list[idx]
                be_spec = CompiledCharacterSpec(
                    unit_id=be_id,
                    is_servant=False,
                    config={},
                    abilities=be_abilities,
                    global_modifiers=rt.loader._global_mod_by_name,
                    global_templates=rt.loader._global_tpl_by_name,
                    dynamic_floats=be_dyn,
                    skill_levels={},
                )
                rt.register_character(host_id, be_spec)
                be_list = rt.named_targets.setdefault("BattleEventEntityList", [])
                if host_id not in be_list:
                    be_list.append(host_id)
            for ab_name in target_abilities:
                ab = rt.loader.get_ability(ab_name)
                if not ab:
                    continue
                for check_ab_name in (ab_name, f"{ab_name}_Insert"):
                    chk_doc = rt.loader.get_ability(check_ab_name)
                    if not isinstance(chk_doc, dict):
                        continue
                    floats = (chk_doc.get("DynamicValues") or {}).get("Floats") or {}
                    if isinstance(floats, Mapping):
                        for h_str, entry in floats.items():
                            if not isinstance(entry, Mapping):
                                continue
                            ri = entry.get("ReadInfo") or {}
                            if ri.get("Type") == "BattleEvent":
                                idx = int(ri.get("Index", 0) or 0)
                                if 0 <= idx < len(param_list):
                                    rt.set_ability_dynamic_value(
                                        host_id,
                                        str(check_ab_name),
                                        int(h_str),
                                        param_list[idx],
                                        mirror_entity=(host_id != "__LEVEL__"),
                                    )
                on_add = ab.get("OnAdd") or []
                if on_add:
                    ctx = ExecutionContext(
                        runtime=rt,
                        caster_id=host_id,
                        ability_name=ab_name,
                        ability_target_ids=(host_id,),
                        modifier_owner_id=host_id,
                    )
                    rt.executor.execute_tasks(on_add, ctx)
                if ab_name not in self.bootstrap_state.mounted_battle_event_abilities:
                    self.bootstrap_state.mounted_battle_event_abilities.append(ab_name)
                already_mounted_be.add(ab_name)
        new_be_mods = [m for m in rt.modifier_engine.by_uid.values() if m.uid not in before_all_uids]
        if dispatch_create:
            for ent in list(self.sim.entities):
                if getattr(ent, "is_countdown", False):
                    continue
                prev_max = float(self.sim.port.max_hp(ent.name)) if hasattr(self.sim, "port") else float(ent.max_hp)
                was_full = abs(float(ent.current_hp) - prev_max) <= 1.0
                if new_be_mods:
                    rt.modifier_engine.dispatch_event_to_modifiers(
                        new_be_mods,
                        "OnListenCharacterCreate",
                        param_entity_id=ent.name,
                    )
                _sync_entity_full_hp(self.sim, ent, was_full=was_full)
        if dispatch_enter_battle and new_be_mods and getattr(rt, "_battle_entered", False):
            sched = getattr(self.sim, "scheduler", None)
            if sched is not None:
                with sched.action_frame():
                    rt.modifier_engine.dispatch_event_to_modifiers(new_be_mods, "OnEnterBattle")
            else:
                rt.modifier_engine.dispatch_event_to_modifiers(new_be_mods, "OnEnterBattle")
        return new_be_mods

    def _apply_wave_ability(
        self,
        wave_index: int,
        *,
        dispatch_create: bool = True,
    ) -> List[Any]:
        """挂载当前波次配置的 Wave Ability（如 FantasticStory_Wave_Ability_0001）。"""
        rt = getattr(self.sim, "vm_runtime", None)
        if rt is None:
            return []
        waves = getattr(self.runner.built_stage.source_spec, "waves", ())
        if not (0 <= wave_index < len(waves)):
            return []
        src_wave = waves[wave_index]
        if getattr(src_wave, "clear_previous_ability", False) and self._active_wave_ability:
            prev_ab = self._active_wave_ability
            for m in list(rt.modifier_engine.get_modifiers("__LEVEL__")):
                if m.ability_name == prev_ab:
                    rt.modifier_engine.destroy_modifier(m)
            for ent in list(self.sim.entities):
                for m in list(rt.modifier_engine.get_modifiers(ent.name)):
                    if m.ability_name == prev_ab:
                        rt.modifier_engine.destroy_modifier(m)
            self._active_wave_ability = None

        ab_name = getattr(src_wave, "wave_ability", None)
        if not ab_name:
            return []
        rt.loader.ensure_ability_index()
        ab = rt.loader.get_ability(ab_name)
        if not ab:
            return []
        self._active_wave_ability = ab_name
        if wave_index == 0:
            self.bootstrap_state.active_wave0_ability = str(ab_name)
        params = getattr(src_wave, "wave_ability_params", ()) or ()
        maze_buff_param_hashes = (462955996, 59671469, 1625755410, 866240523, -1862642832)
        init_dyn = {}
        for idx, val in enumerate(params):
            if idx < len(maze_buff_param_hashes):
                h = maze_buff_param_hashes[idx]
                init_dyn[h] = float(val)
                rt.set_ability_dynamic_value(
                    "__LEVEL__", str(ab_name), h, float(val), mirror_entity=False
                )
        before_uids = {m.uid for m in rt.modifier_engine.get_modifiers("__LEVEL__")}
        on_add = ab.get("OnAdd") or []
        if on_add:
            from simulator.vm.target_alias import ExecutionContext

            ctx = ExecutionContext(
                runtime=rt,
                caster_id="__LEVEL__",
                ability_name=ab_name,
                ability_target_ids=("__LEVEL__",),
                modifier_owner_id="__LEVEL__",
                local_dynamics=dict(init_dyn),
            )
            rt.executor.execute_tasks(on_add, ctx)
        for mod in rt.modifier_engine.get_modifiers("__LEVEL__"):
            if mod.ability_name == ab_name:
                for idx, val in enumerate(params):
                    if idx < len(maze_buff_param_hashes):
                        mod.dynamic_values[maze_buff_param_hashes[idx]] = float(val)
        new_level_mods = [m for m in rt.modifier_engine.get_modifiers("__LEVEL__") if m.uid not in before_uids]
        if dispatch_create:
            for ent in list(self.sim.entities):
                if getattr(ent, "is_countdown", False):
                    continue
                prev_max = float(self.sim.port.max_hp(ent.name)) if hasattr(self.sim, "port") else float(ent.max_hp)
                was_full = abs(float(ent.current_hp) - prev_max) <= 1.0
                if new_level_mods:
                    rt.modifier_engine.dispatch_event_to_modifiers(
                        new_level_mods,
                        "OnListenCharacterCreate",
                        param_entity_id=ent.name,
                    )
                _sync_entity_full_hp(self.sim, ent, was_full=was_full)
        return new_level_mods

    def _current_wave_cycle(self) -> int:
        return self._wave_mode.current_wave_cycle(self.sim)

    def _check_cycle_aha_extra_turn(self) -> None:
        if not self._has_cycle_aha_extra_turn:
            return
        cur_cycle = self._current_wave_cycle()
        key = (self.wave, cur_cycle)
        if key not in self._triggered_aha_cycles:
            self._triggered_aha_cycles.add(key)
            record = {
                "cycle": cur_cycle,
                "av": round(self.sim.current_av, 2),
                "fixed_laugh_points": 20,
                "consumed_laugh_points": 0,
                "remaining_laugh_points": getattr(self, "laugh_points", 0),
            }
            self.aha_extra_turns.append(record)
            if cur_cycle >= 1:
                self.sim._turn_seq = getattr(self.sim, "_turn_seq", 0) + 1
                self._published_aha_turn_avs.add(round(float(self.sim.current_av), 2))
                emit_sim_event(
                    self.sim,
                    TurnBeginEvent(
                        av=round(self.sim.current_av, 2),
                        cycle=cur_cycle,
                        actor_id="阿哈",
                        actor_name="阿哈",
                        speed=0.0,
                        turn_id=self.sim._turn_seq,
                    ),
                )
            from simulator.events import AhaExtraTurnEvent

            emit_sim_event(
                self.sim,
                AhaExtraTurnEvent(
                    av=round(self.sim.current_av, 2),
                    cycle=cur_cycle,
                    fixed_laugh_points=20,
                    consumed_laugh_points=0,
                    remaining_laugh_points=getattr(self, "laugh_points", 0),
                    description=f"[AhaExtraTurn] 第 {cur_cycle} 轮开始：阿哈获得 1 个固定计入 20 笑点的额外回合（不消耗笑点）",
                )
            )

    def peek_next_interrupt_av(self, now0: float, landing_av: float) -> Optional[float]:
        """返回 (now0, landing_av) 区间内最早的关卡轮次边界或待触发阿哈事件 AV。"""
        best: Optional[float] = None
        if self._has_cycle_aha_extra_turn:
            c = 1
            wave_start = getattr(self, "_wave_start_av", 0.0)
            while True:
                if (self.wave, c) not in self._triggered_aha_cycles:
                    cyc_av = wave_start + 150.0 + 100.0 * (c - 1)
                    if now0 + 1e-6 < cyc_av < landing_av - 1e-6:
                        best = cyc_av
                    break
                c += 1
        for idx, cand in enumerate(getattr(self.sim, "aha_interrupt_avs", ())):
            if idx in self._fired_aha_interrupts:
                continue
            cand_f = float(cand)
            if now0 + 1e-6 < cand_f < landing_av - 1e-6:
                if best is None or cand_f < best:
                    best = cand_f
        return best

    def mark_interrupt_av_checked(self, av: float) -> None:
        for idx, cand in enumerate(getattr(self.sim, "aha_interrupt_avs", ())):
            if abs(float(cand) - av) <= 1e-5:
                self._fired_aha_interrupts.add(idx)

    def flush_ally_talent_heals(self) -> None:
        rt = getattr(self.sim, "vm_runtime", None)
        if rt is not None:
            hit_enemies = list(getattr(self, "_aha_hit_enemies", ()))
            if hit_enemies:
                self._aha_hit_enemies.clear()
                for ename in hit_enemies:
                    e_obj = self.sim.get_entity(ename)
                    if e_obj is not None and e_obj.current_hp > 0.0:
                        rt.modifier_engine.dispatch_event(
                            "OnAfterBeingAttacked",
                            owner_id=ename,
                            param_entity_id="阿哈",
                        )
                    e_obj = self.sim.get_entity(ename)
                    if e_obj is not None and e_obj.current_hp > 0.0:
                        rt.modifier_engine.dispatch_event(
                            "OnAfterBeingAttackedEnd",
                            owner_id=ename,
                            param_entity_id="阿哈",
                        )
            rt.modifier_engine.dispatch_event("OnListenBeforeTurnPhase1End", param_entity_id="__LEVEL__")
            rt.end_being_attacked("阿哈")
            if getattr(self, "_pending_aha_turn", False):
                self._pending_aha_turn = False
                if not getattr(self, "_suppress_aha_turn_reset", False):
                    rt.modifier_engine.dispatch_event("OnListenTurnEnd", param_entity_id="阿哈")
                    cur_ent = getattr(self.sim, "_current_turn_entity", None)
                    if cur_ent is not None:
                        rt.modifier_engine.dispatch_event("OnListenTurnBegin", param_entity_id=cur_ent.name)

    def _check_aha_special_damage_events(self) -> None:
        handler = getattr(self.sim, "aha_special_handler", None)
        if handler is not None:
            handler(self)

    def _trigger_monster_passive_abilities(self, ent: Entity, rt: Any) -> None:
        """触发怪物的入场被动能力：AbilityList 中的 *PassiveSkillInitiate 与 SkillList 中的 Passive 技能入口。"""
        try:
            mrs = self.runner.get_enemy_state(ent.name)
        except KeyError:
            return
        rt.loader.ensure_ability_index()
        from simulator.vm.target_alias import ExecutionContext

        triggered: set[str] = set()
        abilities_cfg = tuple(getattr(mrs.blueprint, "ability_list", ()) or ())
        # Pass 1: 执行 AbilityList 中所有挂载体即触发的 OnAdd（如 Boss SkillEX* / TeamFormation）
        has_stance_break_action = False
        for ab_name in abilities_cfg:
            s_ab = str(ab_name)
            if "StanceBreak_Action" in s_ab:
                has_stance_break_action = True
            if (
                not s_ab
                or s_ab.endswith("_Camera")
                or "_Camera_" in s_ab
                or "BGM" in s_ab
                or "MuteHitFly" in s_ab
                or "StanceBreak_Action" in s_ab
            ):
                continue
            ab = rt.loader.get_ability(s_ab)
            if not isinstance(ab, dict) or not ab.get("OnAdd"):
                continue
            add_key = (ent.name, s_ab)
            if add_key in rt._added_abilities:
                continue
            rt._added_abilities.add(add_key)
            ctx = ExecutionContext(
                runtime=rt,
                caster_id=ent.name,
                ability_name=s_ab,
                ability_target_ids=(ent.name,),
                modifier_owner_id=ent.name,
            )
            rt.executor.execute_tasks(ab.get("OnAdd", []), ctx)

        # Pass 2: 触发 PassiveSkillInitiate（若仅有 OnAdd 且上面已触发则会跳过重复）
        for ab_name in abilities_cfg:
            s_ab = str(ab_name)
            if "PassiveSkillInitiate" in s_ab and s_ab not in triggered:
                triggered.add(s_ab)
                rt.trigger_ability(caster_id=ent.name, ability_name=s_ab, target_ids=(ent.name,))
        sl = self.ai_loader.stage_loader
        tmpl = sl.monster_templates.get(
            int(getattr(mrs.blueprint, "monster_template_id", 0)), {}
        )
        cfg_path = sl.resolve_monster_json_config_path(tmpl)
        if cfg_path:
            char_cfg = sl._load_char_config(cfg_path)
            for sk_item in char_cfg.get("SkillList", ()) or ():
                if not isinstance(sk_item, dict):
                    continue
                if (
                    sk_item.get("SkillType") != "Passive"
                    and sk_item.get("UseType") != "Passive"
                    and not str(sk_item.get("Name", "")).startswith("PassiveSkill")
                ):
                    continue
                entry_ab = str(sk_item.get("EntryAbility") or "")
                if "StanceBreak_Action" in entry_ab:
                    has_stance_break_action = True
                if (
                    entry_ab
                    and entry_ab not in triggered
                    and "BGM" not in entry_ab
                    and "MuteHitFly" not in entry_ab
                    and "StanceBreak_Action" not in entry_ab
                ):
                    triggered.add(entry_ab)
                    rt.trigger_ability(caster_id=ent.name, ability_name=entry_ab, target_ids=(ent.name,))
        if has_stance_break_action and rt.loader.get_ability("Monster_Common_PassiveSkill_StanceBreak_Action") is not None:
            rt.modifier_engine.add_modifier(
                owner_id=ent.name,
                caster_id=ent.name,
                mod_name="Local_ListenRedStance",
                ability_name="Monster_Common_PassiveSkill_StanceBreak_Action",
            )

    def _flush_ready_battle_events(self) -> None:
        """结算入场即就绪（distance_remaining == 0）的非傀儡 BattleEvent（如 20041 进场召唤胚芽）。"""
        rt = getattr(self.sim, "vm_runtime", None)
        if rt is None:
            return
        for be_name in list(rt.named_targets.get("BattleEventEntityList", ())):
            be_ent = self.sim.get_entity(be_name)
            if (
                be_ent is not None
                and be_ent is not getattr(self.sim, "_current_turn_entity", None)
                and getattr(be_ent, "is_countdown", False)
                and not getattr(be_ent, "is_dummy", False)
                and be_ent.distance_remaining <= 1e-6
            ):
                if hasattr(self.sim, "_ready_queue") and be_name in self.sim._ready_queue:
                    self.sim._ready_queue.remove(be_name)
                if hasattr(self.sim, "_natural_due_names"):
                    self.sim._natural_due_names.discard(be_name)
                rt.modifier_engine.dispatch_event("OnPhase1", owner_id=be_name)
                sched = getattr(self.sim, "scheduler", None)
                if sched is not None:
                    sched.drain_at_boundary()
                be_ent.distance_remaining = 10000.0
        self.sync_spawned_entities()

    def _init_wave_monster_battle_events(
        self,
        entities: Sequence[Entity],
        wave_index: int,
        *,
        flush_ready_events: bool = True,
    ) -> None:
        """通用初始化当前波次怪物的 DynamicValues、触发入场被动，并按需结算立即就绪的 BattleEvent（如 20041 进场召唤胚芽）。"""
        rt = getattr(self.sim, "vm_runtime", None)
        if rt is None:
            return
        for ent in entities:
            kit = getattr(ent, "kit", None)
            if kit is not None and hasattr(kit, "_ensure_monster_dynamic_values"):
                kit._ensure_monster_dynamic_values(rt)
            self._trigger_monster_passive_abilities(ent, rt)

        self.sync_spawned_entities()
        if flush_ready_events:
            self._flush_ready_battle_events()
        pending_entry = getattr(self, "_entry_weakness_break", None) if wave_index == 0 else None
        if pending_entry is not None:
            entry_elem, entry_toughness, applied_names = pending_entry
            if entry_elem and entry_toughness > 0.0:
                for ent in self.sim.entities:
                    if getattr(ent, "is_enemy", False) and ent.name not in applied_names:
                        applied_names.add(ent.name)
                        if entry_elem in getattr(ent, "weaknesses", ()):
                            ent.current_toughness = max(0.0, ent.current_toughness - float(entry_toughness))
            self._entry_weakness_break = None

    def on_turn_begin(self, event: TurnBeginEvent) -> None:
        self._check_aha_special_damage_events()
        actor_ent = self.sim.get_entity(event.actor_name)
        if actor_ent is not None and getattr(actor_ent, "is_countdown", False):
            sched = getattr(self.sim, "scheduler", None)
            if sched is not None and sched.has_pending():
                sched.drain_at_boundary()
                self.sync_spawned_entities()

    @property
    def wave(self) -> int:
        return self.runner.state.wave_index + 1

    def _get_ai_spec(self, monster_id: int, wave_index: int) -> CompiledMonsterAISpec:
        if monster_id in self._ai_cache:
            return self._ai_cache[monster_id]
        src_wave = self.runner.built_stage.source_spec.waves[wave_index]
        for m in src_wave.monsters:
            if m.monster_id == monster_id:
                spec = self.ai_loader.compile_monster_ai(m)
                self._ai_cache[monster_id] = spec
                return spec
        if monster_id in src_wave.summon_monsters:
            spec = self.ai_loader.compile_monster_ai(src_wave.summon_monsters[monster_id])
            self._ai_cache[monster_id] = spec
            return spec
        try:
            m_spec = self.runner.factory.stage_loader.compile_monster(
                monster_id, level=src_wave.monster_level
            )
            spec = self.ai_loader.compile_monster_ai(m_spec)
            self._ai_cache[monster_id] = spec
            return spec
        except Exception:
            pass
        raise KeyError(f"Monster {monster_id} not found in wave {wave_index} of stage {self.stage_id}")

    def _sync_enemy_order(self) -> None:
        living_runner_enemies = [m.entity for m in self.runner.state.enemies if m.entity.current_hp > 0.0]
        runner_enemy_names = {e.name for e in living_runner_enemies}
        allies = [e for e in self.sim.entities if not getattr(e, "is_enemy", False)]
        other_enemies = [e for e in self.sim.entities if getattr(e, "is_enemy", False) and e.name not in runner_enemy_names]
        self.sim.entities[:] = allies + living_runner_enemies + other_enemies
        if hasattr(self.sim, "_rebuild_entity_cache"):
            self.sim._rebuild_entity_cache()

    def sync_spawned_entities(self) -> List[Entity]:
        sim_names = {e.name for e in self.sim.entities}
        new_entities = [
            mrs.entity
            for mrs in self.runner.state.enemies
            if mrs.entity.name not in sim_names and mrs.entity.current_hp > 0.0
        ]
        if new_entities:
            new_entities.sort(key=lambda e: getattr(e, "_runner_spawn_order", 0))
            self.attach_kits_to_entities(new_entities, self.runner.state.wave_index)
            rt = getattr(self.sim, "vm_runtime", None)
            for ent in new_entities:
                if getattr(ent, "kit", None) is not None:
                    ent.kit.port = self.port
                    if rt is not None and hasattr(ent.kit, "_ensure_monster_dynamic_values"):
                        ent.kit._ensure_monster_dynamic_values(rt)
                self.sim.add_entity(ent, trigger_battle_start=True)
                if rt is not None:
                    if not getattr(self.sim, "battle_started", False):
                        rt.modifier_engine.dispatch_event(
                            "OnListenCharacterCreate",
                            owner_id="__LEVEL__",
                            param_entity_id=ent.name,
                        )
                    if getattr(ent, "is_enemy", False) and hasattr(self.sim, "port"):
                        _sync_entity_full_hp(self.sim, ent, was_full=True)
                    self._trigger_monster_passive_abilities(ent, rt)
            self._sync_enemy_order()
        return new_entities

    def attach_kits_to_entities(self, entities: Sequence[Entity], wave_index: int) -> None:
        for ent in entities:
            mid = int(getattr(ent, "monster_id", 0))
            if mid <= 0:
                continue
            ai_spec = self._get_ai_spec(mid, wave_index)
            ent.kit = DataDrivenEnemyKit(
                owner_id=ent.name,
                port=self.port,
                ai_spec=ai_spec,
                runner=self.runner,
            )

    def summon_enemy(
        self,
        caster_name: str,
        summon_task: Mapping[str, Any],
        *,
        dynamic_resolver: Optional[Any] = None,
    ) -> List[Entity]:
        spawned = self.runner.execute_summon_monster(
            caster_name,
            summon_task,
            dynamic_resolver=dynamic_resolver,
            summon_id_provider=getattr(self.sim, "summon_id_provider", None),
            current_av=float(getattr(self.sim, "current_av", 0.0)),
        )
        widx = self.runner.state.wave_index
        self.attach_kits_to_entities(spawned, widx)
        rt = getattr(self.sim, "vm_runtime", None)
        for ent in spawned:
            if getattr(ent, "kit", None) is not None:
                ent.kit.port = self.port
                if rt is not None and hasattr(ent.kit, "_ensure_monster_dynamic_values"):
                    ent.kit._ensure_monster_dynamic_values(rt)
            self.sim.add_entity(ent, trigger_battle_start=True)
            if rt is not None:
                self._trigger_monster_passive_abilities(ent, rt)
        self._sync_enemy_order()
        return spawned

    def _resolve_enemy_target(self, target_name: str) -> Optional[Entity]:
        ent = self.sim.get_entity(target_name)
        if ent is not None and ent.current_hp > 0:
            return ent
        if "_g1_" in target_name:
            alt = target_name.replace("_g1_", "_")
            ent = self.sim.get_entity(alt)
            if ent is not None and ent.current_hp > 0:
                return ent
        elif "_g2_" in target_name:
            alt = target_name.replace("_g2_", "_")
            ent = self.sim.get_entity(alt)
            if ent is not None and ent.current_hp > 0:
                return ent
        for e in self.sim.entities:
            if e.is_enemy and e.current_hp > 0 and e.name == target_name:
                return e
        return None

    def apply_aha_hp_damage(self, target_name: str, dmg: float) -> float:
        self._pending_aha_turn = True
        av_key = round(float(self.sim.current_av), 2)
        if av_key not in self._published_aha_turn_avs:
            self._published_aha_turn_avs.add(av_key)
            self.sim._turn_seq = getattr(self.sim, "_turn_seq", 0) + 1
            emit_sim_event(
                self.sim,
                TurnBeginEvent(
                    av=av_key,
                    cycle=int(self.sim.current_cycle),
                    actor_id="阿哈",
                    actor_name="阿哈",
                    speed=0.0,
                    turn_id=self.sim._turn_seq,
                ),
            )
        ent = self._resolve_enemy_target(target_name)
        if ent is None or ent.current_hp <= 0:
            return 0.0
        if not hasattr(self, "_aha_hit_enemies"):
            self._aha_hit_enemies: set[str] = set()
        self._aha_hit_enemies.add(ent.name)
        if dmg <= 0.0:
            return 0.0
        kit = getattr(ent, "kit", None)
        effective_dmg = dmg
        vm_rt = getattr(self.sim, "vm_runtime", None)
        gluttony_div = 1.0
        if vm_rt is not None:
            from simulator.vm.expr import dotnet_hash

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
        self.aha_special_damage += dmg
        if actual > 0.0:
            if vm_rt is not None:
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
                try:
                    mrs = self.runner.get_enemy_state(ent.name)
                    if getattr(mrs, "_limbo_pending", False):
                        setattr(mrs, "_limbo_pending", False)
                        vm_rt.modifier_engine.dispatch_event("OnLimboWaitHeal", owner_id=ent.name, param_entity_id="阿哈")
                except KeyError:
                    pass
        if ent.current_hp <= 0.0:
            vm_rt = getattr(self.sim, "vm_runtime", None)
            if vm_rt is not None:
                vm_rt.modifier_engine.dispatch_event("OnBeforeDying", owner_id=ent.name, param_entity_id="阿哈")
                vm_rt.modifier_engine.destroy_all_for_entity(ent.name)
            emit_sim_event(
                self.sim,
                EnemyDefeatedEvent(
                    av=float(self.sim.current_av),
                    cycle=int(self.sim.current_cycle),
                    attacker_name="阿哈",
                    target_name=ent.name,
                ),
            )
            self.runner.state.enemies = [
                m for m in self.runner.state.enemies if m.entity.name != ent.name
            ]
            self.sim.entities[:] = [
                e for e in self.sim.entities if e is not ent
            ]
        return actual

    def apply_aha_ally_chip_hit(self, target_name: str) -> None:
        """阿哈回合伴生 1.0 基础伤害 (Lv.95 DEF 减免) 与 +2.0 基础受击回能。"""
        self._pending_aha_turn = True
        ent = self.sim.get_entity(target_name)
        if ent is None or ent.current_hp <= 0:
            return
        sm = getattr(self.sim, "status_mgr", None)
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
            vm_rt = getattr(self.sim, "vm_runtime", None)
            if vm_rt is not None:
                vm_rt.lifecycle.open_enemy_attack = "阿哈"
                vm_rt.modifier_engine.dispatch_event("OnBeforeBeingHitAll", owner_id=ent.name, param_entity_id="阿哈")
                emit_sim_event(self.sim, HPLostEvent(
                    av=round(self.sim.current_av, 2),
                    cycle=self.sim.current_cycle,
                    entity_name=ent.name,
                    amount=actual,
                    hp_left=ent.current_hp,
                    cause="attack_damage",
                ))
                vm_rt.modifier_engine.dispatch_event("OnAfterBeingHitAll", owner_id=ent.name, param_entity_id="阿哈")
        energy_target = ent
        if getattr(ent, "is_memosprite", False) and getattr(ent, "max_energy", 0.0) <= 0.0:
            master_name = getattr(ent, "master_name", None)
            if master_name:
                m_ent = self.sim.get_entity(master_name)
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

    def trigger_monster_phase_transition(
        self,
        monster_name: str,
        *,
        mode: str = "Inc",
        value: Optional[int] = None,
    ) -> int:
        old_phase: Optional[int] = None
        old_hp: Optional[float] = None
        max_phase: Optional[int] = None
        was_broken_before = False
        was_limbo_before = False
        try:
            mrs_before = self.runner.get_enemy_state(monster_name)
            old_phase = mrs_before.phase
            max_phase = mrs_before.max_phase
            old_hp = float(mrs_before.entity.current_hp)
            was_broken_before = bool(mrs_before.entity.is_broken)
            was_limbo_before = bool(getattr(mrs_before.entity, "_vm_limbo_pending", False))
        except KeyError:
            pass
        rt = getattr(self.sim, "vm_runtime", None)
        will_change = True
        if old_phase is not None and max_phase is not None:
            raw_next = (old_phase + 1) if mode == "Inc" else int(value if value is not None else 1)
            clamped_next = max(1, min(max_phase, raw_next))
            will_change = clamped_next != old_phase
        if rt is not None and will_change:
            from simulator.vm.target_alias import ExecutionContext

            rt.executor.execute_tasks(
                [
                    {
                        "$type": "RPG.GameCore.TriggerModifierCustomEvent",
                        "TargetType": {
                            "$type": "RPG.GameCore.TargetAlias",
                            "Alias": "BattleAllEntity.GetAliveOrLimbo",
                        },
                        "IncludeLimbo": True,
                        "EventType": {"EnumIndex": 4, "Value": 13},
                    }
                ],
                ExecutionContext(
                    runtime=rt,
                    caster_id=monster_name,
                    modifier_owner_id=monster_name,
                ),
            )
        new_phase = self.runner.set_monster_phase(monster_name, mode=mode, value=value)
        if old_phase is not None and new_phase == old_phase:
            return new_phase
        ent = self.sim.get_entity(monster_name)
        if ent is not None and isinstance(getattr(ent, "kit", None), DataDrivenEnemyKit):
            ent.kit.sync_phase(new_phase)
        if rt is not None:
            if was_broken_before and ent is not None and not getattr(ent, "is_broken", False):
                # Official Monster_ChangePhase triggers ExitBreakState while the entity is still
                # in pre-heal limbo, so AliveOnly=True modifiers added in OnListenEndBreak skip it.
                restore_limbo = was_limbo_before and old_hp is not None
                if restore_limbo:
                    saved_hp_after_phase = float(ent.current_hp)
                    saved_limbo_after_phase = bool(getattr(ent, "_vm_limbo_pending", False))
                    ent.current_hp = float(old_hp)
                    ent._vm_limbo_pending = True
                try:
                    rt.modifier_engine.dispatch_event(
                        "OnEndBreak",
                        owner_id=monster_name,
                        param_entity_id=monster_name,
                    )
                    rt.modifier_engine.dispatch_event(
                        "OnListenEndBreak",
                        param_entity_id=monster_name,
                    )
                finally:
                    if restore_limbo:
                        ent.current_hp = saved_hp_after_phase
                        ent._vm_limbo_pending = saved_limbo_after_phase
            if ent is not None:
                from simulator.effects import sync_hp_shared_subtargets

                sync_hp_shared_subtargets(self.sim, ent)
                if old_hp is not None and float(ent.current_hp) > old_hp + 1e-6:
                    delta_hp = float(ent.current_hp) - old_hp
                    rt.modifier_engine.dispatch_event(
                        "OnHPChange",
                        owner_id=monster_name,
                        param_entity_id=monster_name,
                        change_value=delta_hp,
                    )
                    rt.modifier_engine.dispatch_event(
                        "OnListenHPChange",
                        param_entity_id=monster_name,
                        change_value=delta_hp,
                    )
            restore_limbo_phase = was_limbo_before and ent is not None and old_hp is not None
            if restore_limbo_phase:
                saved_hp_phase = float(ent.current_hp)
                saved_limbo_phase = bool(getattr(ent, "_vm_limbo_pending", False))
                ent.current_hp = float(old_hp)
                ent._vm_limbo_pending = True
            try:
                rt.modifier_engine.dispatch_event(
                    "OnMonsterPhaseChanged",
                    owner_id=monster_name,
                    param_entity_id=monster_name,
                )
                rt.modifier_engine.dispatch_event(
                    "OnListenMonsterPhaseChanged",
                    param_entity_id=monster_name,
                )
            finally:
                if restore_limbo_phase:
                    ent.current_hp = saved_hp_phase
                    ent._vm_limbo_pending = saved_limbo_phase
            change_phase_mods = [
                m
                for m in rt.modifier_engine.get_modifiers(monster_name)
                if not m._destroyed and "CustomEvent_MonsterChangePhaseTrigger" in m.behavior_flags
            ]
            for mod in change_phase_mods:
                if mod._destroyed:
                    continue
                cb_ctx = ExecutionContext(
                    runtime=rt,
                    caster_id=mod.caster_id,
                    ability_name=mod.ability_name,
                    modifier_owner_id=mod.owner_id,
                    modifier_instance=mod,
                    param_entity_id=monster_name,
                    custom_strings=dict(mod.custom_strings),
                    custom_event_type=(4, 8),
                )
                rt.modifier_engine.dispatch_modifier_callbacks(mod, "OnCustomEvent", cb_ctx)
            if ent is not None:
                rt.modifier_engine._recompute_dirty_hp_ratio(monster_name)
            diag_cb = getattr(rt.sim, "timeline_diag_cb", None)
            if callable(diag_cb):
                enemy_ids = [
                    e.name for e in getattr(rt.sim, "entities", ()) if getattr(e, "is_enemy", False)
                ]
                if monster_name not in enemy_ids:
                    enemy_ids.insert(0, monster_name)
                diag_cb(
                    "PHASE_D",
                    f"monster={monster_name} phase={new_phase} {rt.modifier_engine.format_dirty_hp_diag(enemy_ids)}",
                )
        return new_phase

    def _has_vm_infinite_summon(self) -> bool:
        """检查关卡是否启用了 VM 无限波次补怪监听 Modifier。"""
        rt_inf = getattr(self.sim, "vm_runtime", None)
        return bool(
            rt_inf is not None
            and (
                rt_inf.modifier_engine.has_modifier(
                    "__LEVEL__", "BattleEventAbility_SummonMonsterInfinite_Modifier"
                )
                or any(
                    rt_inf.modifier_engine.has_modifier(
                        e.name, "BattleEventAbility_SummonMonsterInfinite_Modifier"
                    )
                    for e in self.sim.entities
                    if getattr(e, "is_battle_event", False)
                )
            )
        )

    def can_advance_cleared_wave(
        self,
        *,
        has_vm_infinite_summon: bool,
        ignore_draining: bool = False,
    ) -> bool:
        """切波三栅栏联合校验：全灭 + 无亡语/limbo + 无限波池真正耗尽 + 当前原子动作帧已结束。"""
        living_formation_enemies = [
            e for e in self.runner.living_enemies() if not getattr(e, "_is_stage_controller", False)
        ]
        if living_formation_enemies:
            return False

        rt = getattr(self.sim, "vm_runtime", None)
        lc = getattr(rt, "lifecycle", None) if rt is not None else None
        sched = getattr(self.sim, "scheduler", None)

        # 栅栏 1：亡语/limbo 悬停态、待执行亡语动作或延后插入死亡未清空时，严禁切波
        for ent in getattr(self.sim, "entities", ()):
            if (
                getattr(ent, "_in_deathrattle_limbo", False)
                or int(getattr(ent, "_pending_deathrattle_actions", 0) or 0) > 0
                or getattr(ent, "_deferred_insert_death_killer", "")
            ):
                return False
        for mrs in self.runner.state.enemies:
            m_ent = mrs.entity
            if (
                getattr(m_ent, "_in_deathrattle_limbo", False)
                or int(getattr(m_ent, "_pending_deathrattle_actions", 0) or 0) > 0
                or getattr(m_ent, "_deferred_insert_death_killer", "")
            ):
                return False
        if lc is not None and int(getattr(lc, "pending_deathrattle_together", 0) or 0) > 0:
            return False
        if sched is not None and sched.has_pending_deathrattle_or_limbo():
            return False

        # 栅栏 2：无限波次切波必须等待补怪池真正耗尽且无待执行 MonsterSummon
        if (
            self.runner.built_stage.source_spec.stage_infinite_group_id is not None
            and has_vm_infinite_summon
        ):
            if not self.runner.is_infinite_wave_pool_exhausted():
                return False
            if sched is not None and sched.has_pending_summon():
                return False

        # 栅栏 3：必须处于原子动作帧外部且未在 drain / after_attack 循环内部
        if sched is not None and (
            (not ignore_draining and getattr(sched, "_draining", False))
            or getattr(sched, "_action_frame_depth", 0) > 0
        ):
            return False
        if lc is not None and getattr(lc, "in_after_attack", False):
            return False

        return True

    def is_next_wave_ready_for_transition(self) -> bool:
        """只读校验：当前波次是否已满足切波条件且仍有下一波等待生成（供调度器在 drain 边界让位，不触发重入）。"""
        if self.runner.state.wave_index + 1 >= self.runner.built_stage.num_waves:
            return False
        return self.can_advance_cleared_wave(
            has_vm_infinite_summon=self._has_vm_infinite_summon(),
            ignore_draining=True,
        )

    def after_step(self) -> None:
        # 0. Aha cycle check & special damage check
        self._check_cycle_aha_extra_turn()
        self._check_aha_special_damage_events()

        # 1. Cycle boundary check
        cur_cycle = self.sim.current_cycle
        if cur_cycle > self._last_cycle:
            self._last_cycle = cur_cycle
            self.runner.on_cycle_boundary(cur_cycle, current_av=self.sim.current_av)

        # 2. Enforce LockHP on active enemies
        for mrs in list(self.runner.state.enemies):
            if mrs.lock_hp_ratio is not None and mrs.entity.current_hp > 0.0:
                self.runner.enforce_lock_hp(mrs.entity.name)

        # 3. Infinite wave slot refill if wave not yet cleared (legacy fallback when VM SummonMonsterInfinite is not active)
        src_wave = self.runner.built_stage.source_spec.waves[self.runner.state.wave_index]
        has_vm_infinite_summon = self._has_vm_infinite_summon()
        if (
            self.runner.built_stage.source_spec.stage_infinite_group_id is not None
            and not has_vm_infinite_summon
            and src_wave.max_monster_count > 0
            and 0 < len(self.runner.living_enemies()) < src_wave.max_monster_count
        ):
            refilled = self.runner.refill_infinite_wave_slot()
            self.attach_kits_to_entities(refilled, self.runner.state.wave_index)
            for ent in refilled:
                self.sim.add_entity(ent, trigger_battle_start=True)

        # 4. Wave clearance & transition
        if self.can_advance_cleared_wave(has_vm_infinite_summon=has_vm_infinite_summon):
            # 清理非参战控制器实体（如 8003060 虚构集合体）
            rt_clr = getattr(self.sim, "vm_runtime", None)
            for mrs in list(self.runner.state.enemies):
                if getattr(mrs.entity, "_is_stage_controller", False):
                    mrs.entity.current_hp = 0.0
                    if rt_clr is not None:
                        rt_clr.modifier_engine.destroy_all_for_entity(mrs.entity.name)
            # Remove defeated enemies from TurnSimulator's active entities before spawning next wave
            next_wave_entities = self.runner.advance_wave_if_cleared(current_av=self.sim.current_av)
            if next_wave_entities is not None:
                self._wave_start_av = float(self.sim.current_av)
                setattr(self.sim, "current_wave", int(self.runner.state.wave_index) + 1)
                self.sim.entities[:] = [
                    e for e in self.sim.entities if not e.is_enemy or e.current_hp > 0.0
                ]
                if self._is_moc:
                    for ent in self.sim.entities:
                        if (
                            not ent.is_enemy
                            and ent.current_hp > 0.0
                            and ent.speed > 0.0
                            and ent.distance_remaining < 1e5
                        ):
                            ent.distance_remaining = 10000.0
                    if hasattr(self.sim, "_ready_queue"):
                        self.sim._ready_queue.clear()
                rt_wave = getattr(self.sim, "vm_runtime", None)
                self.attach_kits_to_entities(next_wave_entities, self.runner.state.wave_index)
                for ent in next_wave_entities:
                    if getattr(ent, "kit", None) is not None:
                        ent.kit.port = self.port
                        if rt_wave is not None and hasattr(ent.kit, "_ensure_monster_dynamic_values"):
                            ent.kit._ensure_monster_dynamic_values(rt_wave)
                    self.sim.add_entity(ent, trigger_battle_start=True)
                self._apply_wave_ability(self.runner.state.wave_index)
                self._init_wave_monster_battle_events(
                    next_wave_entities,
                    self.runner.state.wave_index,
                    flush_ready_events=False,
                )
                rt = getattr(self.sim, "vm_runtime", None)
                if rt is not None:
                    sched = getattr(self.sim, "scheduler", None)
                    # 官方 AST 规范：波次怪物入场时在原子帧内先派发 OnWaveMonster（挂载波次 Buff 并入队跨波次追击），
                    # 再派发 OnEnterBattle（如流萤进波秘技砸地先于跨波次追击结算），避免事件中途提前 drain，最后统一排空并同步实体。
                    if sched is not None:
                        with sched.action_frame():
                            rt.modifier_engine.dispatch_event("OnWaveMonster")
                            if getattr(rt, "_battle_entered", False) and next_wave_entities:
                                rt.modifier_engine.dispatch_event("OnEnterBattle")
                    else:
                        rt.modifier_engine.dispatch_event("OnWaveMonster")
                        if getattr(rt, "_battle_entered", False) and next_wave_entities:
                            rt.modifier_engine.dispatch_event("OnEnterBattle")
                    if sched is not None and sched.has_pending():
                        sched.drain_at_boundary()
                        self.sync_spawned_entities()
                self._flush_ready_battle_events()
                if (
                    rt is not None
                    and self.runner.built_stage.source_spec.stage_infinite_group_id is None
                ):
                    # 非虚构无限波次（如忘却/异相多波次，见 220255 L1336、221208 L1461、131019 L1151）：
                    # 新波次入场会触发一次 turn_owner=null 的 OnTurnBegin，用于重置每回合限制标记；
                    # 虚构叙事（stage_infinite_group_id != None）在当前回合内无缝刷波（见 060208 L1743、232910 L1340），不触发 OnTurnBegin。
                    rt.modifier_engine.dispatch_event("OnListenTurnBegin", param_entity_id="__LEVEL__")

    def drain_opening_actions(self) -> None:
        """排空开战进场（OnEnterBattle）入队的插队/自动技，同步新召唤实体，并结算入场即就绪的 BattleEvent（如 20041/20045）。"""
        sched = getattr(self.sim, "scheduler", None)
        if sched is not None and sched.has_pending():
            sched.drain_at_boundary(auto_ult=False)
            self.sync_spawned_entities()
        self._flush_ready_battle_events()

    def ensure_stage_ability_elation(self, allies: Sequence[Any], *, phase: str) -> bool:
        """按需挂载 StageAbility_Elation，并把挂载阶段与触发原因记录到 bootstrap_state。"""
        rt = getattr(self.sim, "vm_runtime", None)
        mounted, reason = _mount_stage_ability_elation(rt, self.runner, allies)
        if mounted:
            self.bootstrap_state.elation_mounted = True
            self.bootstrap_state.elation_mount_phase = phase
            self.bootstrap_state.elation_trigger_reason = reason
        elif (
            not self.bootstrap_state.elation_mounted
            and rt is not None
            and rt.modifier_engine.get_modifiers("__LEVEL__", "MLevel_Elation_Common")
        ):
            self.bootstrap_state.elation_mounted = True
        return mounted

    def mount_stage_ability_elation_if_needed(
        self,
        *,
        phase: str = "runtime",
        reason: str = "elation_point",
    ) -> bool:
        """运行期检测到欢愉点变动时，按需懒挂载 StageAbility_Elation。"""
        rt = getattr(self.sim, "vm_runtime", None)
        if rt is None or getattr(rt, "loader", None) is None:
            return False
        if rt.modifier_engine.get_modifiers("__LEVEL__", "MLevel_Elation_Common"):
            self.bootstrap_state.elation_mounted = True
            return False
        if rt.loader.get_ability("StageAbility_Elation") is None:
            return False
        rt.trigger_ability(
            caster_id="__LEVEL__",
            ability_name="StageAbility_Elation",
            target_ids=("__LEVEL__",),
        )
        added = rt.modifier_engine.get_modifiers("__LEVEL__", "MLevel_Elation_Common")
        if added and getattr(rt, "_battle_entered", False):
            rt.modifier_engine.dispatch_event_to_modifiers(added, "OnEnterBattle")
        self.bootstrap_state.elation_mounted = True
        self.bootstrap_state.elation_mount_phase = phase
        self.bootstrap_state.elation_trigger_reason = reason
        return bool(added)

    def run_pre_tech_bootstrap(
        self,
        *,
        wave0_enemies: Sequence[Entity],
        extra_maze_buff_ids: Sequence[int],
        entry_elem: Optional[str],
        entry_toughness: float,
        use_vm_enter_battle_stance: bool,
        enter_battle_ab_name: str,
        team_leader: Optional[str],
        pre_battle_hook: Optional[Any],
    ) -> None:
        """执行战前秘技前 4 个声明式阶段：绑定上下文/队长、挂载词条规则、波次/补怪与首波怪初始化。"""
        from simulator.vm.runtime import ensure_vm_runtime

        sim_inst = self.sim
        bootstrap = self.bootstrap_state
        bootstrap.pre_tech_active = True
        bootstrap.entry_element = entry_elem
        bootstrap.entry_toughness = float(entry_toughness)
        bootstrap.use_vm_enter_battle_stance = bool(use_vm_enter_battle_stance)

        # Phase 1: bind_context_and_team_leader
        sim_inst._entry_element = entry_elem
        setattr(sim_inst, "current_wave", 1)
        setattr(sim_inst, "_stage_runner", self.runner)
        allies_pre = [
            e
            for e in sim_inst.entities
            if not getattr(e, "is_enemy", False) and not getattr(e, "is_countdown", False)
        ]
        rt = ensure_vm_runtime(sim_inst, loader=self.runner.factory.game_loader)
        rt.loader.ensure_ability_index()
        for e in allies_pre:
            kit = getattr(e, "kit", None)
            if kit is not None and hasattr(kit, "_ensure_registered"):
                kit._ensure_registered(trigger_passives=False)
        if (
            any(hasattr(getattr(e, "kit", None), "_ensure_registered") for e in allies_pre)
            and allies_pre
            and rt.loader.get_global_modifier("StageAbility_MazeCommon_EnterBattle_MarkTeamLeader") is not None
        ):
            leader_ent = allies_pre[0]
            if team_leader:
                leader_base = team_leader.split("_", 1)[0]
                for ent_cand in allies_pre:
                    if ent_cand.name == team_leader or ent_cand.name == leader_base:
                        leader_ent = ent_cand
                        break
            rt.modifier_engine.add_modifier(
                owner_id=leader_ent.name,
                caster_id="__LEVEL__",
                mod_name="StageAbility_MazeCommon_EnterBattle_MarkTeamLeader",
                ability_name="StageAbility_MazeCommon_EnterBattle_CheckTeamLeader",
            )
            if use_vm_enter_battle_stance and enter_battle_ab_name and entry_toughness > 0.0:
                eb_caster = leader_ent
                if entry_elem and str(getattr(eb_caster, "element", "") or "").capitalize() != entry_elem:
                    for ent_cand in allies_pre:
                        if str(getattr(ent_cand, "element", "") or "").capitalize() == entry_elem:
                            eb_caster = ent_cand
                            break
                rt.trigger_ability(
                    caster_id=eb_caster.name,
                    ability_name=enter_battle_ab_name,
                    target_ids=(eb_caster.name,),
                )
                eb_mod_name = f"{enter_battle_ab_name}_Modifier"
                for m_eb in rt.modifier_engine.get_modifiers(eb_caster.name):
                    if m_eb.name == eb_mod_name:
                        m_eb.dynamic_values[-1699110901] = 0.0
                        m_eb.dynamic_values[1486738352] = float(entry_toughness)
                        m_eb.dynamic_values[-1763421411] = float(entry_toughness)
                        break
        bootstrap.mark_phase("bind_context_and_team_leader")

        # Phase 2: mount_common_rules_and_affixes
        if rt.loader.get_ability("StageAbility_BattleCommonRule") is not None:
            rt.trigger_ability(
                caster_id="__LEVEL__",
                ability_name="StageAbility_BattleCommonRule",
                target_ids=("__LEVEL__",),
            )
        self._init_stage_affix_abilities(
            extra_maze_buff_ids=extra_maze_buff_ids,
            entities=allies_pre,
            dispatch_create=False,
            dispatch_enter_battle=False,
        )
        bootstrap.mark_phase("mount_common_rules_and_affixes")

        # Phase 3: mount_wave0_and_infinite_spawners
        self._apply_wave_ability(0, dispatch_create=False)
        self._init_stage_battle_events(
            only_infinite_spawners=True,
            dispatch_create=False,
            dispatch_enter_battle=False,
        )
        self.ensure_stage_ability_elation(allies_pre, phase="pre_tech")
        bootstrap.pre_setup_level_uids.update(m.uid for m in rt.modifier_engine.get_modifiers("__LEVEL__"))
        for ent in list(sim_inst.entities):
            if getattr(ent, "is_countdown", False):
                continue
            rt.modifier_engine.dispatch_event("OnListenCharacterCreate", param_entity_id=ent.name)
            bootstrap.char_create_dispatched.add(ent.name)
            _sync_entity_full_hp(sim_inst, ent, was_full=True)
        bootstrap.mark_phase("mount_wave0_and_infinite_spawners")

        # Phase 4: init_wave0_enemies_and_monster_be
        if (not use_vm_enter_battle_stance) and entry_elem and entry_toughness > 0.0:
            self._entry_weakness_break = (
                entry_elem,
                float(entry_toughness),
                {e.name for e in wave0_enemies},
            )
        self.attach_kits_to_entities(wave0_enemies, wave_index=0)
        self._init_wave_monster_battle_events(
            wave0_enemies,
            wave_index=0,
            flush_ready_events=False,
        )
        bootstrap.initialized_wave0_enemies.update(e.name for e in wave0_enemies)
        for ent in list(sim_inst.entities):
            if getattr(ent, "is_enemy", False) and not getattr(ent, "is_countdown", False):
                bootstrap.entered_battle_enemies.add(ent.name)
                bootstrap.char_create_dispatched.add(ent.name)
        if callable(pre_battle_hook):
            pre_battle_hook(sim_inst)
        bootstrap.mark_phase("init_wave0_enemies_and_monster_be")

    def run_post_enter_bootstrap(
        self,
        *,
        wave0_enemies: Sequence[Entity],
        entry_elem: Optional[str],
        entry_toughness: float,
        defer_opening_drain: bool,
    ) -> None:
        """执行进战后 3 个声明式阶段：激活其余关卡能力/BattleEvent、同步首波实体与欢愉规则、排空开场动作。"""
        sim = self.sim
        bootstrap = self.bootstrap_state
        bootstrap.entry_element = entry_elem
        bootstrap.entry_toughness = float(entry_toughness)
        setattr(sim, "current_wave", 1)

        # Phase 5: post_enter_stage_abilities_and_battle_events
        self.init_stage_abilities()
        if (not bootstrap.pre_tech_active) and entry_elem and entry_toughness > 0.0:
            self._entry_weakness_break = (
                entry_elem,
                float(entry_toughness),
                {e.name for e in wave0_enemies},
            )
        bootstrap.mark_phase("post_enter_stage_abilities_and_battle_events")

        # Phase 6: sync_wave0_and_conditional_elation
        prev_auto_ult = getattr(sim, "auto_ult", False)
        sim.auto_ult = False
        try:
            uninit_w0 = [e for e in wave0_enemies if e.name not in bootstrap.initialized_wave0_enemies]
            if uninit_w0:
                self.attach_kits_to_entities(uninit_w0, wave_index=0)
                self._init_wave_monster_battle_events(
                    uninit_w0,
                    wave_index=0,
                    flush_ready_events=False,
                )
                bootstrap.initialized_wave0_enemies.update(e.name for e in uninit_w0)
            if bootstrap.pre_tech_active:
                self.sync_spawned_entities()
                self._entry_weakness_break = None
            rt_post = getattr(sim, "vm_runtime", None)
            if rt_post is not None:
                post_allies = [
                    e
                    for e in sim.entities
                    if not getattr(e, "is_enemy", False) and not getattr(e, "is_countdown", False)
                ]
                self.ensure_stage_ability_elation(post_allies, phase="post_enter")
            if bootstrap.pre_setup_level_uids and rt_post is not None:
                pre_level_mods = [
                    m
                    for m in rt_post.modifier_engine.get_modifiers("__LEVEL__")
                    if m.uid in bootstrap.pre_setup_level_uids
                ]
                if pre_level_mods:
                    for e in wave0_enemies:
                        if e.name in bootstrap.char_create_dispatched:
                            continue
                        prev_max = float(sim.port.max_hp(e.name)) if hasattr(sim, "port") else float(e.max_hp)
                        was_full = abs(float(e.current_hp) - prev_max) <= 1.0
                        rt_post.modifier_engine.dispatch_event_to_modifiers(
                            pre_level_mods,
                            "OnListenCharacterCreate",
                            param_entity_id=e.name,
                        )
                        bootstrap.char_create_dispatched.add(e.name)
                        _sync_entity_full_hp(sim, e, was_full=was_full)
            if rt_post is not None and getattr(rt_post, "_battle_entered", False):
                w0_all_enemies = [
                    e.name
                    for e in sim.entities
                    if getattr(e, "is_enemy", False)
                    and not getattr(e, "is_countdown", False)
                    and e.name not in bootstrap.entered_battle_enemies
                ]
                if w0_all_enemies:
                    rt_post.modifier_engine.dispatch_event("OnEnterBattle", owner_ids=w0_all_enemies)
                    bootstrap.entered_battle_enemies.update(w0_all_enemies)
            bootstrap.mark_phase("sync_wave0_and_conditional_elation")

            # Phase 7: drain_opening_actions
            if not defer_opening_drain:
                self.drain_opening_actions()
                bootstrap.mark_phase("drain_opening_actions")
        finally:
            sim.auto_ult = prev_auto_ult


def _should_mount_stage_ability_elation(rt: Any, allies: Sequence[Any]) -> Tuple[bool, str]:
    """判定当前战斗是否存在欢愉命途我方单位或需欢愉全局规则驱动的实体，并返回触发原因。"""
    for ent in allies:
        if getattr(ent, "is_countdown", False):
            continue
        if getattr(ent, "is_elation_avatar", False) or getattr(ent, "path", "") == "Elation":
            return True, f"elation_ally:{ent.name}"
        kit = getattr(ent, "kit", None)
        spec = getattr(kit, "compiled_spec", None) if kit is not None else None
        if spec is not None and (
            getattr(spec, "path", "") == "Elation"
            or getattr(spec, "base_type", "") == "Elation"
        ):
            return True, f"elation_ally:{ent.name}"
    if rt is None or getattr(rt, "executor", None) is None:
        return False, ""
    lv_ctx = ExecutionContext(runtime=rt, caster_id="__LEVEL__", modifier_owner_id="__LEVEL__")
    for alias in ("Elation_AllEntities", "Elation_ExtraElationSkillEntities"):
        try:
            targets = rt.executor._resolve_targets(
                {"$type": "RPG.GameCore.TargetAlias", "Alias": alias},
                lv_ctx,
            )
        except Exception:
            targets = []
        if targets:
            return True, f"alias:{alias}:{','.join(targets)}"
    return False, ""


def _mount_stage_ability_elation(
    rt: Any, runner: Any, allies: Sequence[Any]
) -> Tuple[bool, str]:
    """按需挂载 StageAbility_Elation；返回 (是否新挂载, 触发原因)。"""
    if (
        rt is None
        or getattr(runner.built_stage, "stage_type", "") == "FateRin"
        or rt.loader.get_ability("StageAbility_Elation") is None
    ):
        return False, ""
    if rt.modifier_engine.get_modifiers("__LEVEL__", "MLevel_Elation_Common"):
        return False, ""
    should_mount, reason = _should_mount_stage_ability_elation(rt, allies)
    if not should_mount:
        return False, ""
    was_entered = bool(getattr(rt, "_battle_entered", False))
    rt.trigger_ability(
        caster_id="__LEVEL__",
        ability_name="StageAbility_Elation",
        target_ids=("__LEVEL__",),
    )
    new_mods = rt.modifier_engine.get_modifiers("__LEVEL__", "MLevel_Elation_Common")
    if was_entered and new_mods:
        sched = getattr(getattr(rt, "sim", None), "scheduler", None)
        if sched is not None and hasattr(sched, "action_frame"):
            with sched.action_frame():
                rt.modifier_engine.dispatch_event_to_modifiers(new_mods, "OnEnterBattle")
        else:
            rt.modifier_engine.dispatch_event_to_modifiers(new_mods, "OnEnterBattle")
    return bool(new_mods), (reason if new_mods else "")


def _ensure_stage_ability_elation(rt: Any, runner: Any, allies: Sequence[Any]) -> bool:
    """按需挂载 StageAbility_Elation；若已在入战后补挂，向新增 MLevel_Elation_Common 补发 OnEnterBattle。"""
    mounted, _ = _mount_stage_ability_elation(rt, runner, allies)
    return mounted


def build_data_driven_stage(
    stage_id: int,
    team: List[Entity],
    *,
    technique_users: Optional[Sequence[str]] = None,
    auto_ult: bool = True,
    extra_maze_buff_ids: Sequence[int] = (),
    entry_element: Optional[str] = None,
    entry_toughness: float = 10.0,
    team_leader: Optional[str] = None,
    defer_opening_drain: bool = False,
    initial_energies: Optional[Mapping[Union[int, str], float]] = None,
    stage_factory: Optional[StageFactory] = None,
    pre_battle_hook: Optional[Any] = None,
) -> Tuple[TurnSimulator, DataDrivenStageDirector]:
    """Build a ``(TurnSimulator, DataDrivenStageDirector)`` purely from official stage tables."""
    for member in team:
        if getattr(member, "is_enemy", False) or getattr(member, "max_energy", 0.0) <= 0:
            continue
        aid = getattr(member, "avatar_id", None)
        explicit_ep: Optional[float] = None
        if initial_energies is not None:
            if aid is not None and int(aid) in initial_energies:
                explicit_ep = float(initial_energies[int(aid)])
            elif aid is not None and str(aid) in initial_energies:
                explicit_ep = float(initial_energies[str(aid)])
            elif member.name in initial_energies:
                explicit_ep = float(initial_energies[member.name])
        if explicit_ep is not None:
            member.energy = max(0.0, min(float(member.max_energy), explicit_ep))
        elif not (
            getattr(member, "uses_special_sp", False)
            or getattr(getattr(getattr(member, "kit", None), "spec", None), "uses_special_sp", False)
        ) and getattr(member, "energy", 0.0) == 0.0:
            member.energy = member.max_energy * 0.5

    runner = StageRunner(stage_id, factory=stage_factory)
    ai_loader = getattr(runner.factory, "_ai_loader", None)
    if ai_loader is None:
        ai_loader = StageAILoader(stage_loader=runner.factory.stage_loader)
        runner.factory._ai_loader = ai_loader
    wave0_enemies = runner.start_stage()

    entry_elem: Optional[str] = None
    enter_battle_ab_name: str = ""
    use_vm_enter_battle_stance: bool = False
    if team:
        raw_elem = entry_element if entry_element else getattr(team[0], "element", None)
        entry_elem = str(raw_elem).capitalize() if raw_elem else None
        if entry_elem and entry_toughness > 0.0:
            elem_key = "Thunder" if entry_elem == "Lightning" else entry_elem
            cand_ab = f"StageAbility_MazeCommon_EnterBattle_{elem_key}"
            has_vm_team = any(hasattr(getattr(e, "kit", None), "_ensure_registered") for e in team)
            has_elem_caster = any(str(getattr(e, "element", "") or "").capitalize() == entry_elem for e in team)
            if has_vm_team and has_elem_caster and runner.factory.game_loader is not None:
                runner.factory.game_loader.ensure_ability_index()
                if runner.factory.game_loader.get_ability(cand_ab) is not None:
                    enter_battle_ab_name = cand_ab
                    use_vm_enter_battle_stance = True
            if not use_vm_enter_battle_stance:
                for e in wave0_enemies:
                    if entry_elem in getattr(e, "weaknesses", ()):
                        e.current_toughness = max(0.0, e.current_toughness - float(entry_toughness))

    norm_tech_users = (
        [u[:-2] if isinstance(u, str) and u.endswith("_旧") else u for u in technique_users]
        if technique_users is not None
        else None
    )
    director_holder: List[Optional[DataDrivenStageDirector]] = [None]

    def _apply_pre_tech_stage_setup(sim_inst: TurnSimulator) -> None:
        allies_pre = [
            e
            for e in sim_inst.entities
            if not getattr(e, "is_enemy", False) and not getattr(e, "is_countdown", False)
        ]
        has_vm_ally = any(hasattr(getattr(e, "kit", None), "_ensure_registered") for e in allies_pre)
        if not has_vm_ally and not extra_maze_buff_ids:
            sim_inst._entry_element = entry_elem
            setattr(sim_inst, "current_wave", 1)
            setattr(sim_inst, "_stage_runner", runner)
            stage_loader = getattr(runner.factory, "stage_loader", None)
            inv_info, _ = _resolve_stage_invasion_affixes(stage_loader, int(stage_id))
            if inv_info is not None:
                setattr(sim_inst, "_stage_invasion_info", inv_info)
            return
        director = DataDrivenStageDirector(sim_inst, runner, ai_loader, auto_init=False)
        director_holder[0] = director
        director.run_pre_tech_bootstrap(
            wave0_enemies=wave0_enemies,
            extra_maze_buff_ids=extra_maze_buff_ids,
            entry_elem=entry_elem,
            entry_toughness=entry_toughness,
            use_vm_enter_battle_stance=use_vm_enter_battle_stance,
            enter_battle_ab_name=enter_battle_ab_name,
            team_leader=team_leader,
            pre_battle_hook=pre_battle_hook,
        )

    sim = TurnSimulator(
        entities=list(team) + list(wave0_enemies),
        use_techniques=bool(norm_tech_users),
        technique_users=norm_tech_users,
        auto_ult=auto_ult,
        pre_technique_hook=_apply_pre_tech_stage_setup,
        defer_opening_drain=defer_opening_drain,
    )
    director = director_holder[0]
    if director is None:
        director = DataDrivenStageDirector(sim, runner, ai_loader, auto_init=False)
    director.run_post_enter_bootstrap(
        wave0_enemies=wave0_enemies,
        entry_elem=entry_elem,
        entry_toughness=entry_toughness,
        defer_opening_drain=defer_opening_drain,
    )
    return sim, director
