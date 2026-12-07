"""星穹铁道核心战斗跑条调度微内核 (TurnSimulator Microkernel)。

职责边界（轻量化拆分后）：
- `simulator/core.py`: 仅保留 `TurnSimulator` 跑条推进、回合执行、大招抢断与生命周期编排（~330 行）；
- `simulator/entity.py`: 抽离 `Entity` 战斗实体模型与动态属性只读计算属性；
- `simulator/combat_port.py`: 抽离 `CombatPort` 契约与 `SimulatorCombatPort` 桥接适配器；
- `simulator/inspector.py`: 抽离 `BattleInspector` 状态快照与 `query_status` 查询引擎。
（注：在 `core.py` 中重导出了 `Entity` 与 `SimulatorCombatPort`，确保外部 100% 向后兼容）。
"""
from typing import List, Optional, Dict, Any, Tuple, Set

from .entity import Entity
from .combat_port import CombatPort, BuffSpec, SimulatorCombatPort
from .inspector import BattleInspector
from .events import (
    EventBus, BattleEvent, TurnBeginEvent, TurnEndEvent, ActionExecuteEvent,
    PrimaryDamageCompleteEvent, ActionEndEvent, 
    ToughnessRecoverEvent, TechniqueExecuteEvent,
    SpiritSummonedEvent, SpiritDespawnEvent
)
from .effects import (
    EffectResolver, ModifySPEffect, InterruptActionEffect, ApplyDamageEffect, DamageRequest
)
from .sp import SkillPointManager
from .status import StatusManager, StatType
from .actions import ActionKind, ActionContext, ActionScheduleCategory, TargetMode
from .lifecycle import InterventionHook, dispatch_combat_fact
from .protocols import KitHandler, LightConeHandler, RelicSetHandler
from .scheduler import ActionScheduler


_NOOP_ON_EVENT_FUNCS = {
    KitHandler.on_event,
    LightConeHandler.on_event,
    RelicSetHandler.on_event,
}
_NOOP_ON_EVENT_CODE = KitHandler.on_event.__code__.co_code
_NOOP_ON_EVENT_CONSTS = KitHandler.on_event.__code__.co_consts


def _has_custom_on_event(handler: Any) -> bool:
    """判断处理器是否定义了实质逻辑的非空 `on_event` 回调。"""
    if "on_event" in getattr(handler, "__dict__", ()):
        return True
    fn = getattr(type(handler), "on_event", None)
    if fn is None or fn in _NOOP_ON_EVENT_FUNCS:
        return False
    code = getattr(fn, "__code__", None)
    if (
        code is not None
        and code.co_code == _NOOP_ON_EVENT_CODE
        and code.co_consts == _NOOP_ON_EVENT_CONSTS
        and not code.co_freevars
    ):
        return False
    return True


class _EntityList(list):
    """记录原地变更版本号的实体列表，支撑 `get_entity` 与事件转发的 O(1) 缓存。"""

    __slots__ = ("_version",)

    def __init__(self, iterable: Any = ()) -> None:
        super().__init__(iterable)
        self._version: int = 0

    def append(self, item: Any) -> None:
        super().append(item)
        self._version += 1

    def extend(self, iterable: Any) -> None:
        super().extend(iterable)
        self._version += 1

    def insert(self, index: int, item: Any) -> None:
        super().insert(index, item)
        self._version += 1

    def remove(self, item: Any) -> None:
        super().remove(item)
        self._version += 1

    def pop(self, index: int = -1) -> Any:
        val = super().pop(index)
        self._version += 1
        return val

    def clear(self) -> None:
        super().clear()
        self._version += 1

    def __setitem__(self, index: Any, value: Any) -> None:
        super().__setitem__(index, value)
        self._version += 1

    def __delitem__(self, index: Any) -> None:
        super().__delitem__(index)
        self._version += 1


# 官方 skill_config_id 的槽位规则: avatar_id * 100 + 槽位 (普攻 01 / 战技 02 / 终结技 03 / 天赋 04 / 秘技 07)
_SKILL_ID_SLOTS = {
    ActionKind.BASIC: 1,
    ActionKind.SKILL: 2,
    ActionKind.ULTIMATE: 3,
    ActionKind.TALENT: 4,
    ActionKind.TECHNIQUE: 7,
    ActionKind.ELATION_SKILL: 20,
}


def resolve_skill_config_id(entity: Any, defn: Any, kind: Any) -> int:
    """解析一次施放的官方 skill_config_id: 技能定义显式声明优先, 否则按角色 avatar_id 与槽位推导。

    忆灵技等不在槽位表内的动作返回 0, 须由忆灵 Kit 在 AbilityDefinition 中显式声明 skill_id。
    """
    declared = getattr(defn, "skill_id", 0) if defn is not None else 0
    if declared:
        return int(declared)
    avatar_id = getattr(entity, "avatar_id", 0) or 0
    slot = _SKILL_ID_SLOTS.get(kind)
    if avatar_id and slot:
        return int(avatar_id) * 100 + slot
    return 0


