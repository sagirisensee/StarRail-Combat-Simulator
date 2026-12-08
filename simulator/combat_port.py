"""Kit 与底层战斗引擎基础设施之间的窄接口契约及标准适配器实现 (Combat Port & Adapter).

设计原则：
- 所有业务插件（角色 Kit、光锥 LightCone、遗器 RelicSet）仅通过 CombatPort 与引擎交互；
- 严禁插件直接访问 `self.port.sim` 或 `self.port._get_entity` 内部私有结构；
- `SimulatorCombatPort` 将插件的窄接口请求桥接为 `EffectResolver` 队列事务、`StatusManager` 状态更新与 `EventBus` 事实事件。
"""
import sys
from dataclasses import dataclass, field
from enum import Enum, auto
from typing import Callable, Protocol, Tuple, Optional, Any, Dict, TYPE_CHECKING
from .actions import (
    ActionKind,
    ActionScheduleCategory,
    DamageType,
    FollowUpPhase,
    TargetMode,
)
from .effects import (
    AdvanceActionEffect, DelayActionEffect, ModifySPEffect, ApplyDamageEffect, DamageRequest
)
from .events import (
    ActionExecuteEvent, HealAppliedEvent, ShieldAppliedEvent, HPLostEvent,
    SpiritSummonedEvent, SpiritDespawnEvent
)
from .lifecycle import emit_sim_event
from .status import Modifier, ModifierOp, DurationTiming, StatType, StackPolicy, StatusInstance, StatusTag

if TYPE_CHECKING:
    from .core import TurnSimulator
    from .entity import Entity


@dataclass(frozen=True)
class BuffSpec:
    key: str
    name: str
    source_id: str
    target_id: str
    modifiers: Tuple[Modifier, ...]
    duration: Optional[int] = 1
    timing: DurationTiming = DurationTiming.TARGET_TURN_END
    stack_policy: StackPolicy = StackPolicy.REPLACE
    skip_current_clock: bool = False
    category: str = "buff"
    description: Optional[str] = None
    tags: Tuple[str, ...] = ()
    stacks: int = 1
    max_stacks: int = 1
    parent_key: Optional[str] = None
    parent_target_name: Optional[str] = None


class SpawnPhase(Enum):
    """召唤物入场生命周期四阶段状态机。"""
    REGISTER = auto()      # 实体注册与基础数据就绪 (可查询但不可行动)
    BROADCAST = auto()     # 入场事件广播与阶段插件通知
    STABILIZE = auto()     # 因果链稳定化 (属性对账、光环同步与被动效果排空)
    ACTION_GATE = auto()   # 行动门释放 (校验 generation 存活并移交 Scheduler 调度)


@dataclass
class SpawnContext:
    """召唤物入场屏障上下文。"""
    token: int
    entity_id: str
    entity_generation: int
    phase: SpawnPhase = SpawnPhase.REGISTER
    ready: bool = False
    cancelled: bool = False