class TurnSimulator:
    """纯粹的回合与行动值 (AV) 调度微内核。"""

    def __init__(
        self,
        entities: Optional[List[Entity]] = None,
        initial_sp: int = 3,
        max_sp: int = 5,
        use_techniques: bool = False,
        technique_users: Optional[List[str]] = None,
        auto_ult: bool = True,
        stage_mechanics: Optional[List[str]] = None,
        pre_technique_hook: Optional[Any] = None,
        defer_opening_drain: bool = False,
    ):
        self.entities: List[Entity] = _EntityList()
        self._entity_idx_version: int = -1
        self._entity_by_name: Dict[str, Entity] = {}
        self._entity_by_avatar_id: Dict[str, Entity] = {}
        self._custom_event_ents: List[Tuple[Any, Any, Tuple[Any, ...]]] = []
        self.current_av: float = 0.0
        self.event_bus: EventBus = EventBus()
        self.sp: SkillPointManager = SkillPointManager(initial_sp=initial_sp, max_sp=max_sp)
        self.status_mgr: StatusManager = StatusManager(self)
        self.scheduler: ActionScheduler = ActionScheduler(self)
        self.resolver: EffectResolver = EffectResolver(self)
        self.port: SimulatorCombatPort = SimulatorCombatPort(self)
        self.inspector: BattleInspector = BattleInspector(self)
        from .tracer import ActionCausalTracer
        self.tracer: ActionCausalTracer = ActionCausalTracer(self)
        self.auto_ult: bool = auto_ult
        self._current_turn_entity: Optional[Entity] = None
        self._turn_id: int = 0
        self._action_seq: int = 0
        self._av_batch_seq: int = 0
        self._turn_owner_sp_consumed: int = 0
        self._turn_primary_action_done: bool = False
        self._turn_began_broken: bool = False
        # 行动就绪队列 (Ready Queue): 存放当前 AV 到达终点 (距离为 0) 的待行动实体
        # 1. 自然跑条到达终点者按自然速度序追加至队尾 (append);
        # 2. 拉条至 0 (包含 100% 拉条) 者插队至队首 (insert(0));
        # 3. 若有连续拉条 100%，最晚拉条者插在最前面 (后拉条优先出手)。
        self._ready_queue: List[str] = []
        self._natural_due_names: Set[str] = set()
        self.stage_mechanics: List[str] = list(stage_mechanics or [])
        from .stage_mechanics import StageMechanicRegistry, StageMechanicPlugin
        self.stage_plugins: List[StageMechanicPlugin] = [
            StageMechanicRegistry.create(m) for m in (stage_mechanics or [])
        ]
        self.battle_started: bool = False
        self._in_technique_phase: bool = False
        self.intervention_hook: Optional[InterventionHook] = None

        # 注册事件总线转发至各实体挂载的技能套件、光锥与遗器
        def _forward_event_to_handlers(evt: BattleEvent):
            self._ensure_entity_index()
            entries = self._custom_event_ents
            if not entries:
                return
            if isinstance(evt, (SpiritSummonedEvent, SpiritDespawnEvent)):
                snap = tuple(entries)
                for _, lc, rhs in snap:
                    if lc is not None:
                        lc.on_event(evt)
                    for rh in rhs:
                        rh.on_event(evt)
                for kit, _, _ in snap:
                    if kit is not None:
                        kit.on_event(evt)
                return
            for kit, lc, rhs in tuple(entries):
                if kit is not None:
                    kit.on_event(evt)
                if lc is not None:
                    lc.on_event(evt)
                for rh in rhs:
                    rh.on_event(evt)
        self.event_bus.subscribe(BattleEvent, _forward_event_to_handlers)

        if entities:
            for e in entities:
                self.add_entity(e, trigger_battle_start=False)
                if getattr(e, "kit", None) and hasattr(e.kit, "get_initial_sp_cap"):
                    sp_cap = e.kit.get_initial_sp_cap()
                    if sp_cap:
                        self.port.set_sp_cap(sp_cap)

            from contextlib import nullcontext

            with (self.scheduler.action_frame() if defer_opening_drain else nullcontext()):
                if pre_technique_hook is not None:
                    pre_technique_hook(self)

                # 1. 战前秘技 (Techniques 在入场前按 priority 排序生效)
                self._in_technique_phase = True
                try:
                    if use_techniques:
                        target_users = list(technique_users or [e.name for e in self.entities if not e.is_enemy])
                        def _tech_order(uid):
                            ent = self._get_entity(uid)
                            if ent and getattr(ent, "kit", None):
                                try:
                                    d = ent.kit.definition(ActionKind.TECHNIQUE)
                                    if d:
                                        return getattr(d, "priority", 1)
                                except Exception:
                                    pass
                            return 1
                        target_users = sorted(target_users, key=_tech_order)
                        for user_id in target_users:
                            self.use_technique(user_id)
                    elif technique_users:
                        for user_id in technique_users:
                            self.use_technique(user_id)
                finally:
                    self._in_technique_phase = False

                # 2. 关卡环境机制插件初始化 (Stage Mechanics Plugins)
                for plugin in self.stage_plugins:
                    plugin.on_battle_start(self)

                # 3. 战斗开始被动与光环 (on_battle_start)
                for e in list(self.entities):
                    if getattr(e, "kit", None) is not None and hasattr(e.kit, "on_battle_start"):
                        e.kit.on_battle_start()
                    if getattr(e, "light_cone", None) is not None:
                        e.light_cone.on_battle_start()
                    for rh in getattr(e, "relic_handlers", []):
                        rh.port = self.port
                        rh.on_battle_start()

                if getattr(self, "vm_runtime", None) is not None:
                    self.vm_runtime.enter_battle()

                self.resolver.resolve_all()

                # 4. 战斗开局根据全队秘技与进场光环对满血角色生命值进行上限初始化对齐 (满血进场)
                for e in list(self.entities):
                    if not e.is_enemy:
                        base_m = getattr(e, "base_max_hp", getattr(e, "max_hp", 0.0))
                        if base_m > 0 and e.current_hp >= base_m:
                            max_hp_val = self.port.max_hp(e.name)
                            if max_hp_val and max_hp_val > 0 and max_hp_val != float("inf"):
                                e.current_hp = max_hp_val

        self.battle_started = True

    def emit_event(self, event: BattleEvent) -> None:
        """统一发送战斗事实事件：先按固定内核顺序显式路由，再向只读 EventBus 广播。"""
        dispatch_combat_fact(self, event)
        self.event_bus.publish(event)

    def _ensure_entity_index(self) -> None:
        ents = self.entities
        if isinstance(ents, _EntityList):
            if self._entity_idx_version == ents._version:
                return
            self._entity_idx_version = ents._version
        by_name: Dict[str, Entity] = {}
        by_avatar: Dict[str, Entity] = {}
        custom_events: List[Tuple[Any, Any, Tuple[Any, ...]]] = []
        for e in ents:
            by_name.setdefault(e.name, e)
            aid = getattr(e, "avatar_id", None)
            if aid is not None and aid != "":
                by_avatar.setdefault(str(aid), e)
            kit = getattr(e, "kit", None)
            kit_active = kit if (kit is not None and _has_custom_on_event(kit)) else None
            lc = getattr(e, "light_cone", None)
            lc_active = lc if (lc is not None and _has_custom_on_event(lc)) else None
            rhs = tuple(
                rh for rh in (getattr(e, "relic_handlers", None) or ()) if _has_custom_on_event(rh)
            )
            if kit_active is not None or lc_active is not None or rhs:
                custom_events.append((kit_active, lc_active, rhs))
        self._entity_by_name = by_name
        self._entity_by_avatar_id = by_avatar
        self._custom_event_ents = custom_events

    def get_entity(self, name_or_id: str) -> Optional[Entity]:
        ents = self.entities
        if type(ents) is not _EntityList or self._entity_idx_version != ents._version:
            self._ensure_entity_index()
        ent = self._entity_by_name.get(name_or_id)
        if ent is not None:
            return ent
        id_str = name_or_id if isinstance(name_or_id, str) else str(name_or_id)
        if id_str:
            ent = self._entity_by_avatar_id.get(id_str)
            if ent is not None:
                return ent
            if "_g1_" in id_str:
                return self._entity_by_name.get(id_str.replace("_g1_", "_"))
            if "_g2_" in id_str:
                return self._entity_by_name.get(id_str.replace("_g2_", "_"))
        return None

    def _get_entity(self, name_or_id: str) -> Optional[Entity]:
        return self.get_entity(name_or_id)

    def can_consume_sp(self, actor_name: str, cost: int) -> bool:
        if cost <= 0:
            return True
        vm_rt = getattr(self, "vm_runtime", None)
        extra = int(vm_rt.entity_boost_points.get(actor_name, 0.0)) if vm_rt is not None else 0
        return (self.sp.current_sp + extra) >= cost

    def use_technique(self, actor_id: str) -> None:
        """在开战前执行指定角色的秘技。"""
        ent = self._get_entity(actor_id)
        if ent and getattr(ent, "kit", None) is not None:
            try:
                defn = ent.kit.definition(ActionKind.TECHNIQUE)
                tech_name = defn.name if defn else "秘技"
            except Exception:
                tech_name = "秘技"

            self.emit_event(TechniqueExecuteEvent(
                av=0.0,
                cycle=0,
                actor_id=ent.name,
                actor_name=ent.name,
                technique_name=tech_name,
                description=f"施放秘技【{tech_name}】"
            ))

            ent.kit.use_technique()
            self.resolver.resolve_all()

    def add_entity(self, entity: Entity, trigger_battle_start: bool = True):
        if getattr(entity, "_spawn_seq", None) is None:
            seq = getattr(self, "_next_spawn_seq", 0) + 1
            self._next_spawn_seq = seq
            entity._spawn_seq = seq
        if getattr(entity, "_av_tie_epoch", None) is None:
            entity._av_tie_epoch = self._av_batch_seq if self.battle_started else 0
        entity.simulator = self
        self.entities.append(entity)
        if getattr(entity, "kit", None) is not None:
            entity.kit.port = self.port
            if trigger_battle_start:
                entity.kit.on_battle_start()
        if getattr(entity, "light_cone", None) is not None:
            entity.light_cone.port = self.port
            if trigger_battle_start:
                entity.light_cone.on_battle_start()
        for rh in getattr(entity, "relic_handlers", []):
            rh.port = self.port
            if trigger_battle_start:
                rh.on_battle_start()
        if (
            self.battle_started
            and getattr(self, "vm_runtime", None) is not None
            and not getattr(entity, "is_countdown", False)
            and (trigger_battle_start or getattr(entity, "is_enemy", False))
        ):
            self.vm_runtime.modifier_engine.on_entity_created(entity.name)

    @property
    def current_cycle(self) -> int:
        if self.current_av <= 150.0:
            return 0
        return 1 + int((self.current_av - 150.0) // 100.0)

    @property
    def next_entity(self) -> Optional[Entity]:
        alive = [e for e in self.entities if e.current_hp > 0 or getattr(e, "is_infinite_hp", False)]
        if not alive:
            return None
        return min(alive, key=lambda e: e.remaining_av)

    def get_action_order(self) -> List[Entity]:
        alive = [e for e in self.entities if e.current_hp > 0 or getattr(e, "is_infinite_hp", False)]
        if not alive:
            return []
        current = self._current_turn_entity
        alive_names = {e.name for e in alive}
        self._ready_queue = [name for name in self._ready_queue if name in alive_names]
        if not self._ready_queue and not current:
            self._scan_due_turns(alive)

        queued_rank = {name: i for i, name in enumerate(self._ready_queue)}
        def sort_key(e: Entity):
            is_current = 0 if (current and e.name == current.name) else 1
            if e.name in queued_rank:
                return (is_current, 0, queued_rank[e.name], 0.0, 0.0, 0, 0)
            return (
                is_current,
                1,
                0,
                round(e.remaining_av, 4),
                -e.speed,
                -getattr(e, "_av_tie_epoch", 0),
                getattr(e, "_spawn_seq", 0),
            )
        return sorted(alive, key=sort_key)

    @property
    def current_turn_entity(self) -> Optional[Entity]:
        return self._current_turn_entity

    @property
    def current_turn_id(self) -> int:
        return self._turn_id

    @property
    def current_action_id(self) -> int:
        return self._action_seq

    # --- 行动就绪队列 (Ready Queue - 基于纯拉条机制) ---
    def notify_entity_ready(self, entity_name: str, *, allow_jump_natural: bool = False) -> None:
        """当实体通过拉条使剩余距离降至 0 时触发:
        新拉条者插在自然到点实体之后的就绪队列最前端 (最晚被拉条 100% 的实体优先于其他拉条者出手, 但不越过已自然到点的行动)。
        SetActionDelay(0) 等直接置零/立即行动可通过 allow_jump_natural=True 插在自然到点队列前。
        """
        ent = self.get_entity(entity_name)
        if ent is None or (ent.current_hp <= 0 and not getattr(ent, "is_infinite_hp", False)):
            return
        if entity_name in self._ready_queue:
            return
        self._natural_due_names.discard(entity_name)
        if allow_jump_natural:
            self._ready_queue.insert(0, entity_name)
            return
        insert_idx = 0
        while insert_idx < len(self._ready_queue) and self._ready_queue[insert_idx] in self._natural_due_names:
            insert_idx += 1
        self._ready_queue.insert(insert_idx, entity_name)

    def request_immediate_action(self, entity_name: str) -> None:
        """请求立即行动（统一按 100% 拉条机制处理）。"""
        self.port.advance(entity_name, entity_name, 1.0)

    def cancel_immediate_action(self, entity_name: str) -> None:
        """撤销某实体待服务的立即行动/拉条 (如对账驱动已直接补发该次施放)。"""
        self._ready_queue = [name for name in self._ready_queue if name != entity_name]
        self._natural_due_names.discard(entity_name)
        ent = self.get_entity(entity_name)
        if ent:
            ent.distance_remaining = 10000.0

    @staticmethod
    def _is_action_bar_frozen(entity: Entity) -> bool:
        return bool(
            getattr(entity, "_target_action_delay_locked", False)
            or getattr(entity, "is_departed", False)
            or getattr(entity, "_action_state_false_keys", None)
        )

    def _scan_due_turns(self, alive: List[Entity]) -> None:
        """扫描已自然到达终点 (remaining_av <= 0) 的实体并入队。"""
        current_name = self._current_turn_entity.name if self._current_turn_entity is not None else None
        due = [
            e for e in alive
            if e.name != current_name
            and e.speed > 0.0
            and not self._is_action_bar_frozen(e)
            and round(e.remaining_av, 4) <= 0.0
            and e.name not in self._ready_queue
        ]
        if not due:
            return
        due.sort(
            key=lambda e: (
                round(e.remaining_av, 4),
                -e.speed,
                -getattr(e, "_av_tie_epoch", 0),
                getattr(e, "_spawn_seq", 0),
            )
        )
        for e in due:
            self._ready_queue.append(e.name)
            self._natural_due_names.add(e.name)

    def _notify_global_action_delay_changed(self, delta_av: float) -> None:
        vm_rt = getattr(self, "vm_runtime", None)
        if vm_rt is not None and delta_av > 0.0:
            vm_rt.on_global_action_delay_changed(delta_av, delta_av / 10.0)

    def advance_clock(self, delta_av: float) -> None:
        """仅推进时钟与全体跑道距离, 不服务任何行动。

        供需要在步进中点精确落点中断事件的调用方使用 (如对账驱动在某次
        步进的旅行区间内放行到点终结技): 距离按各自速度同比缩减, 到达
        终点者在下一次服务时由 due 扫描入队。
        """
        if delta_av <= 0:
            return
        for entity in self.entities:
            if self._is_action_bar_frozen(entity):
                continue
            entity.distance_remaining = max(0.0, entity.distance_remaining - entity.speed * delta_av)
        self.current_av += delta_av
        self._notify_global_action_delay_changed(delta_av)

    def peek_landing_av(self) -> float:
        """预览下一次行动服务将落点的 AV: 当前回合进行中或就绪队列非空时
        即当前 AV (服务不产生旅行), 否则为推进到最近终点后的 AV。"""
        if self._current_turn_entity is not None:
            return self.current_av
        alive = [e for e in self.entities if e.current_hp > 0 or getattr(e, "is_infinite_hp", False)]
        if not alive:
            return self.current_av
        active_queue_names = {e.name for e in alive if not self._is_action_bar_frozen(e)}
        self._ready_queue = [name for name in self._ready_queue if name in active_queue_names]
        self._natural_due_names &= active_queue_names
        if not self._ready_queue:
            self._scan_due_turns(alive)
        if self._ready_queue:
            return self.current_av
        candidates = [e for e in alive if e.speed > 0.0 and not self._is_action_bar_frozen(e)]
        if not candidates:
            return self.current_av
        return self.current_av + min(e.remaining_av for e in candidates)

    def peek_next_actor(self) -> Optional[Entity]:
        """预览下一行动者: 当前回合进行中则为当前实体; 否则为就绪队首; 队列为空时为距离最近的存活实体。"""
        if self._current_turn_entity is not None:
            return self._current_turn_entity
        alive = [e for e in self.entities if e.current_hp > 0 or getattr(e, "is_infinite_hp", False)]
        if not alive:
            return None
        active_queue_names = {e.name for e in alive if not self._is_action_bar_frozen(e)}
        self._ready_queue = [name for name in self._ready_queue if name in active_queue_names]
        self._natural_due_names &= active_queue_names
        if not self._ready_queue:
            self._scan_due_turns(alive)
        if self._ready_queue:
            return self.get_entity(self._ready_queue[0])
        candidates = [e for e in alive if e.speed > 0.0 and not self._is_action_bar_frozen(e)]
        if not candidates:
            return None
        return min(
            candidates,
            key=lambda e: (
                round(e.remaining_av, 4),
                -e.speed,
                -getattr(e, "_av_tie_epoch", 0),
                getattr(e, "_spawn_seq", 0),
            ),
        )

    def advance_to_next_turn(self) -> Optional[Entity]:
        """服务行动队列中的下一行动:
        就绪队列非空时从队首取实体服务 (时钟不推进);
        就绪队列为空时推进跑道至最近的终点并入队后服务。
        """
        if self._current_turn_entity is not None:
            return self._current_turn_entity

        alive = [e for e in self.entities if e.current_hp > 0 or getattr(e, "is_infinite_hp", False)]
        if not alive:
            return None

        active_queue_names = {e.name for e in alive if not self._is_action_bar_frozen(e)}
        self._ready_queue = [name for name in self._ready_queue if name in active_queue_names]
        self._natural_due_names &= active_queue_names

        # 始终扫描已就绪 (remaining_av <= 0) 的存活实体补充到队列末尾
        self._scan_due_turns(alive)

        # 若队列仍为空，推进时钟直至下一个实体自然到达终点
        if not self._ready_queue:
            turn_candidates = [
                e for e in alive
                if e.speed > 0.0 and not self._is_action_bar_frozen(e)
            ]
            delta_av = min((e.remaining_av for e in turn_candidates), default=0.0)
            if delta_av > 0 and delta_av != float("inf"):
                for entity in self.entities:
                    if self._is_action_bar_frozen(entity):
                        continue
                    travel_distance = entity.speed * delta_av
                    entity.distance_remaining = max(0.0, entity.distance_remaining - travel_distance)
                self.current_av += delta_av
                self._notify_global_action_delay_changed(delta_av)
            self._scan_due_turns(alive)

        if not self._ready_queue:
            return None

        next_name = self._ready_queue.pop(0)
        self._natural_due_names.discard(next_name)
        active_entity = self.get_entity(next_name)
        if active_entity is None:
            return None

        self._current_turn_entity = active_entity
        self._turn_id += 1
        self._turn_owner_sp_consumed = 0
        self._turn_primary_action_done = False

        with self.scheduler.action_frame():
            self.status_mgr.tick_on_turn_begin(active_entity)
            vm_rt = getattr(self, "vm_runtime", None)
            if vm_rt is None:
                self.recover_enemy_break_on_turn_begin(active_entity)
            self._turn_began_broken = bool(active_entity.is_broken)
            self.emit_event(TurnBeginEvent(
                av=round(self.current_av, 2),
                cycle=self.current_cycle,
                actor_id=active_entity.name,
                actor_name=active_entity.name,
                speed=round(active_entity.speed, 1),
                turn_id=self._turn_id
            ))
            if vm_rt is not None and active_entity.is_enemy and active_entity.is_broken:
                self.recover_enemy_break_on_turn_begin(active_entity)
            self.run_stage_turn_begin(active_entity)
            self.resolver.resolve_all()
        return active_entity

    def recover_enemy_break_on_turn_begin(self, active_entity: Entity) -> None:
        """在敌方回合开始（OnPhase1 持续伤害结算后）恢复韧性并触发 OnEndBreak。"""
        if active_entity.is_enemy and active_entity.is_broken:
            active_entity.is_broken = False
            if active_entity is self._current_turn_entity:
                self._turn_began_broken = False
            active_entity.current_toughness = active_entity.max_toughness
            active_entity.current_stance_count = getattr(active_entity, "max_stance_count", 1)
            if hasattr(active_entity, "_phase_saved_toughness_dmg_reduction"):
                active_entity.toughness_dmg_reduction = float(
                    getattr(active_entity, "_phase_saved_toughness_dmg_reduction", 0.10)
                )
                delattr(active_entity, "_phase_saved_toughness_dmg_reduction")
            self.emit_event(ToughnessRecoverEvent(
                av=round(self.current_av, 2),
                cycle=self.current_cycle,
                target_name=active_entity.name,
                max_toughness=active_entity.max_toughness
            ))
            vm_rt = getattr(self, "vm_runtime", None)
            if vm_rt is not None:
                vm_rt.modifier_engine.dispatch_event(
                    "OnEndBreak",
                    owner_id=active_entity.name,
                    param_entity_id=active_entity.name,
                )
                vm_rt.modifier_engine.dispatch_event(
                    "OnListenEndBreak",
                    param_entity_id=active_entity.name,
                )

    def run_stage_turn_begin(self, active_entity: Entity) -> None:
        """结算关卡机制插件的回合开始钩子 (如【血噬】回合初扣血)。

        两类调用: 调度器在 advance_to_next_turn 中对自然回合调用; 回合外强制
        执行的「自身行动」(如忆灵被召唤后的立即行动、由对账驱动补发的忆灵技)
        也须先经此结算, 与自然回合走同一套关卡机制时序——实机中忆灵每次行动
        同样被【血噬】扣血并据此联动 (长夜月天赋按生命降低获得忆质)。
        本方法不发布 TurnBeginEvent、不推进状态持续时钟: 额外行动不是完整回合。
        """
        for plugin in getattr(self, "stage_plugins", []):
            plugin.on_turn_begin(active_entity, self)
        self.resolver.resolve_all()

    def _run_kit_action_frame(
        self,
        actor: Entity,
        *,
        kind: ActionKind,
        defn: Any,
        action_type: str,
        description: str,
        target_ids: Tuple[str, ...],
        is_natural_turn_action: bool,
        schedule_category: Optional[ActionScheduleCategory],
        owner_turn_id: Optional[int],
        owner_turn_actor_id: Optional[str],
        should_publish: bool,
        after_execute_event_hook: Optional[Any] = None,
        after_resolve_hook: Optional[Any] = None,
        notify_all_kits_action_end: bool = False,
        include_actor_kit_hooks: bool = False,
    ) -> None:
        """统一角色/终结技/连动动作执行帧：递增序号 -> ActionExecute -> Kit/装备钩子 -> resolve_all -> 收尾事件。"""
        with self.scheduler.action_frame():
            self._action_seq += 1
            frame_action_id = self._action_seq
            self._av_batch_seq += 1
            skill_id = resolve_skill_config_id(actor, defn, kind)
            t_mode_str = (
                str(defn.target_mode.name.lower())
                if defn is not None and getattr(defn, "target_mode", None) is not None
                else ""
            )
            if should_publish:
                self.emit_event(ActionExecuteEvent(
                    av=round(self.current_av, 2),
                    cycle=self.current_cycle,
                    actor_id=actor.name,
                    actor_name=actor.name,
                    action_type=action_type,
                    description=description,
                    action_kind=kind,
                    skill_config_id=skill_id,
                    action_id=frame_action_id,
                    target_ids=tuple(target_ids or ()),
                    target_mode=t_mode_str,
                ))
            else:
                diag_cb = getattr(self, "timeline_diag_cb", None)
                if callable(diag_cb):
                    kname = getattr(kind, "name", str(kind))
                    diag_cb("SUBACT", f"{actor.name} kind={kname} sid={skill_id} name={action_type}")
                sub_cb = getattr(self, "on_sub_action_execute", None)
                if callable(sub_cb):
                    sub_cb(actor.name, kind, skill_id, round(self.current_av, 2))
            if after_execute_event_hook is not None:
                after_execute_event_hook(skill_id)
            ctx = ActionContext(
                action_id=frame_action_id,
                actor_id=actor.name,
                kind=kind,
                target_ids=target_ids,
                is_natural_turn_action=is_natural_turn_action,
                schedule_category=schedule_category,
                owner_turn_id=owner_turn_id,
                owner_turn_actor_id=owner_turn_actor_id,
            )
            if include_actor_kit_hooks and getattr(actor, "kit", None) is not None and hasattr(actor.kit, "on_action_before"):
                actor.kit.on_action_before(ctx)
            if getattr(actor, "light_cone", None) is not None:
                actor.light_cone.on_action_before(ctx)
            for rh in getattr(actor, "relic_handlers", []):
                rh.on_action_before(ctx)
            actor.kit.execute(ctx)
            if include_actor_kit_hooks and getattr(actor, "kit", None) is not None and hasattr(actor.kit, "on_action_after"):
                actor.kit.on_action_after(ctx)
            if getattr(actor, "light_cone", None) is not None:
                actor.light_cone.on_action_after(ctx)
            for rh in getattr(actor, "relic_handlers", []):
                rh.on_action_after(ctx)
            self.resolver.resolve_all()
            if after_resolve_hook is not None:
                after_resolve_hook()
            if notify_all_kits_action_end:
                for e_ent in list(self.entities):
                    if getattr(e_ent, "kit", None) is not None and hasattr(e_ent.kit, "on_action_end"):
                        e_ent.kit.on_action_end(actor)
                self.resolver.resolve_all()
            if should_publish:
                self.emit_event(PrimaryDamageCompleteEvent(
                    av=round(self.current_av, 2),
                    cycle=self.current_cycle,
                    actor_id=actor.name,
                    actor_name=actor.name,
                    action_type=action_type,
                    action_kind=kind,
                    skill_config_id=skill_id,
                    action_id=frame_action_id,
                ))
                self.emit_event(ActionEndEvent(
                    av=round(self.current_av, 2),
                    cycle=self.current_cycle,
                    actor_id=actor.name,
                    actor_name=actor.name,
                    action_type=action_type,
                    action_kind=kind,
                    skill_config_id=skill_id,
                    action_id=frame_action_id,
                ))

    def _has_turn_begin_hook(self) -> bool:
        hook = getattr(self, "intervention_hook", None)
        if hook is not None:
            if hasattr(hook, "has_turn_begin"):
                return bool(hook.has_turn_begin)
            return True
        return callable(getattr(self, "turn_begin_hook", None))

    def _invoke_turn_begin(self, actor: Entity) -> None:
        hook = getattr(self, "intervention_hook", None)
        if hook is not None:
            hook.on_turn_begin(actor)
            return
        tb_hook = getattr(self, "turn_begin_hook", None)
        if callable(tb_hook):
            tb_hook(actor)

    def _has_pre_turn_end_hook(self) -> bool:
        hook = getattr(self, "intervention_hook", None)
        if hook is not None:
            if hasattr(hook, "has_pre_turn_end"):
                return bool(hook.has_pre_turn_end)
            return True
        return callable(getattr(self, "pre_turn_end_hook", None))

    def _invoke_pre_turn_end(self, actor: Entity) -> None:
        hook = getattr(self, "intervention_hook", None)
        if hook is not None:
            hook.on_pre_turn_end(actor)
            return
        pre_hook = getattr(self, "pre_turn_end_hook", None)
        if callable(pre_hook):
            pre_hook(actor)

    def _has_turn_action_completed_hook(self) -> bool:
        hook = getattr(self, "intervention_hook", None)
        if hook is not None:
            if hasattr(hook, "has_turn_action_completed"):
                return bool(hook.has_turn_action_completed)
            return True
        return callable(getattr(self, "turn_action_completed_hook", None))

    def _invoke_turn_action_completed(self, actor: Entity) -> None:
        hook = getattr(self, "intervention_hook", None)
        if hook is not None:
            hook.on_turn_action_completed(actor)
            return
        comp_hook = getattr(self, "turn_action_completed_hook", None)
        if callable(comp_hook):
            comp_hook(actor)

    def _invoke_sub_action_end(
        self,
        actor: Entity,
        *,
        sub_action_index: int,
        has_next_sub_action: bool,
    ) -> None:
        hook = getattr(self, "intervention_hook", None)
        if hook is not None:
            hook.on_sub_action_end(
                actor,
                sub_action_index=sub_action_index,
                has_next_sub_action=has_next_sub_action,
            )
            return
        if getattr(actor, "is_enemy", False) and has_next_sub_action:
            sub_cb = getattr(self, "on_enemy_sub_action_end", None)
            if callable(sub_cb):
                sub_cb()

    def _invoke_auto_chained_skill(self, actor_name: str, skill_id: int) -> None:
        hook = getattr(self, "intervention_hook", None)
        if hook is not None:
            hook.on_auto_chained_skill(actor_name, skill_id)
            return
        on_chain = getattr(self, "on_auto_chained_skill", None)
        if callable(on_chain):
            on_chain(actor_name, skill_id)

    def decide_insert_action(
        self,
        actor_name: str,
    ) -> Optional[Tuple[Optional[ActionKind], Optional[Tuple[str, ...]]]]:
        hook = getattr(self, "intervention_hook", None)
        if hook is not None:
            return hook.decide_insert_action(actor_name)
        provider = getattr(self, "insert_action_decision_provider", None)
        return provider(actor_name) if callable(provider) else None

    def _on_turn_sub_action_boundary(
        self,
        actor: Entity,
        *,
        sub_action_index: int,
        has_next_sub_action: bool,
    ) -> None:
        if has_next_sub_action or self.scheduler.has_pending():
            vm_rt = getattr(self, "vm_runtime", None)
            if vm_rt is not None:
                vm_rt.modifier_engine.dispatch_event(
                    "OnListenBeforeTurnPhase1End",
                    param_entity_id=actor.name,
                )
        if has_next_sub_action:
            with self.scheduler.drain_window():
                self._invoke_sub_action_end(
                    actor,
                    sub_action_index=sub_action_index,
                    has_next_sub_action=True,
                )
                if self.scheduler.has_pending():
                    self.scheduler.drain()

    def _run_enemy_turn_frame(self, active_entity: Entity) -> None:
        from simulator.vm.enemy_port import (
            EnemyActionContext,
            EnemyActionResult,
            STANDARD_ACTION_DISTANCE,
        )

        ctx = EnemyActionContext(
            action_id=f"{active_entity.name}_{self.current_av:.1f}_{self._action_seq}",
            actor_id=active_entity.name,
        )
        if getattr(active_entity.kit, "supports_staged_sub_actions", False):
            session = active_entity.kit.begin_turn_session(ctx)
            if session is not None:
                for sub_idx in range(1, 33):
                    outcome = active_entity.kit.execute_next_sub_action(session, sub_idx)
                    if outcome is None:
                        break
                    if outcome.executed:
                        self._on_turn_sub_action_boundary(
                            active_entity,
                            sub_action_index=sub_idx,
                            has_next_sub_action=outcome.has_next_sub_action,
                        )
                    if active_entity.current_hp <= 0.0 and not getattr(active_entity, "is_infinite_hp", False):
                        break
                res = active_entity.kit.finish_turn_session(session)
                self._pending_turn_reset_distance = res.reset_distance
            elif getattr(self, "_pending_turn_reset_distance", None) is None:
                self._pending_turn_reset_distance = STANDARD_ACTION_DISTANCE
        else:
            res = active_entity.kit.execute_turn(ctx)
            self._pending_turn_reset_distance = res.reset_distance

    def _run_char_one_more_chain(
        self,
        active_entity: Entity,
        *,
        is_char_kit: bool,
        target_ids: Optional[Tuple[str, ...]],
        is_natural_turn_action: bool,
        schedule_category: Optional[ActionScheduleCategory],
        owner_turn_id: Optional[int],
        owner_turn_actor: Optional[str],
        should_publish: bool,
        prev_hold: bool,
    ) -> None:
        vm_rt = getattr(self, "vm_runtime", None)
        one_more_steps = 0
        ctrl_map = {
            "ControlSkill01": ActionKind.BASIC,
            "ControlSkill02": ActionKind.SKILL,
            "ControlSkill03": ActionKind.ULTIMATE,
        }
        try:
            while (
                vm_rt is not None
                and is_char_kit
                and vm_rt._pending_use_skill_one_more.get(active_entity.name)
            ):
                if active_entity.current_hp <= 0.0 and not getattr(active_entity, "is_infinite_hp", False):
                    vm_rt._pending_use_skill_one_more[active_entity.name].clear()
                    break
                one_more_steps += 1
                if one_more_steps > 16:
                    vm_rt._pending_use_skill_one_more[active_entity.name].clear()
                    break
                ctrl_type = vm_rt._pending_use_skill_one_more[active_entity.name].pop(0)
                one_more_kind = ctrl_map.get(ctrl_type, ActionKind.BASIC)
                sub_tgts_override: Optional[Tuple[str, ...]] = None
                is_controlled_servant = bool(
                    getattr(active_entity, "is_memosprite", False)
                    and getattr(getattr(active_entity, "kit", None), "is_player_controlled", False)
                )
                sub_decided_by_fn = False
                has_decision_hook = (
                    getattr(self, "intervention_hook", None) is not None
                    or callable(getattr(self, "insert_action_decision_provider", None))
                )
                if getattr(active_entity, "is_battle_event", False) or (is_controlled_servant and has_decision_hook):
                    decide_fn = getattr(self, "decide_insert_action", None)
                    if not callable(decide_fn) and getattr(self, "intervention_hook", None) is not None:
                        decide_fn = getattr(self.intervention_hook, "decide_insert_action", None)
                    if not callable(decide_fn):
                        decide_fn = getattr(self, "insert_action_decision_provider", None)
                    if callable(decide_fn):
                        dec = decide_fn(active_entity.name)
                        if dec is None or dec[0] is None:
                            vm_rt._pending_use_skill_one_more[active_entity.name].clear()
                            break
                        one_more_kind = dec[0]
                        sub_decided_by_fn = True
                        if dec[1] is not None:
                            sub_tgts_override = dec[1]
                sub_defn = active_entity.kit.definition(one_more_kind)
                if sub_defn.cost.sp != 0:
                    self.resolver.enqueue(ModifySPEffect(active_entity.name, -sub_defn.cost.sp, f"施放{sub_defn.name}"))
                if sub_tgts_override is not None:
                    sub_tgts = sub_tgts_override
                else:
                    sub_tgts = (
                        tuple(
                            e.name for e in self.entities
                            if getattr(e, "is_enemy", False)
                            and not getattr(e, "is_countdown", False)
                            and not getattr(e, "is_unselectable", False)
                            and float(getattr(e, "current_hp", 0.0)) > 0.0
                        )
                        if sub_defn.target_mode == TargetMode.ALL_ENEMIES
                        else tuple(
                            t for t in (target_ids or ())
                            if (te := self.get_entity(t)) is not None and float(getattr(te, "current_hp", 0.0)) > 0.0
                        )
                    )

                def _after_chain_exec(sub_sid: int) -> None:
                    if not sub_decided_by_fn:
                        self._invoke_auto_chained_skill(active_entity.name, sub_sid)

                def _after_chain_resolve() -> None:
                    if not vm_rt._pending_use_skill_one_more.get(active_entity.name):
                        self.scheduler.continuous_action_hold = False

                self._run_kit_action_frame(
                    active_entity,
                    kind=one_more_kind,
                    defn=sub_defn,
                    action_type=sub_defn.name,
                    description=f"施放【{sub_defn.name}】",
                    target_ids=sub_tgts,
                    is_natural_turn_action=is_natural_turn_action,
                    schedule_category=schedule_category,
                    owner_turn_id=owner_turn_id,
                    owner_turn_actor_id=owner_turn_actor,
                    should_publish=should_publish,
                    after_execute_event_hook=_after_chain_exec,
                    after_resolve_hook=_after_chain_resolve,
                )
                self._invoke_sub_action_end(
                    active_entity,
                    sub_action_index=one_more_steps,
                    has_next_sub_action=bool(vm_rt._pending_use_skill_one_more.get(active_entity.name)),
                )
        finally:
            if vm_rt is not None and getattr(getattr(vm_rt, "lifecycle", None), "merged_attack_scope_active", False):
                vm_rt.lifecycle.finish_merged_attack_scope()
        if one_more_steps > 0 and not (vm_rt and vm_rt._pending_use_skill_one_more.get(active_entity.name)):
            self.scheduler.continuous_action_hold = False
        elif not is_natural_turn_action and prev_hold:
            self.scheduler.continuous_action_hold = prev_hold

    def _execute_action(
        self,
        active_entity: Entity,
        *,
        action_override: Optional[ActionKind] = None,
        target_ids: Optional[Tuple[str, ...]] = None,
        is_natural_turn_action: bool = True,
        schedule_category: Optional[ActionScheduleCategory] = None,
        advance_policy: bool = True,
        publish_execute_event: bool = True,
    ) -> None:
        """执行单次角色/敌方动作 (自然回合主动作或追加回合动作)，严格与回合开始/结束生命周期解耦。

        在追加回合 (`is_natural_turn_action=False`) 中调用时：
        - 不发布 `TurnBeginEvent` / `TurnEndEvent`；
        - 不调用 `status_mgr.tick_on_turn_begin` / `tick_on_turn_end` (Buff 回合不衰减、DoT 不结算)；
        - 不重置跑道 `distance_remaining`；
        - 不篡改 `self._current_turn_entity` (保留当前自然回合归属者)。
        """
        active_intent = getattr(self.scheduler, "active_intent", None)
        should_publish = publish_execute_event and not (
            active_intent is not None and active_intent.publish_execute_event
        )
        owner_turn_actor = self._current_turn_entity.name if self._current_turn_entity is not None else None
        owner_turn_id = self._turn_id if self._current_turn_entity is not None else None
        prev_hold = self.scheduler.continuous_action_hold

        with self.scheduler.action_frame():
            intent = active_entity.get_next_action_intent()
            from simulator.vm.enemy_port import EnemyKit, EnemyActionContext
            is_char_kit = getattr(active_entity, "kit", None) is not None and not isinstance(active_entity.kit, EnemyKit)
            if is_char_kit:
                if (
                    action_override is None
                    and not getattr(active_entity, "is_enemy", False)
                    and not getattr(active_entity, "is_countdown", False)
                ):
                    hook = getattr(self, "intervention_hook", None)
                    decide_turn = getattr(hook, "decide_turn_action", None) if hook is not None else None
                    if callable(decide_turn):
                        turn_dec = decide_turn(active_entity, is_natural_turn=is_natural_turn_action)
                        if turn_dec is not None:
                            if turn_dec[0] is not None:
                                action_override = turn_dec[0]
                            if target_ids is None and len(turn_dec) > 1 and turn_dec[1] is not None:
                                target_ids = turn_dec[1]
                if action_override is not None:
                    req_kind = action_override
                elif getattr(active_entity, "is_memosprite", False):
                    req_kind = ActionKind.SKILL
                else:
                    req_kind = ActionKind.SKILL if intent == "E" else ActionKind.BASIC
                defn = active_entity.kit.definition(req_kind)

                if defn.cost.sp > 0 and not self.can_consume_sp(active_entity.name, defn.cost.sp):
                    actual_kind = ActionKind.BASIC
                    defn = active_entity.kit.definition(actual_kind)
                    actual_action = f"{defn.name} (SP不足降级)"
                else:
                    actual_kind = req_kind
                    actual_action = defn.name

                if defn.cost.sp != 0:
                    self.resolver.enqueue(ModifySPEffect(active_entity.name, -defn.cost.sp, f"施放{defn.name}"))

                if advance_policy:
                    active_entity.advance_policy()

                self._run_kit_action_frame(
                    active_entity,
                    kind=actual_kind,
                    defn=defn,
                    action_type=actual_action,
                    description=f"施放【{defn.name}】",
                    target_ids=target_ids if target_ids is not None else (),
                    is_natural_turn_action=is_natural_turn_action,
                    schedule_category=schedule_category,
                    owner_turn_id=owner_turn_id,
                    owner_turn_actor_id=owner_turn_actor,
                    should_publish=should_publish,
                )
            else:
                self._action_seq += 1
                fallback_action_id = self._action_seq
                self._av_batch_seq += 1
                if not active_entity.is_enemy and not getattr(active_entity, "is_countdown", False):
                    is_skill = (action_override == ActionKind.SKILL) if action_override is not None else (intent == "E")
                    if is_skill:
                        if self.sp.can_consume(1):
                            actual_action = "Skill"
                            self.resolver.enqueue(ModifySPEffect(active_entity.name, -1, "施放战技"))
                        else:
                            actual_action = "BasicAttack (SP不足降级)"
                            self.resolver.enqueue(ModifySPEffect(active_entity.name, 1, "战技点不足，降级普攻"))
                    else:
                        actual_action = "BasicAttack"
                        self.resolver.enqueue(ModifySPEffect(active_entity.name, 1, "施放普攻"))
                else:
                    actual_action = "EnemySkill"

                if advance_policy:
                    active_entity.advance_policy()

                if should_publish:
                    self.emit_event(ActionExecuteEvent(
                        av=round(self.current_av, 2),
                        cycle=self.current_cycle,
                        actor_id=active_entity.name,
                        actor_name=active_entity.name,
                        action_type=actual_action,
                        description=f"执行 {actual_action}",
                        action_id=fallback_action_id,
                        target_ids=tuple(target_ids or ()),
                    ))

                if active_entity.action_callback:
                    active_entity.action_callback(active_entity, self.resolver, actual_action)
                elif active_entity.is_enemy and not getattr(active_entity, "is_countdown", False):
                    if getattr(active_entity, "kit", None) is not None and isinstance(active_entity.kit, EnemyKit):
                        self._run_enemy_turn_frame(active_entity)
                    else:
                        allies = [e for e in self.entities if not e.is_enemy and not getattr(e, "is_countdown", False)]
                        if allies:
                            rng = getattr(self, "rng", None)
                            if rng is None:
                                import random as _random
                                rng = _random
                            target = max(
                                allies,
                                key=lambda a: self.status_mgr.calculate_stat(
                                    a.name, float(getattr(a, "base_aggro", 100.0) or 100.0), StatType.AGGRO
                                ) + rng.uniform(0, 30),
                            )
                            req = DamageRequest(attacker=active_entity, target=target, skill_multiplier=1.2)
                            self.resolver.enqueue(ApplyDamageEffect(request=req, toughness_reduction=0.0, element="Physical"))

                self.resolver.resolve_all()
                if should_publish:
                    self.emit_event(PrimaryDamageCompleteEvent(
                        av=round(self.current_av, 2),
                        cycle=self.current_cycle,
                        actor_id=active_entity.name,
                        actor_name=active_entity.name,
                        action_type=actual_action,
                        action_kind=None,
                        skill_config_id=0,
                        action_id=fallback_action_id
                    ))
                    self.emit_event(ActionEndEvent(
                        av=round(self.current_av, 2),
                        cycle=self.current_cycle,
                        actor_id=active_entity.name,
                        actor_name=active_entity.name,
                        action_type=actual_action,
                        action_kind=None,
                        skill_config_id=0,
                        action_id=fallback_action_id
                    ))

            self._run_char_one_more_chain(
                active_entity,
                is_char_kit=is_char_kit,
                target_ids=target_ids,
                is_natural_turn_action=is_natural_turn_action,
                schedule_category=schedule_category,
                owner_turn_id=owner_turn_id,
                owner_turn_actor=owner_turn_actor,
                should_publish=should_publish,
                prev_hold=prev_hold,
            )

    def execute_extra_turn(
        self,
        actor_id: str,
        *,
        action_override: Optional[ActionKind] = None,
        target_ids: Optional[Tuple[str, ...]] = None,
        schedule_category: ActionScheduleCategory = ActionScheduleCategory.RESERVED_EXTRA_TURN,
        advance_policy: bool = True,
    ) -> Optional[Entity]:
        """执行指定角色的追加回合 (`追加ターン` = 纯粹的额外 Action，绝非自然回合 Turn)。

        核心语义契约 (对齐 Asagi 视频 1 & 2 与官方 Veritas 日志)：
        - 不触发 `TurnBeginEvent` / `TurnEndEvent`；
        - 不结算回合初/回合末状态计时 (`tick_on_turn_begin` / `tick_on_turn_end`)，1 回合 Buff 不会在此衰减，DoT 不会在此跳伤；
        - 不重置时间轴行动距离 (`reset_distance`)；
        - 保持 `self._current_turn_entity` 为当前时间轴自然回合拥有者：若该追加回合发生在自身自然回合内，
          其消耗的 SP 会累加至自身当前回合的 SP 消耗计数；若发生在队友回合内，则不计入自身回合 SP 消耗。
        """
        ent = self.get_entity(actor_id)
        if ent is None or (ent.current_hp <= 0 and not getattr(ent, "is_infinite_hp", False)):
            return None
        self._execute_action(
            ent,
            action_override=action_override,
            target_ids=target_ids,
            is_natural_turn_action=False,
            schedule_category=schedule_category,
            advance_policy=advance_policy,
        )
        if self.scheduler.can_auto_drain():
            self.scheduler.drain()
        return ent

    def _end_current_turn(self, active_entity: Entity) -> None:
        """执行自然回合收尾：结算回合末状态时钟、韧性恢复、发布 TurnEndEvent 并重置跑道距离。"""
        if getattr(active_entity, "_skip_next_turn_end_tick", False):
            active_entity._skip_next_turn_end_tick = False
        else:
            self.status_mgr.tick_on_turn_end(active_entity)
            vm_rt = getattr(self, "vm_runtime", None)
            if vm_rt is not None:
                vm_rt.modifier_engine.check_property_changes(active_entity.name)

        if active_entity.is_broken and self._turn_began_broken:
            active_entity.is_broken = False
            active_entity.current_toughness = active_entity.max_toughness
            self.emit_event(ToughnessRecoverEvent(
                av=round(self.current_av, 2),
                cycle=self.current_cycle,
                target_name=active_entity.name,
                max_toughness=active_entity.max_toughness
            ))

        self.emit_event(TurnEndEvent(
            av=round(self.current_av, 2),
            cycle=self.current_cycle,
            actor_id=active_entity.name,
            actor_name=active_entity.name,
            turn_id=self._turn_id
        ))
        _jump_natural = bool(getattr(active_entity, "_vm_immediate_jump", False))
        if _jump_natural:
            active_entity._vm_immediate_jump = False
        if getattr(active_entity, "_vm_skip_reset_dist_on_turn_end", False):
            active_entity._vm_skip_reset_dist_on_turn_end = False
            active_entity._vm_turn_set_delay_dist = None
            self._pending_turn_reset_distance = None
            if getattr(active_entity, "_action_state_false_keys", None):
                active_entity.distance_remaining = 1e12
                if getattr(active_entity, "_saved_distance_before_action_state_false", None) is None:
                    setattr(active_entity, "_saved_distance_before_action_state_false", 10000.0)
            elif active_entity.distance_remaining <= 0.0:
                self.notify_entity_ready(active_entity.name, allow_jump_natural=_jump_natural)
        else:
            _pending_dist = getattr(self, "_pending_turn_reset_distance", None)
            reset_dist = 10000.0 if _pending_dist is None else _pending_dist
            _set_delay_dist = getattr(active_entity, "_vm_turn_set_delay_dist", None)
            if _set_delay_dist is not None:
                active_entity._vm_turn_set_delay_dist = None
                reset_dist = max(0.0, float(reset_dist) + float(_set_delay_dist))
            self._pending_turn_reset_distance = None
            if getattr(active_entity, "_action_state_false_keys", None):
                setattr(active_entity, "_saved_distance_before_action_state_false", float(reset_dist))
                active_entity.distance_remaining = 1e12
            else:
                active_entity.reset_distance(reset_dist)
                if active_entity.distance_remaining <= 0.0:
                    self.notify_entity_ready(active_entity.name, allow_jump_natural=_jump_natural)
        active_entity._vm_skip_current_turn = False
        self._current_turn_entity = None
        self._turn_primary_action_done = False
        self._turn_owner_sp_consumed = 0
        self._turn_began_broken = False

    def finish_continuous_turn(self) -> Optional[Entity]:
        """解除连续行动锁定 (如 Archer 结束连续战技状态)，排空被锁定的预约动作队列并正式结束当前自然回合。"""
        self.scheduler.continuous_action_hold = False
        turn_actor = self._current_turn_entity.name if self._current_turn_entity is not None else None
        if self.auto_ult:
            self.enqueue_ready_ultimates(window="after_action", window_actor=turn_actor)
        self.scheduler.drain()
        if self.auto_ult:
            self.check_and_cast_ultimates(window="after_action", window_actor=turn_actor)
        active_entity = self._current_turn_entity
        if active_entity is not None and not self.scheduler.continuous_action_hold:
            self._end_current_turn(active_entity)
        return active_entity

    def execute_current_turn(
        self, 
        action_override: Optional[ActionKind] = None, 
        target_ids: Optional[Tuple[str, ...]] = None,
        actor: Optional[Entity] = None
    ) -> Entity:
        """执行当前到达终点实体的回合动作，结算伤害、派生追击/自动技、终结技抢断、状态时钟与回合结束。"""
        if actor is not None:
            active_entity = actor
            if self._current_turn_entity is None:
                self._current_turn_entity = active_entity
                self._turn_id += 1
                self._turn_owner_sp_consumed = 0
                self._turn_primary_action_done = False
                self._turn_began_broken = bool(active_entity.is_broken)
        else:
            active_entity = self._current_turn_entity
            if active_entity is None:
                active_entity = self.advance_to_next_turn()
                if active_entity is None:
                    raise RuntimeError("场上无可用实体执行行动")

        if self._has_turn_begin_hook():
            self._invoke_turn_begin(active_entity)
            if self.scheduler.has_pending():
                self.scheduler.drain()

        _vm_rt_ctrl = getattr(self, "vm_runtime", None)
        _actor_dead = (
            float(getattr(active_entity, "current_hp", 0.0)) <= 0.0
            and not getattr(active_entity, "is_infinite_hp", False)
        )
        _no_living_enemies_for_ally = (
            not getattr(active_entity, "is_enemy", False)
        ) and not any(
            getattr(e, "is_enemy", False)
            and not getattr(e, "is_countdown", False)
            and not getattr(e, "_is_stage_controller", False)
            and (float(getattr(e, "current_hp", 0.0)) > 0.0 or getattr(e, "is_infinite_hp", False))
            for e in self.entities
        )
        if getattr(active_entity, "_vm_skip_current_turn", False):
            active_entity._vm_skip_current_turn = False
        elif _actor_dead or _no_living_enemies_for_ally:
            pass
        elif _vm_rt_ctrl is not None and _vm_rt_ctrl.modifier_engine.has_behavior_flag(active_entity.name, "DisableAction"):
            pass
        else:
            self._execute_action(
                active_entity,
                action_override=action_override,
                target_ids=target_ids,
                is_natural_turn_action=True,
            )
        self._turn_primary_action_done = True

        if self.auto_ult:
            self.enqueue_ready_ultimates(window="after_action", window_actor=active_entity.name)

        # 当前动作结算完毕后，按实机调度规则排空所有已入队的追加攻击 / 即时追加回合 / 预约动作队列 / 旅姬追加回合
        self.scheduler.drain()

        if self.auto_ult and not self.scheduler.continuous_action_hold:
            self.check_and_cast_ultimates(window="after_action", window_actor=active_entity.name)

        # 若当前处于连续行动锁定 (如 Archer 灵子回路连接尚未结束)，挂起自然回合结束直至锁定解除
        if not self.scheduler.continuous_action_hold:
            if self._has_pre_turn_end_hook():
                self._invoke_pre_turn_end(active_entity)
                self.scheduler.drain()
                if self.auto_ult and not self.scheduler.continuous_action_hold:
                    self.check_and_cast_ultimates(window="pre_turn_end", window_actor=active_entity.name)
            self._end_current_turn(active_entity)
            if self._has_turn_action_completed_hook():
                self._invoke_turn_action_completed(active_entity)
                self.scheduler.drain()
                if self.auto_ult and not self.scheduler.continuous_action_hold:
                    self.check_and_cast_ultimates(window="turn_end", window_actor=active_entity.name)
            _vm_rt_auto = getattr(self, "vm_runtime", None)
            if _vm_rt_auto is not None and not self.scheduler.continuous_action_hold:
                _vm_rt_auto.trigger_auto_use_ultra_skills()
                self.scheduler.drain()
        else:
            if self._has_turn_action_completed_hook():
                self._invoke_turn_action_completed(active_entity)
                self.scheduler.drain()
        return active_entity

    def is_current_turn_auto(self) -> bool:
        """判断当前准备行动的实体动作是否为全自动非交互式动作 (如长夜开局由天赋拉条的自动喷水《追忆，蹁跹，如雨》)。"""
        info = self.inspector.get_turn_action_info()
        actions = info.get("actions", [])
        return len(actions) > 0 and all(a.get("is_auto", False) for a in actions)

    def advance_to_interactive_turn(self, max_auto_steps: int = 10) -> Optional[Entity]:
        """自动顺次执行所有全自动非交互式动作，直接推进并停在第一个真正需要玩家手动操作决策的回合。"""
        for _ in range(max_auto_steps):
            if self.is_current_turn_auto():
                self.step()
            else:
                break
        return self._current_turn_entity or self.advance_to_next_turn()

    def step(
        self, 
        action_override: Optional[ActionKind] = None, 
        target_ids: Optional[Tuple[str, ...]] = None
    ) -> Optional[Entity]:
        if not self.entities:
            return None
        # 战斗结束判定: 任一方无存活实体时不再推进回合
        # (否则行动方会在空目标列表上执行动作; 波次切换由驱动方在 step 之间完成)
        def _side_alive(is_enemy_side: bool) -> bool:
            return any(
                e.is_enemy == is_enemy_side and (e.current_hp > 0 or getattr(e, "is_infinite_hp", False))
                for e in self.entities
            )
        if not _side_alive(True) or not _side_alive(False):
            return None
        if self._current_turn_entity is None:
            actor = self.advance_to_next_turn()
            if not actor:
                return None
        return self.execute_current_turn(action_override=action_override, target_ids=target_ids)

    def can_cast_ultimate(self, actor_id: str) -> bool:
        ent = self.get_entity(actor_id)
        if not ent or getattr(ent, "kit", None) is None:
            return False
        if hasattr(ent.kit, "can_cast_ultimate"):
            return ent.kit.can_cast_ultimate(ent)
        return ent.max_energy > 0 and ent.energy >= ent.max_energy

    def get_ready_ultimates(self) -> List[Entity]:
        return [e for e in self.entities if not e.is_enemy and self.can_cast_ultimate(e.name)]

    def _execute_ultimate_now(self, actor_id: str, target_ids: Optional[Tuple[str, ...]] = None) -> bool:
        """当预约终结技从 ActionScheduler._reserved_queue 出队时实际执行终结技与扣能。"""
        ent = self.get_entity(actor_id)
        if not ent or getattr(ent, "kit", None) is None:
            return False

        try:
            defn = ent.kit.definition(ActionKind.ULTIMATE)
        except Exception:
            return False

        old_e = ent.energy
        pre_ult_cb = getattr(self, "_on_before_ult_cost", None)
        if callable(pre_ult_cb):
            pre_ult_cb(ent.name, float(old_e))
        if hasattr(ent.kit, "consume_ultimate_cost"):
            if not ent.kit.consume_ultimate_cost(ent):
                return False
        else:
            if ent.max_energy > 0 and ent.energy < ent.max_energy:
                return False
            ent.energy = 0.0

        cost_e = old_e - ent.energy
        if hasattr(self, "tracer") and self.tracer and cost_e > 0:
            self.tracer.record_energy_change(
                entity=ent.name,
                old_val=old_e,
                new_val=ent.energy,
                max_energy=ent.max_energy,
                cause_desc=f"施放终结技《{defn.name}》消耗能量 (-{cost_e:.1f} 点)",
                source_plugin="终结技施放"
            )

        owner_turn_actor = self._current_turn_entity.name if self._current_turn_entity is not None else None
        owner_turn_id = self._turn_id if self._current_turn_entity is not None else None
        active_intent = getattr(self.scheduler, "active_intent", None)
        should_publish = not (active_intent is not None and active_intent.publish_execute_event)

        self._run_kit_action_frame(
            ent,
            kind=ActionKind.ULTIMATE,
            defn=defn,
            action_type=f"Ultimate ({defn.name})",
            description=f"【{ent.name}】能量充盈，抢断插入终结技【{defn.name}】！",
            target_ids=target_ids if target_ids is not None else (),
            is_natural_turn_action=False,
            schedule_category=ActionScheduleCategory.ULTIMATE,
            owner_turn_id=owner_turn_id,
            owner_turn_actor_id=owner_turn_actor,
            should_publish=should_publish,
            notify_all_kits_action_end=True,
            include_actor_kit_hooks=True,
        )
        return True

    def request_ultimate(self, actor_id: str, target_ids: Optional[Tuple[str, ...]] = None) -> bool:
        """预约一次终结技并挂入 ActionScheduler (统一进入 `_reserved_queue` 参与严格 FIFO 排队)。"""
        ent = self.get_entity(actor_id)
        if not ent or getattr(ent, "kit", None) is None:
            return False
        if not self.can_cast_ultimate(ent.name):
            return False
        if self.scheduler.has_pending_ultimate(ent.name):
            return False
        try:
            defn = ent.kit.definition(ActionKind.ULTIMATE)
        except Exception:
            return False

        skill_id = resolve_skill_config_id(ent, defn, ActionKind.ULTIMATE)
        self.scheduler.enqueue(
            actor_id=ent.name,
            callback=lambda: self._execute_ultimate_now(ent.name, target_ids=target_ids),
            name=f"Ultimate ({defn.name})",
            category=ActionScheduleCategory.ULTIMATE,
            action_kind=ActionKind.ULTIMATE,
            skill_id=skill_id,
            publish_execute_event=False,
        )
        return True

    def cast_ultimate(self, actor_id: str, target_ids: Optional[Tuple[str, ...]] = None) -> bool:
        """预约终结技并在当前处于顶层安全动作边界时立即触发调度器排空。"""
        if not self.request_ultimate(actor_id, target_ids=target_ids):
            return False
        if self.scheduler.can_auto_drain():
            self.scheduler.drain()
        return True

    def enqueue_ready_ultimates(
        self,
        *,
        window: str = "after_action",
        window_actor: Optional[str] = None,
    ) -> List[str]:
        """扫描全场能量已满的我方角色并将其终结技按序挂入预约队列。"""
        ready = self.get_ready_ultimates()
        if not ready:
            return []
        hook = getattr(self, "intervention_hook", None)
        decide_fn = getattr(hook, "decide_ultimates", None) if hook is not None else None
        plan = None
        if callable(decide_fn):
            prev_win = getattr(self, "_ult_window", "after_action")
            prev_actor = getattr(self, "_ult_window_actor", None)
            self._ult_window = window
            self._ult_window_actor = window_actor
            try:
                plan = decide_fn(ready)
            finally:
                self._ult_window = prev_win
                self._ult_window_actor = prev_actor
        queued = []
        if plan is not None:
            for item in plan:
                if isinstance(item, tuple):
                    actor_id, tgt_ids = str(item[0]), (item[1] if len(item) > 1 else None)
                else:
                    actor_id, tgt_ids = str(item), None
                if self.request_ultimate(actor_id, target_ids=tgt_ids):
                    queued.append(actor_id)
            return queued
        for e in ready:
            if self.request_ultimate(e.name):
                queued.append(e.name)
        return queued

    def check_and_cast_ultimates(
        self,
        *,
        window: str = "after_action",
        window_actor: Optional[str] = None,
    ) -> List[str]:
        casted = self.enqueue_ready_ultimates(window=window, window_actor=window_actor)
        if casted and self.scheduler.can_auto_drain():
            self.scheduler.drain()
        return casted

    def insert_ultimate(self, entity: Entity, description: str = "释放终结技", sp_change: int = 0):
        self.resolver.enqueue(InterruptActionEffect(
            actor=entity,
            description=description,
            sp_change=sp_change
        ))
        self.resolver.resolve_all()

    def run_until_av(self, max_av: float = 150.0):
        while True:
            alive_allies = [e for e in self.entities if not e.is_enemy and (e.current_hp > 0 or getattr(e, "is_infinite_hp", False))]
            alive_enemies = [e for e in self.entities if e.is_enemy and (e.current_hp > 0 or getattr(e, "is_infinite_hp", False))]
            if not alive_allies or not alive_enemies:
                break
            nxt = self.peek_next_actor()
            next_av = nxt.remaining_av if nxt is not None else float("inf")
            if self.current_av + next_av > max_av:
                break
            actor = self.step()
            yield actor

    # --- 状态快照与查询委托接口 (由 BattleInspector 提供实现) ---
    def get_turn_action_info(self) -> Dict[str, Any]:
        return self.inspector.get_turn_action_info()

    def print_turn_action_info(self) -> None:
        self.inspector.print_turn_action_info()

    def get_battle_status(self) -> Dict[str, Any]:
        return self.inspector.get_battle_status()

    @property
    def status(self) -> Dict[str, Any]:
        return self.inspector.get_battle_status()

    def query_status(self, query: str = "") -> Any:
        return self.inspector.query_status(query)


__all__ = ["TurnSimulator", "Entity", "SimulatorCombatPort"]