class CombatPort(Protocol):
    """技能/光锥/遗器处理器调用的安全基础设施端口契约。"""
    # --- 0. 战斗时钟 ---
    def battle_av(self) -> float: ...
    # --- 1. 阵营与从属关系查询 ---
    def entity_exists(self, entity_id: str) -> bool: ...
    def is_action_ready(self, entity_id: str) -> bool: ...
    def is_ally(self, actor_id: str) -> bool: ...
    def is_memosprite(self, entity_id: str) -> bool: ...
    def get_master_name(self, entity_id: str) -> Optional[str]: ...
    def is_own_memosprite(self, master_id: str, entity_id: str) -> bool: ...
    def is_in_turn(self) -> bool: ...
    def is_attack_action(self, actor_id: str, action_kind: Any = None, action_type: str = "") -> bool: ...
    def allies(self, actor_id: str) -> Tuple[str, ...]: ...
    def enemies(self, actor_id: str) -> Tuple[str, ...]: ...
    def selectable_enemies(self, actor_id: str) -> Tuple[str, ...]: ...
    def count_allies_by_path(self, actor_id: str, path_name: str) -> int: ...
    def entity_path(self, entity_id: str) -> str: ...
    def relic_set_pieces(self, entity_id: str, set_key: Any) -> int: ...

    # --- 2. 实时属性与白字基准查询 ---
    def stat(
        self,
        entity_id: str,
        stat: StatType,
        *,
        exclude_tags: Tuple[str, ...] = ()
    ) -> float: ...
    def base_stat(self, entity_id: str, stat: StatType) -> float: ...
    def white_stat(self, entity_id: str, stat: StatType) -> float: ...
    def max_energy(self, entity_id: str) -> float: ...
    def current_hp(self, entity_id: str) -> float: ...
    def max_hp(self, entity_id: str) -> float: ...
    def hp_ratio(self, entity_id: str) -> float: ...
    def adjust_current_hp(self, entity_id: str, delta: float) -> float: ...

    # --- 3. 状态管理与语义检索 ---
    def has_status(self, target_id: str, key: str) -> bool: ...
    def statuses(
        self,
        target_id: str,
        *,
        category: Optional[str] = None,
        include_tags: Tuple[str, ...] = (),
        exclude_tags: Tuple[str, ...] = ()
    ) -> Tuple[StatusInstance, ...]: ...
    def upsert_status(self, spec: BuffSpec) -> None: ...
    def remove_status(self, target_id: str, key: str) -> None: ...
    def dispel(self, target_id: str, is_debuff: bool = True) -> None: ...

    # --- 4. 战斗动作与资源指令 ---
    def advance(self, source_id: str, target_id: str, ratio: float) -> None: ...
    def delay(self, source_id: str, target_id: str, ratio: float) -> None: ...
    def request_immediate_action(self, entity_id: str) -> None: ...
    def cancel_immediate_action(self, entity_id: str) -> None: ...
    def set_distance(self, entity_id: str, distance: float) -> None: ...
    def set_base_speed(self, entity_id: str, speed: float) -> None: ...
    def change_sp(self, source_id: str, amount: int, reason: str) -> None: ...
    def set_sp_cap(self, new_cap: int) -> None: ...
    def gain_energy(self, entity_id: str, amount: float, cause: str = "", source_plugin: str = "") -> None: ...
    def gain_hit_energy(self, entity_id: str, base_amount: float = 5.0, cause: str = "") -> float: ...
    def heal(self, source_id: str, target_id: str, amount: float) -> None: ...
    def add_shield(self, source_id: str, target_id: str, amount: float, duration: int = 3) -> None: ...
    def attack(
        self,
        source_id: str,
        target_id: str,
        *,
        element: str,
        atk_multiplier: float = 0.0,
        flat_damage: float = 0.0,
        toughness_damage: float,
        damage_tag: str = "direct",
        damage_type: Optional[DamageType] = None,
        ignore_weakness: bool = False,
        scaling_stat: str = "atk",
        force_crit: Optional[bool] = None,
        fixed_crit_dmg: Optional[float] = None,
        extra_dmg_boost: float = 0.0,
        extra_def_ignore: float = 0.0,
        extra_res_pen: float = 0.0,
        extra_vuln: float = 0.0,
        extra_crit_dmg: float = 0.0,
        extra_crit_rate: float = 0.0,
        fixed_crit_rate: Optional[float] = None,
        vm_hit_hooks_applied: bool = False,
        source_entity: Optional[Any] = None,
        is_elation_dmg: bool = False,
        elation_level_base: float = 0.0,
        elation_point_num: float = 0.0,
        extra_elation: float = 0.0,
        extra_elation_extra: float = 0.0,
        property_source_id: Optional[str] = None,
    ) -> None: ...
    def schedule_follow_up(
        self,
        actor_id: str,
        callback: Callable[[], None],
        *,
        name: str = "FollowUpAttack",
        phase: Optional[FollowUpPhase] = None,
        skill_id: int = 0,
        publish_execute_event: bool = True,
    ) -> None: ...
    def enqueue_follow_up(
        self,
        *,
        actor_id: str,
        name: str,
        skill_id: Optional[int] = None,
        callback: Callable[[], None],
    ) -> None: ...
    def schedule_extra_action(
        self,
        actor_id: str,
        callback: Callable[[], None],
        *,
        name: str = "",
        category: ActionScheduleCategory = ActionScheduleCategory.AUTO_SKILL,
        action_kind: Optional[ActionKind] = None,
        skill_id: int = 0,
        publish_execute_event: bool = True,
        preempt_follow_up: bool = False,
    ) -> None: ...
    def schedule_extra_turn(
        self,
        actor_id: str,
        callback: Optional[Callable[[], None]] = None,
        *,
        name: str = "",
        category: ActionScheduleCategory = ActionScheduleCategory.RESERVED_EXTRA_TURN,
        action_kind: Optional[ActionKind] = None,
        target_ids: Optional[Tuple[str, ...]] = None,
        skill_id: int = 0,
        preempt_follow_up: bool = False,
        advance_policy: bool = True,
        publish_execute_event: Optional[bool] = None,
    ) -> None: ...
    def queue_ultimate(self, actor_id: str, target_ids: Optional[Tuple[str, ...]] = None) -> bool: ...
    def turn_sp_consumed(self, entity_id: str) -> int: ...
    def lose_hp(self, entity_id: str, amount: float, cause: str = "", *, absorb_by_shield: bool = False) -> None: ...
    def resolve_effects(self) -> None: ...
    def publish_action(self, actor_id: str, name: str, kind: Any, skill_id: int = 0) -> None: ...
    @property
    def tracer(self) -> Any: ...
    def is_countdown(self, entity_id: str) -> bool: ...
    def is_boss(self, entity_id: str) -> bool: ...
    def summon_spirit(
        self,
        owner_id: str,
        name: str,
        base_speed: float,
        max_hp: float,
        kit_class: Any = None,
        kit_args: Optional[dict] = None,
        *,
        is_memosprite: bool = True,
        is_countdown: bool = False,
        white_hp_ratio: float = 1.0
    ) -> Any: ...
    def despawn_spirit(self, name: str, reason: str = "") -> None: ...
    def get_active_proxy(self, entity_id: str) -> Optional[str]: ...
    def is_action_suppressed(self, entity_id: str) -> bool: ...
    def set_action_suppressed(self, entity_id: str, suppressed: bool) -> None: ...
    def register_proxy(self, original_id: str, proxy_id: str) -> None: ...
    def remove_proxy(self, original_id: str) -> None: ...


class SimulatorCombatPort:
    """TurnSimulator 与业务插件（KitHandler / LightConeHandler / RelicSetHandler）之间的标准窄接口实现。"""
    def __init__(self, simulator: "TurnSimulator"):
        self.sim = simulator
        self._last_followup_frame = None
        self._last_followup_actor = None
        self._spawn_token_seq: int = 0
        self._spawn_generations: Dict[str, int] = {}
        self._spawn_barriers: Dict[str, SpawnContext] = {}
        self._preserved_memosprite_statuses: Dict[str, List[Any]] = {}
        self._known_masters: Dict[str, str] = {}
        self._known_memosprites: set = set()
        self._proxies: Dict[str, str] = {}
        self._proxy_reverse: Dict[str, str] = {}
        self._suppressed_entities: Set[str] = set()

    def get_active_proxy(self, entity_id: str) -> Optional[str]:
        return self._proxies.get(entity_id)

    def is_action_suppressed(self, entity_id: str) -> bool:
        return entity_id in self._suppressed_entities or entity_id in self._proxies

    def set_action_suppressed(self, entity_id: str, suppressed: bool) -> None:
        if suppressed:
            self._suppressed_entities.add(entity_id)
        else:
            self._suppressed_entities.discard(entity_id)

    def register_proxy(self, original_id: str, proxy_id: str) -> None:
        self._proxies[original_id] = proxy_id
        self._proxy_reverse[proxy_id] = original_id
        self._suppressed_entities.add(original_id)

    def remove_proxy(self, original_id: str) -> None:
        proxy_id = self._proxies.pop(original_id, None)
        if proxy_id:
            self._proxy_reverse.pop(proxy_id, None)
        self._suppressed_entities.discard(original_id)

    def is_action_ready(self, entity_id: str) -> bool:
        """检查实体是否已完成入场屏障稳定化并具备行动资格。"""
        ent = self._get_entity(entity_id)
        if not ent:
            return False
        ctx = self._spawn_barriers.get(ent.name)
        if ctx is not None:
            return ctx.ready and not ctx.cancelled
        return True

    @property
    def tracer(self):
        return getattr(self.sim, 'tracer', None)

    def battle_av(self) -> float:
        """当前战斗时钟 (AV)。供插件按施放簇/时点判定窗口语义, 只读。"""
        return float(getattr(self.sim, "current_av", 0.0))

    def is_in_turn(self) -> bool:
        """判定当前是否处于正规战斗回合或动作执行期（排除战前秘技阶段）。"""
        if getattr(self.sim, "_in_technique_phase", False) or not getattr(self.sim, "battle_started", False):
            return False
        return True

    def _get_entity(self, name_or_id: str) -> Optional["Entity"]:
        for e in self.sim.entities:
            if e.name == name_or_id or str(getattr(e, "avatar_id", "")) == str(name_or_id):
                return e
        return None

    def entity_exists(self, entity_id: str) -> bool:
        return self._get_entity(entity_id) is not None

    def is_memosprite(self, entity_id: str) -> bool:
        ent = self._get_entity(entity_id)
        if ent:
            res = bool(getattr(ent, "is_memosprite", False))
            if res:
                self._known_memosprites.add(entity_id)
            return res
        return entity_id in getattr(self, "_known_memosprites", set())

    def is_ally(self, actor_id: str) -> bool:
        ent = self._get_entity(actor_id)
        if ent:
            return not ent.is_enemy
        enemies = [e.name for e in self.sim.entities if e.is_enemy]
        return bool(actor_id) and actor_id not in enemies

    def get_master_name(self, entity_id: str) -> Optional[str]:
        ent = self._get_entity(entity_id)
        if ent and getattr(ent, "master_name", None):
            self._known_masters[entity_id] = ent.master_name
            return ent.master_name
        return getattr(self, "_known_masters", {}).get(entity_id)

    def is_own_memosprite(self, master_id: str, entity_id: str) -> bool:
        ent = self._get_entity(entity_id)
        if ent:
            res = bool(getattr(ent, "is_memosprite", False) and getattr(ent, "master_name", None) == master_id)
            if res:
                self._known_memosprites.add(entity_id)
                self._known_masters[entity_id] = master_id
            return res
        return (entity_id in getattr(self, "_known_memosprites", set()) and
                getattr(self, "_known_masters", {}).get(entity_id) == master_id)

    def is_countdown(self, entity_id: str) -> bool:
        ent = self._get_entity(entity_id)
        return bool(ent and getattr(ent, "is_countdown", False))

    def is_boss(self, entity_id: str) -> bool:
        ent = self._get_entity(entity_id)
        return bool(ent and getattr(ent, "is_boss", False))

    def is_attack_action(self, actor_id: str, action_kind: Any = None, action_type: str = "") -> bool:
        """判定指定实体的某次动作是否属于【攻击】行为（排除纯辅助技能与倒计时实体）。"""
        actor_ent = self._get_entity(actor_id)
        if actor_ent and getattr(actor_ent, "is_countdown", False):
            return False
        # 天赋/被动触发不是攻击行为 (如忆灵召唤/退场天赋的施放记录补发),
        # 不触发「施放攻击时」类联动 (知更鸟气氛值等)
        if action_kind == ActionKind.TALENT:
            return False
        if action_kind in (ActionKind.BASIC, ActionKind.FOLLOW_UP, ActionKind.ELATION_SKILL) or action_type in ("BasicAttack", "FollowUpAttack"):
            return True
        ent = self._get_entity(actor_id)
        if ent and getattr(ent, "kit", None) is not None and action_kind is not None:
            try:
                defn = ent.kit.definition(action_kind)
                if defn and getattr(defn, "target_mode", None) is not None:
                    return defn.target_mode in (
                        TargetMode.SINGLE_ENEMY,
                        TargetMode.ALL_ENEMIES,
                        TargetMode.BLAST,
                        TargetMode.BOUNCE,
                    )
            except Exception:
                pass
        return True

    def allies(self, actor_id: str) -> Tuple[str, ...]:
        actor = self._get_entity(actor_id)
        if not actor:
            return ()
        res = []
        for e in self.sim.entities:
            if e.is_enemy != actor.is_enemy or getattr(e, "unspawned", False):
                continue
            if getattr(e, "is_proxy", False):
                continue
            if e.current_hp > 0 or getattr(e, "is_infinite_hp", False):
                res.append(e.name)
        return tuple(res)

    def enemies(self, actor_id: str) -> Tuple[str, ...]:
        actor = self._get_entity(actor_id)
        if not actor:
            return ()
        return tuple(
            e.name for e in self.sim.entities
            if e.is_enemy != actor.is_enemy
            and not getattr(e, "unspawned", False)
            and (e.current_hp > 0 or getattr(e, "is_infinite_hp", False) or getattr(e, "_in_deathrattle_limbo", False))
        )

    def selectable_enemies(self, actor_id: str) -> Tuple[str, ...]:
        """返回指定行动者对立阵营中当前可被选中、未退场且处于存活/锁血/亡语悬停态的实体名称列表。"""
        actor = self._get_entity(actor_id)
        if not actor:
            return ()
        return tuple(
            e.name
            for e in self.sim.entities
            if e.is_enemy != actor.is_enemy
            and not getattr(e, "unspawned", False)
            and not getattr(e, "is_countdown", False)
            and not getattr(e, "is_battle_event", False)
            and not getattr(e, "_is_stage_controller", False)
            and not getattr(e, "is_unselectable", False)
            and (
                e.current_hp > 0
                or getattr(e, "is_infinite_hp", False)
                or getattr(e, "_in_deathrattle_limbo", False)
            )
        )

    def count_allies_by_path(self, actor_id: str, path_name: str) -> int:
        """统计我方阵营中指定命途（如 'Remembrance' / '记忆'）的角色数量（不含伴生忆灵）。"""
        target = path_name.strip().upper()
        path_aliases = {
            "REMEMBRANCE": {"REMEMBRANCE", "8", "记忆"},
            "记忆": {"REMEMBRANCE", "8", "记忆"},
            "HARMONY": {"HARMONY", "同谐"},
            "同谐": {"HARMONY", "同谐"},
            "NIHILITY": {"NIHILITY", "虚无"},
            "虚无": {"NIHILITY", "虚无"},
            "PRESERVATION": {"PRESERVATION", "存护"},
            "存护": {"PRESERVATION", "存护"},
            "ABUNDANCE": {"ABUNDANCE", "丰饶"},
            "丰饶": {"ABUNDANCE", "丰饶"},
            "DESTRUCTION": {"DESTRUCTION", "WARRIOR", "毁灭"},
            "毁灭": {"DESTRUCTION", "WARRIOR", "毁灭"},
            "THE HUNT": {"THE HUNT", "HUNT", "ROGUE", "巡猎"},
            "HUNT": {"THE HUNT", "HUNT", "ROGUE", "巡猎"},
            "巡猎": {"THE HUNT", "HUNT", "ROGUE", "巡猎"},
            "ERUDITION": {"ERUDITION", "MAGE", "智识"},
            "智识": {"ERUDITION", "MAGE", "智识"},
            "ELATION": {"ELATION", "欢愉"},
            "欢愉": {"ELATION", "欢愉"},
        }
        accepted = path_aliases.get(target, {target})
        count = 0
        for ally_name in self.allies(actor_id):
            ent = self._get_entity(ally_name)
            if not ent or getattr(ent, "is_memosprite", False):
                continue
            p = getattr(ent, "path", "")
            p_str = str(getattr(p, "value", p)).strip().upper()
            if p_str in accepted or any(a in p_str for a in accepted):
                count += 1
        return count

    def relic_set_pieces(self, entity_id: str, set_key: Any) -> int:
        """查询指定实体装备的某遗器套装件数 (按注册表套装 ID / 名称 / 别名匹配, 未装备返回 0)。

        插件禁止直接访问实体内部的 relic_handlers 列表, 跨实体套装联动一律经此窄接口查询。
        """
        ent = self._get_entity(entity_id)
        if not ent:
            return 0
        key_str = str(set_key).strip().lower()
        pieces = 0
        for handler in getattr(ent, "relic_handlers", None) or []:
            spec = getattr(handler, "spec", None)
            matched = False
            if spec is not None:
                if isinstance(set_key, int) and getattr(spec, "set_id", None) == set_key:
                    matched = True
                elif key_str.isdigit() and getattr(spec, "set_id", None) == int(key_str):
                    matched = True
                elif str(getattr(spec, "name", "")).lower() == key_str:
                    matched = True
            if matched:
                pieces = max(pieces, int(getattr(handler, "pieces", 0) or 0))
        return pieces

    def white_stat(self, entity_id: str, stat: StatType) -> float:
        """获取实体的基础白字属性（角色白字 + 光锥白字）。"""
        ent = self._get_entity(entity_id)
        if not ent:
            return 0.0
        if stat in (StatType.ATK_BASE, StatType.ATK_PERCENT, StatType.ATK):
            return getattr(ent, "base_white_atk", 0.0) or getattr(ent, "base_atk", 0.0)
        elif stat in (StatType.DEF, StatType.DEF_PERCENT, StatType.DEF_BASE):
            return getattr(ent, "base_white_def", 0.0) or getattr(ent, "base_def", 0.0)
        elif stat == StatType.MAX_HP_PERCENT:
            return getattr(ent, "base_white_hp", 0.0) or getattr(ent, "base_max_hp", getattr(ent, "max_hp", 0.0))
        elif stat == StatType.SPEED:
            return getattr(ent, "base_white_speed", 0.0) or getattr(ent, "base_speed", 0.0)
        elif stat == StatType.DMG_BOOST:
            return getattr(ent, "base_dmg_boost", 0.0)
        return 0.0

    def entity_path(self, entity_id: str) -> str:
        """查询指定实体的命途字符串（未找到或无命途返回空字符串）。"""
        ent = self._get_entity(entity_id)
        if not ent:
            return ""
        p = getattr(ent, "path", "")
        return str(getattr(p, "value", p)).strip()

    def base_stat(self, entity_id: str, stat: StatType) -> float:
        """获取实体的战前静态面板基准属性（不含局内动态 Buff）。"""
        ent = self._get_entity(entity_id)
        if not ent:
            return 0.0
        if stat == StatType.SPEED:
            return float(getattr(ent, "base_speed", 0.0))
        elif stat in (StatType.ATK_BASE, StatType.ATK_PERCENT, StatType.ATK):
            return float(getattr(ent, "base_atk", 0.0))
        elif stat in (StatType.DEF, StatType.DEF_PERCENT, StatType.DEF_BASE):
            return float(getattr(ent, "base_def", 0.0))
        elif stat == StatType.MAX_HP_PERCENT:
            return float(getattr(ent, "base_max_hp", getattr(ent, "max_hp", 0.0)))
        return 0.0

    def stat(
        self,
        entity_id: str,
        stat: StatType,
        *,
        exclude_tags: Tuple[str, ...] = ()
    ) -> float:
        """动态查询实体当前实时属性，支持全量 StatType 与语义标签排除过滤。"""
        ent = self._get_entity(entity_id)
        if not ent:
            return 0.0
        base_val = 0.0
        if stat == StatType.CRIT_DMG:
            base_val = ent.base_crit_dmg
        elif stat == StatType.CRIT_RATE:
            base_val = ent.base_crit_rate
        elif stat == StatType.SPEED:
            base_val = ent.base_speed
        elif stat in (StatType.ATK_BASE, StatType.ATK_PERCENT, StatType.ATK):
            base_val = ent.base_atk
        elif stat in (StatType.DEF, StatType.DEF_PERCENT, StatType.DEF_BASE):
            base_val = getattr(ent, "base_def", 0.0)
        elif stat == StatType.MAX_HP_PERCENT:
            base_val = getattr(ent, "base_max_hp", getattr(ent, "max_hp", 0.0))
        elif stat == StatType.ERR:
            base_val = getattr(ent, "base_err", 1.0)
        elif stat == StatType.BREAK_EFFECT:
            base_val = getattr(ent, "base_break_effect", 0.0)
        elif stat == StatType.EFFECT_RES:
            base_val = getattr(ent, "base_effect_res", 0.10)
        elif stat == StatType.EHR:
            base_val = getattr(ent, "base_effect_hit_rate", 0.0)
        elif stat == StatType.OUTGOING_HEALING:
            base_val = getattr(ent, "base_outgoing_healing", 0.0)
        elif stat == StatType.DMG_BOOST:
            base_val = getattr(ent, "base_dmg_boost", 0.0)
        elif stat == StatType.ELATION:
            base_val = getattr(ent, "base_elation", 0.0)
        elif stat == StatType.ELATION_EXTRA:
            base_val = 0.0
        return self.sim.status_mgr.calculate_stat(
            ent.name,
            base_val,
            stat,
            exclude_tags=exclude_tags
        )

    def has_status(self, target_id: str, key: str) -> bool:
        ent = self._get_entity(target_id)
        return self.sim.status_mgr.has_status(ent.name, key) if ent else False

    def statuses(
        self,
        target_id: str,
        *,
        category: Optional[str] = None,
        include_tags: Tuple[str, ...] = (),
        exclude_tags: Tuple[str, ...] = ()
    ) -> Tuple[StatusInstance, ...]:
        """获取指定实体身上满足条件的状态实例元组。"""
        ent = self._get_entity(target_id)
        if not ent:
            return ()
        return tuple(
            self.sim.status_mgr.get_statuses(
                ent.name,
                category=category,
                include_tags=include_tags,
                exclude_tags=exclude_tags
            )
        )

    def upsert_status(self, spec: BuffSpec) -> None:
        src = self._get_entity(spec.source_id)
        tgt = self._get_entity(spec.target_id)
        if not src or not tgt:
            return
        p_tgt_name = None
        if spec.parent_target_name:
            p_ent = self._get_entity(spec.parent_target_name)
            p_tgt_name = p_ent.name if p_ent else spec.parent_target_name

        status = StatusInstance(
            id=spec.key,
            name=spec.name,
            source=src,
            target=tgt,
            duration=spec.duration,
            timing=spec.timing,
            modifiers=list(spec.modifiers),
            stack_policy=spec.stack_policy,
            skip_current_clock=spec.skip_current_clock,
            category=getattr(spec, "category", "buff"),
            description=getattr(spec, "description", None),
            tags=list(getattr(spec, "tags", ())),
            stacks=getattr(spec, "stacks", 1),
            max_stacks=getattr(spec, "max_stacks", 1),
            parent_key=spec.parent_key,
            parent_target_name=p_tgt_name
        )
        self.sim.status_mgr.add_status(status)

    def remove_status(self, target_id: str, key: str) -> None:
        ent = self._get_entity(target_id)
        if ent:
            self.sim.status_mgr.remove_status(ent.name, key)

    def advance(self, source_id: str, target_id: str, ratio: float) -> None:
        tgt = self._get_entity(target_id)
        if tgt:
            if (
                source_id
                and source_id != target_id
                and not self.is_own_memosprite(source_id, target_id)
                and self.statuses(source_id, include_tags=(StatusTag.CANNOT_ADVANCE_OTHER_ALLIES,))
            ):
                return
            if ratio >= 1.0 and (self.sim.current_turn_entity == tgt or getattr(tgt, "extra_immediate_action", False)):
                tgt.extra_immediate_action = True
            self.sim.resolver.enqueue(AdvanceActionEffect(source_id, tgt, ratio))
            if not getattr(self.sim.resolver, "_resolving", False):
                self.sim.resolver.resolve_all()

    def delay(self, source_id: str, target_id: str, ratio: float) -> None:
        tgt = self._get_entity(target_id)
        if tgt:
            self.sim.resolver.enqueue(DelayActionEffect(source_id, tgt, ratio))
            if not getattr(self.sim.resolver, "_resolving", False):
                self.sim.resolver.resolve_all()

    def request_immediate_action(self, entity_id: str) -> None:
        """请求立即行动（统一按 100% 拉条机制处理）。"""
        self.advance(entity_id, entity_id, 1.0)

    def cancel_immediate_action(self, entity_id: str) -> None:
        """撤销某实体待服务的立即行动/拉条 (如对账驱动已直接补发该次施放)。"""
        fn = getattr(self.sim, "cancel_immediate_action", None)
        if fn is not None:
            fn(entity_id)

    def set_distance(self, entity_id: str, distance: float) -> None:
        ent = self._get_entity(entity_id)
        if ent:
            ent.distance_remaining = max(0.0, float(distance))
            if ent.distance_remaining <= 0.0:
                if hasattr(self.sim, "notify_entity_ready"):
                    try:
                        self.sim.notify_entity_ready(ent.name, allow_jump_natural=True)
                    except TypeError:
                        self.sim.notify_entity_ready(ent.name)
            else:
                rq = getattr(self.sim, "_ready_queue", None)
                if isinstance(rq, list) and ent.name in rq:
                    rq.remove(ent.name)
                nd = getattr(self.sim, "_natural_due_names", None)
                if isinstance(nd, set):
                    nd.discard(ent.name)

    def set_base_speed(self, entity_id: str, speed: float) -> None:
        ent = self._get_entity(entity_id)
        if ent:
            ent.base_speed = float(speed)

    def change_sp(self, source_id: str, amount: int, reason: str) -> None:
        self.sim.resolver.enqueue(ModifySPEffect(source_id, amount, reason))

    def set_sp_cap(self, new_cap: Optional[int]) -> None:
        if new_cap is not None and new_cap > 0:
            self.sim.sp.set_max_sp(new_cap)

    def gain_energy(self, entity_id: str, amount: float, cause: str = "", source_plugin: str = "") -> None:
        ent = self._get_entity(entity_id)
        if ent and getattr(ent, "uses_special_sp", False):
            return
        if ent and getattr(ent, "max_energy", 0.0) > 0:
            old_e = ent.energy
            ent.energy = min(ent.max_energy, ent.energy + amount)
            actual = ent.energy - old_e
            if amount > 0.0:
                overflow = (old_e + amount) - ent.max_energy
                if overflow > 1e-6:
                    on_ovf = getattr(self.sim, "_on_energy_overflow", None)
                    if callable(on_ovf):
                        on_ovf(ent.name, float(overflow), str(cause or ""))
            if (
                abs(amount) > 1e-9
                and getattr(self.sim, "_timeline_diag_energy", False)
                and callable(getattr(self.sim, "timeline_diag_cb", None))
            ):
                self.sim.timeline_diag_cb(
                    "EN",
                    f"{ent.name} {old_e:.2f} -> {ent.energy:.2f} (+{actual:.2f}, raw={amount:.2f}) cause={cause}",
                )
            if hasattr(self.sim, "tracer") and self.sim.tracer and actual > 0:
                src = source_plugin
                if not cause:
                    if abs(amount - 30.0) < 1e-4:
                        desc = "施放战技回能 (+30.0 点)"
                        src = src or f"{ent.name}战技"
                    elif abs(amount - 20.0) < 1e-4:
                        desc = "施放普攻回能 (+20.0 点)"
                        src = src or f"{ent.name}普攻"
                    elif abs(amount - 5.0) < 1e-4:
                        desc = "施放终结技固定回能 (+5.0 点)"
                        src = src or f"{ent.name}终结技"
                    else:
                        desc = f"获得能量 (+{actual:.1f} 点)"
                        src = src or f"{ent.name}机制"
                else:
                    desc = cause
                self.sim.tracer.record_energy_change(
                    entity=ent.name,
                    old_val=old_e,
                    new_val=ent.energy,
                    max_energy=ent.max_energy,
                    cause_desc=desc,
                    source_plugin=src
                )

    def gain_hit_energy(self, entity_id: str, base_amount: float = 5.0, cause: str = "") -> float:
        """受击回能标准接口：严格按角色【能量恢复效率 (ERR)】进行放大。"""
        ent = self._get_entity(entity_id)
        if not ent or getattr(ent, "uses_special_sp", False):
            return 0.0
        err = self.stat(entity_id, StatType.ERR) or getattr(ent, "base_err", 1.0) or 1.0
        actual = base_amount * err
        hit_cause = cause or f"受到攻击受击回能 (基础 {base_amount:.1f} × ERR {err*100:.1f}%)"
        self.gain_energy(entity_id, actual, cause=hit_cause, source_plugin="受击机制")
        return actual

    def heal(self, source_id: str, target_id: str, amount: float) -> None:
        if self.get_active_proxy(target_id):
            return
        tgt = self._get_entity(target_id)
        if tgt and hasattr(tgt, "current_hp"):
            cur_max = self.max_hp(target_id) or tgt.max_hp
            cap = tgt.effective_hp_cap(cur_max) if hasattr(tgt, "effective_hp_cap") else cur_max
            neg_hp = float(getattr(tgt, "_negative_hp", 0.0) or 0.0)
            if neg_hp > 0.0 and amount > 0.0:
                absorbed_neg = min(neg_hp, float(amount))
                new_neg = neg_hp - absorbed_neg
                tgt._negative_hp = 0.0 if new_neg <= 1e-6 else new_neg
                rem_heal = max(0.0, float(amount) - absorbed_neg)
            else:
                rem_heal = float(amount)
            tgt.current_hp = min(cap, tgt.current_hp + rem_heal)
            from simulator.effects import sync_hp_shared_subtargets
            sync_hp_shared_subtargets(self.sim, tgt)
            emit_sim_event(self.sim, HealAppliedEvent(
                av=getattr(self.sim, "current_av", 0.0),
                cycle=getattr(self.sim, "current_cycle", 0),
                source_name=source_id,
                target_name=tgt.name,
                amount=amount
            ))

    def add_shield(self, source_id: str, target_id: str, amount: float, duration: int = 3) -> None:
        tgt = self._get_entity(target_id)
        if tgt and hasattr(tgt, "shield"):
            tgt.shield = max(tgt.shield, amount)
            emit_sim_event(self.sim, ShieldAppliedEvent(
                av=getattr(self.sim, "current_av", 0.0),
                cycle=getattr(self.sim, "current_cycle", 0),
                source_name=source_id,
                target_name=tgt.name,
                amount=amount
            ))

    def dispel(self, target_id: str, is_debuff: bool = True) -> None:
        ent = self._get_entity(target_id)
        if not ent:
            return
        cat = "debuff" if is_debuff else "buff"
        statuses = [
            s for s in self.sim.status_mgr.get_statuses(ent.name, category=cat)
            if StatusTag.UNDISPELLABLE not in getattr(s, "tags", ())
        ]
        if statuses:
            self.sim.status_mgr.remove_status(ent.name, statuses[0].id)

    def max_energy(self, entity_id: str) -> float:
        ent = self._get_entity(entity_id)
        return ent.max_energy if ent else 120.0

    def current_hp(self, entity_id: str) -> float:
        proxy_id = self.get_active_proxy(entity_id)
        target = proxy_id if proxy_id else entity_id
        ent = self._get_entity(target)
        return getattr(ent, "current_hp", 0.0) if ent else 0.0

    def hp_ratio(self, entity_id: str) -> float:
        ent = self._get_entity(entity_id)
        cur_max = self.max_hp(entity_id)
        if ent and cur_max > 0:
            return ent.current_hp / cur_max
        return 1.0

    def schedule_follow_up(
        self,
        actor_id: str,
        callback: Callable[[], None],
        *,
        name: str = "FollowUpAttack",
        phase: Optional[FollowUpPhase] = None,
        skill_id: int = 0,
        publish_execute_event: bool = True,
    ) -> None:
        """将一个追加攻击意图投递至 ActionScheduler (遵循 FAST/NORMAL循环左移/SLOW/COUNTER 分组与严格 FIFO)。"""
        scheduler = getattr(self.sim, "scheduler", None)
        if scheduler is not None:
            scheduler.enqueue(
                actor_id=actor_id,
                callback=callback,
                name=name,
                category=ActionScheduleCategory.FOLLOW_UP,
                phase=phase,
                action_kind=ActionKind.FOLLOW_UP,
                skill_id=skill_id,
                publish_execute_event=publish_execute_event,
            )
        else:
            callback()

    def enqueue_follow_up(
        self,
        *,
        actor_id: str,
        name: str,
        skill_id: Optional[int] = None,
        callback: Callable[[], None],
    ) -> None:
        """Causal Follow-up submission contract: enqueues to ActionScheduler without immediate stack execution."""
        self.schedule_follow_up(
            actor_id=actor_id,
            callback=callback,
            name=name,
            skill_id=skill_id or 0,
            publish_execute_event=True,
        )

    def schedule_extra_action(
        self,
        actor_id: str,
        callback: Callable[[], None],
        *,
        name: str = "",
        category: ActionScheduleCategory = ActionScheduleCategory.AUTO_SKILL,
        action_kind: Optional[ActionKind] = None,
        skill_id: int = 0,
        publish_execute_event: bool = True,
        preempt_follow_up: bool = False,
    ) -> None:
        """将一个回合外自动触发动作 (如 AUTO_SKILL 千刃/互动陷阱 或 ELATION_SKILL 欢愉技) 投递至 ActionScheduler。"""
        scheduler = getattr(self.sim, "scheduler", None)
        if scheduler is not None:
            scheduler.enqueue(
                actor_id=actor_id,
                callback=callback,
                name=name,
                category=category,
                action_kind=action_kind,
                skill_id=skill_id,
                publish_execute_event=publish_execute_event,
                preempt_follow_up=preempt_follow_up,
            )
        else:
            callback()

    def schedule_extra_turn(
        self,
        actor_id: str,
        callback: Optional[Callable[[], None]] = None,
        *,
        name: str = "",
        category: ActionScheduleCategory = ActionScheduleCategory.RESERVED_EXTRA_TURN,
        action_kind: Optional[ActionKind] = None,
        target_ids: Optional[Tuple[str, ...]] = None,
        skill_id: int = 0,
        preempt_follow_up: bool = False,
        advance_policy: bool = True,
        publish_execute_event: Optional[bool] = None,
    ) -> None:
        """将一个追加回合 (`IMMEDIATE_EXTRA_TURN` / `RESERVED_EXTRA_TURN` / `VOYAGE_EXTRA_TURN`) 投递至 ActionScheduler。

        若未提供自定义 `callback`，则默认在弹出时调用 `sim.execute_extra_turn(...)`，
        执行一次不触发 `TurnBegin/TurnEnd`、不衰减 Buff、不结算 DoT 且不重置跑道的纯粹额外行动。
        """
        if callback is None:
            def _default_extra_turn_cb():
                if hasattr(self.sim, "execute_extra_turn"):
                    self.sim.execute_extra_turn(
                        actor_id,
                        action_override=action_kind,
                        target_ids=target_ids,
                        schedule_category=category,
                        advance_policy=advance_policy,
                    )
            resolved_cb = _default_extra_turn_cb
            resolved_pub = False if publish_execute_event is None else publish_execute_event
        else:
            resolved_cb = callback
            resolved_pub = True if publish_execute_event is None else publish_execute_event

        scheduler = getattr(self.sim, "scheduler", None)
        if scheduler is not None:
            scheduler.enqueue(
                actor_id=actor_id,
                callback=resolved_cb,
                name=name or "ExtraTurn",
                category=category,
                action_kind=action_kind,
                skill_id=skill_id,
                publish_execute_event=resolved_pub,
                preempt_follow_up=preempt_follow_up,
            )
        else:
            resolved_cb()

    def queue_ultimate(self, actor_id: str, target_ids: Optional[Tuple[str, ...]] = None) -> bool:
        """预约指定角色的终结技 (进入 ActionScheduler._reserved_queue)。"""
        if hasattr(self.sim, "request_ultimate"):
            return self.sim.request_ultimate(actor_id, target_ids=target_ids)
        return False

    def attack(
        self,
        source_id: str,
        target_id: str,
        *,
        element: str,
        atk_multiplier: float = 0.0,
        flat_damage: float = 0.0,
        toughness_damage: float,
        damage_tag: str = "direct",
        damage_type: Optional[DamageType] = None,
        ignore_weakness: bool = False,
        scaling_stat: str = "atk",
        force_crit: Optional[bool] = None,
        fixed_crit_dmg: Optional[float] = None,
        extra_dmg_boost: float = 0.0,
        extra_def_ignore: float = 0.0,
        extra_res_pen: float = 0.0,
        extra_vuln: float = 0.0,
        extra_crit_dmg: float = 0.0,
        extra_crit_rate: float = 0.0,
        fixed_crit_rate: Optional[float] = None,
        vm_hit_hooks_applied: bool = False,
        source_entity: Optional[Any] = None,
        is_elation_dmg: bool = False,
        elation_level_base: float = 0.0,
        elation_point_num: float = 0.0,
        extra_elation: float = 0.0,
        extra_elation_extra: float = 0.0,
        property_source_id: Optional[str] = None,
    ) -> None:
        resolved_damage_type = damage_type or DamageType.from_tag(damage_tag)
        tgt = self._get_entity(target_id)
        src = self._get_entity(source_id) or source_entity
        prop_src = self._get_entity(property_source_id) if property_source_id else None
        if not tgt or not src:
            return
        eff_multiplier = atk_multiplier
        eff_flat_damage = flat_damage
        base_res = 0.20
        if hasattr(tgt, "damage_res") and isinstance(tgt.damage_res, dict) and element in tgt.damage_res:
            base_res = tgt.damage_res[element]
        elif hasattr(tgt, "weaknesses") and element in tgt.weaknesses:
            base_res = 0.0
        req = DamageRequest(
            attacker=src,
            target=tgt,
            skill_multiplier=eff_multiplier,
            flat_damage=eff_flat_damage,
            target_level=int(getattr(tgt, "level", 90) or 90),
            target_base_res=base_res,
            target_is_broken=tgt.is_broken,
            force_crit=force_crit,
            fixed_crit_dmg=fixed_crit_dmg,
            extra_dmg_boost=extra_dmg_boost,
            extra_def_ignore=extra_def_ignore,
            extra_res_pen=extra_res_pen,
            extra_vuln=extra_vuln,
            extra_crit_dmg=extra_crit_dmg,
            extra_crit_rate=extra_crit_rate,
            fixed_crit_rate=fixed_crit_rate,
            scaling_stat=scaling_stat,
            is_true_damage=(resolved_damage_type == DamageType.TRUE),
            damage_type=resolved_damage_type,
            vm_hit_hooks_applied=vm_hit_hooks_applied,
            is_elation_dmg=is_elation_dmg,
            elation_level_base=elation_level_base,
            elation_point_num=elation_point_num,
            extra_elation=extra_elation,
            extra_elation_extra=extra_elation_extra,
            property_source=prop_src,
            element=element or "",
        )
        if resolved_damage_type == DamageType.FOLLOW_UP:
            scheduler = getattr(self.sim, "scheduler", None)
            active_intent = getattr(scheduler, "active_intent", None) if scheduler is not None else None
            # 若当前处于 ActionScheduler 调度的动作帧中且已由调度器发布过对应的 ActionExecuteEvent
            # (例如调度的 FOLLOW_UP 或伤害视为追击但动作归属 AUTO_SKILL 的千刃)，
            # 则不再重复或误发 ActionKind.FOLLOW_UP 的 ActionExecuteEvent。
            if active_intent is None or not active_intent.publish_execute_event:
                caller_frame = sys._getframe(1)
                if self._last_followup_frame is not caller_frame or getattr(self, "_last_followup_actor", None) != source_id:
                    self._last_followup_frame = caller_frame
                    self._last_followup_actor = source_id
                    emit_sim_event(self.sim, ActionExecuteEvent(
                        av=round(self.sim.current_av, 2),
                        cycle=self.sim.current_cycle,
                        actor_id=source_id,
                        actor_name=source_id,
                        action_type="FollowUpAttack",
                        description=f"【{source_id}】触发追加攻击",
                        action_kind=ActionKind.FOLLOW_UP
                    ))
        self.sim.resolver.enqueue(ApplyDamageEffect(
            request=req,
            toughness_reduction=toughness_damage,
            element=element,
            ignore_weakness=ignore_weakness,
            damage_tag=resolved_damage_type.value,
            damage_type=resolved_damage_type,
            action_id=getattr(self.sim, "current_action_id", 0)
        ))

    def max_hp(self, entity_id: str) -> float:
        ent = self._get_entity(entity_id)
        if ent:
            base_max_hp = getattr(ent, "base_max_hp", getattr(ent, "max_hp", 0.0))
            if hasattr(self.sim, "status_mgr") and base_max_hp > 0 and base_max_hp != float("inf"):
                white_hp = getattr(ent, "base_white_hp", 0.0) or base_max_hp
                return self.sim.status_mgr.calculate_stat(ent.name, base_max_hp, StatType.MAX_HP_PERCENT, white_base=white_hp)
            return base_max_hp
        return 0.0

    def adjust_current_hp(self, entity_id: str, delta: float) -> float:
        """非治疗/非伤害口径的生命调整（如生命上限增减时同步当前生命），返回实际调整量。"""
        ent = self._get_entity(entity_id)
        if not ent:
            return 0.0
        cur_max = self.max_hp(entity_id)
        prev_hp = getattr(ent, "current_hp", 0.0)
        new_hp = max(0.0, min(cur_max, prev_hp + delta))
        ent.current_hp = new_hp
        return new_hp - prev_hp

    def lose_hp(self, entity_id: str, amount: float, cause: str = "", *, absorb_by_shield: bool = False) -> None:
        proxy_id = self.get_active_proxy(entity_id)
        target = proxy_id if proxy_id else entity_id
        ent = self._get_entity(target)
        if ent:
            if getattr(ent, "current_hp", 0.0) <= 0:
                return
            if absorb_by_shield and getattr(ent, "shield", 0.0) > 0:
                absorbed = min(ent.shield, amount)
                ent.shield -= absorbed
                amount -= absorbed
            actual = min(ent.current_hp, amount)
            ent.current_hp = max(1.0, ent.current_hp - actual)
            if actual > 0:
                emit_sim_event(self.sim, HPLostEvent(
                    av=round(getattr(self.sim, "current_av", 0.0), 2),
                    cycle=getattr(self.sim, "current_cycle", 0),
                    entity_name=ent.name,
                    amount=actual,
                    hp_left=ent.current_hp,
                    cause=cause
                ))
                if hasattr(self.sim, "tracer") and self.sim.tracer:
                    self.sim.tracer.record_hp_lost(ent.name, actual, cause)

    def resolve_effects(self) -> None:
        """立即排空并结算当前挂起的效果队列（供多段独立子动作边界同步结算使用）。"""
        if hasattr(self.sim, "resolver") and not getattr(self.sim.resolver, "_resolving", False):
            self.sim.resolver.resolve_all()

    def publish_action(self, actor_id: str, name: str, kind: Any, skill_id: int = 0) -> None:
        """广播一次回合外额外行动的施放事实 (如忆灵受主人技能触发的立即行动)。

        core 只为回合行动与终结技抢断发布 ActionExecuteEvent; 由机制触发的额外行动
        经此接口补发同构事件, 供事件订阅者 (天赋联动/对账导出/追踪器) 统一消费。
        广播前先排空上一动作已入队的伤害/状态效果，防止前后两个动作窗口的伤害混窗。
        """
        if kind != ActionKind.TALENT:
            self.resolve_effects()
        emit_sim_event(self.sim, ActionExecuteEvent(
            av=round(getattr(self.sim, "current_av", 0.0), 2),
            cycle=getattr(self.sim, "current_cycle", 0),
            actor_id=actor_id,
            actor_name=actor_id,
            action_type=name,
            description=f"【{actor_id}】施放【{name}】",
            action_kind=kind,
            skill_config_id=skill_id
        ))

    def summon_spirit(
        self,
        owner_id: str,
        name: str,
        base_speed: float,
        max_hp: float,
        kit_class: Any = None,
        kit_args: Optional[dict] = None,
        *,
        is_memosprite: bool = True,
        is_countdown: bool = False,
        white_hp_ratio: float = 1.0
    ) -> Any:
        from .entity import Entity
        existing = self.sim.get_entity(name)
        if existing and existing in self.sim.entities:
            return existing

        # --- Phase 1: REGISTER ---
        self._spawn_token_seq += 1
        token = self._spawn_token_seq
        gen = self._spawn_generations.get(name, 0) + 1
        self._spawn_generations[name] = gen
        ctx = SpawnContext(
            token=token,
            entity_id=name,
            entity_generation=gen,
            phase=SpawnPhase.REGISTER,
            ready=False
        )
        self._spawn_barriers[name] = ctx

        owner = self._get_entity(owner_id)
        spirit = Entity(
            name=name,
            base_speed=base_speed,
            base_atk=0.0,
            base_def=owner.base_def if owner else 600.0,
            base_white_def=getattr(owner, "base_white_def", 0.0) if owner else 0.0,
            max_hp=max_hp,
            current_hp=max_hp,
            # 忆灵的百分比生命加成按主人白字生命结算 (官方样本实证: 长夜在
            # 【雨过天晴】下的 +2,072 = 80% x 长夜月白字 2,590)。不设此值时
            # 属性聚合会以忆灵的继承生命全额为白字回退, 百分比增益被成倍放大。
            base_white_hp=(getattr(owner, "base_white_hp", 0.0) * white_hp_ratio) if owner else 0.0,
            base_crit_rate=owner.base_crit_rate if owner else 0.05,
            base_crit_dmg=owner.base_crit_dmg if owner else 0.50,
            is_enemy=False,
            is_memosprite=is_memosprite,
            is_countdown=is_countdown,
            master_name=owner_id,
            policy="A"
        )
        if kit_class:
            spirit.kit = kit_class(name, self, **(kit_args or {}))
        self.sim.add_entity(spirit, trigger_battle_start=False)

        # --- Phase 2: BROADCAST ---
        ctx.phase = SpawnPhase.BROADCAST
        emit_sim_event(self.sim, SpiritSummonedEvent(
            av=round(getattr(self.sim, "current_av", 0.0), 2),
            cycle=getattr(self.sim, "current_cycle", 0),
            owner_name=owner_id,
            spirit_name=name
        ))
        for plugin in getattr(self.sim, "stage_plugins", []):
            plugin.on_entity_summoned(spirit, self.sim)

        # --- Phase 3: STABILIZE ---
        ctx.phase = SpawnPhase.STABILIZE
        if hasattr(self.sim, "resolver") and not getattr(self.sim.resolver, "_resolving", False):
            self.sim.resolver.resolve_all()
        if hasattr(self.sim, "status_mgr"):
            calc_hp = self.sim.status_mgr._calc_entity_max_hp(spirit)
            if 0 < calc_hp != float("inf") and spirit.current_hp > calc_hp:
                spirit.current_hp = calc_hp

        # --- Phase 4: ACTION_GATE ---
        ctx.phase = SpawnPhase.ACTION_GATE
        ctx.ready = True
        return spirit

    def despawn_spirit(self, name: str, reason: str = "") -> None:
        ent = self.sim.get_entity(name)
        if ent and ent in self.sim.entities:
            owner_name = getattr(ent, "master_name", "") or ""
            if name in self._spawn_barriers:
                self._spawn_barriers[name].cancelled = True
                del self._spawn_barriers[name]
            if hasattr(self.sim, "status_mgr"):
                self.sim.status_mgr.remove_all_for_target(name)
            self.sim.entities.remove(ent)
            if self.sim._current_turn_entity == ent:
                self.sim._current_turn_entity = None
            emit_sim_event(self.sim, SpiritDespawnEvent(
                av=round(getattr(self.sim, "current_av", 0.0), 2),
                cycle=getattr(self.sim, "current_cycle", 0),
                owner_name=owner_name,
                spirit_name=name,
                reason=reason
            ))
