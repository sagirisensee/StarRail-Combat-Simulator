"""星穹铁道回合外派生动作、追加攻击与五类追加回合统一调度器 (Extra Action, Follow-Up & Extra Turn Scheduler).

核心架构原则 (对齐 Asagi 实测视频 1~3 与 Veritas 官方日志)：
1. 四层派生队列 + 时间轴跑条的五级全局优先级架构：
   - Tier 0 `_immediate_queue` (`IMMEDIATE_EXTRA_TURN = 50`): 即时型追加回合 (如昔涟大招、乱破大招、风堇小伊卡)。
     始终优先于预约动作队列 (`_reserved_queue`)；当 `preempt_follow_up=True` (如昔涟首次大招全队激活) 时甚至抢占 `_followup_queue`，
     默认 `preempt_follow_up=False` (如乱破、风堇小伊卡) 则在 `_followup_queue` 排空后立即抢占 `_reserved_queue` 执行；
   - Tier 1 `_followup_queue` (`FOLLOW_UP = 100`): 真正追加攻击队列。
     同一动作波次内按四段位 (`FAST -> NORMAL循环左移 -> SLOW -> COUNTER`) 排序，跨波次严格 FIFO；
   - Tier 2 `_reserved_queue` (`ULTIMATE = 150`, `AUTO_SKILL = 200`, `ELATION_SKILL = 300`, `RESERVED_EXTRA_TURN = 350`):
     统一预约动作队列。将预约终结技、自动战技 (千刃/希儿残血追加/互动陷阱)、自动欢愉技 (阿哈时刻) 与预约型追加回合
     (希儿再现/珍珠/流萤E2/银狼E2) 统一收编至同一条严格 FIFO 队列：
     * 同一介入时点 (同波次) 同时入队时，按 `ULTIMATE -> AUTO_SKILL -> ELATION_SKILL -> RESERVED_EXTRA_TURN` 排序后追加至队尾；
     * 跨介入时点 (`before_hit` 攻击开始 -> `after_hit` 命中后 -> `on_kill` 击杀时) 严格按预约先后顺序 FIFO 执行，绝不跨波次超车；
     * 在连续行动锁定 (`continuous_action_hold=True`, 如 Archer 连续战技回合) 期间，仅检查 `_reserved_queue` 队首元素：
       若队首为 `ULTIMATE` 则允许弹出执行；若队首为非 `ULTIMATE` 动作 (如欢愉技或追加回合)，则队首被冻结阻塞 (`BLOCKED`)，
       排在其后的 `ULTIMATE` 亦被一并锁死，直至连续行动锁定解除后按原 FIFO 顺序依次释放！
   - Tier 3 `_voyage_queue` (`VOYAGE_EXTRA_TURN = 400`): 旅姬小型追加回合队列。
     优先级低于整个 `_reserved_queue` (会被大招与希儿再现等预约动作抢占)，但高于时间轴自然跑条回合。
"""
from collections import deque
from contextlib import contextmanager
from dataclasses import dataclass
from typing import Callable, Deque, Dict, List, Mapping, Optional, Sequence, TYPE_CHECKING

from .actions import (
    ActionKind,
    ActionScheduleCategory,
    FollowUpPhase,
    ScheduledActionIntent,
)
from .death_funnel import (
    has_deferred_insert_kill,
    has_pending_deathrattle_actions,
    in_deathrattle_limbo,
)
from .events import ActionExecuteEvent, PrimaryDamageCompleteEvent, ActionEndEvent, TurnBeginEvent
from .lifecycle import emit_sim_event
from .priority_table import (
    FOLLOW_UP_PRIORITY_BAND_START,
    MONSTER_INSERT_ABILITY_MAX_RANK,
    is_deathrattle_priority_key,
    is_elation_skill_priority_key,
    is_summon_priority_key,
    resolve_priority_rank as resolve_table_priority_rank,
)

if TYPE_CHECKING:
    from .core import TurnSimulator
    from .entity import Entity


MAX_SCHEDULED_ACTIONS_PER_DRAIN = 100

RESERVED_CATEGORY_ORDER = {
    ActionScheduleCategory.ULTIMATE: 1,
    ActionScheduleCategory.AUTO_SKILL: 2,
    ActionScheduleCategory.ELATION_SKILL: 3,
    ActionScheduleCategory.RESERVED_EXTRA_TURN: 4,
}

_EMPTY = "EMPTY"
_BLOCKED = "BLOCKED"


@dataclass(frozen=True)
class DrainResult:
    """单次调度排空结果：记录实际执行动作数与是否因连续行动锁定 (continuous_action_hold) 而挂起阻塞。"""
    executed_count: int
    blocked: bool = False


class ActionScheduler:
    """管理回合外派生动作 (即时追加回合 / 追加攻击 / 统一预约动作队列 / 旅姬追加回合) 的分波收集、排序与级联排空。"""

    def __init__(self, simulator: "TurnSimulator"):
        self.sim = simulator
        self._staging_intents: List[ScheduledActionIntent] = []
        self._immediate_queue: Deque[ScheduledActionIntent] = deque()
        self._followup_queue: Deque[ScheduledActionIntent] = deque()
        self._reserved_queue: Deque[ScheduledActionIntent] = deque()
        self._voyage_queue: Deque[ScheduledActionIntent] = deque()
        self._seq_counter: int = 0
        self._draining: bool = False
        self._action_frame_depth: int = 0
        self._hold_depth: int = 0
        self._priority_overrides: Dict[str, str] = {}
        self.active_intent: Optional[ScheduledActionIntent] = None
        self._drain_executed_count: int = 0
        self.last_drain_blocked: bool = False
        self.last_drain_result: DrainResult = DrainResult(0, False)

    def set_priority_overrides(self, mapping: Mapping[str, str]) -> None:
        """更新官方 `GlobalModifyInsertAbilityPriority` 动态重映射表并立即重排即时队列。"""
        self._priority_overrides = {str(k): str(v) for k, v in mapping.items()}
        if self._immediate_queue:
            reordered = sorted(
                self._immediate_queue,
                key=lambda i: (self.resolve_priority_rank(i), i.enqueue_seq),
            )
            self._immediate_queue = deque(reordered)

    def reset_priority_overrides(self) -> None:
        """恢复默认官方优先级映射并重排即时队列。"""
        self._priority_overrides.clear()
        if self._immediate_queue:
            reordered = sorted(
                self._immediate_queue,
                key=lambda i: (self.resolve_priority_rank(i), i.enqueue_seq),
            )
            self._immediate_queue = deque(reordered)

    def resolve_priority_rank(self, intent: ScheduledActionIntent) -> int:
        """解析动作意图在统一官方优先级全序轴上的数值（越小越先执行）。"""
        return resolve_table_priority_rank(
            intent.priority_key,
            self._priority_overrides,
            fallback_preempt=intent.preempt_follow_up,
            fallback_immediate_priority=intent.immediate_priority,
        )

    def has_pending_deathrattle_or_limbo(self) -> bool:
        """亡语栅栏检查：是否存在待执行亡语动作 (`MonsterDeathRattle*`/`MonsterForceKill`) 或处于亡语悬停态的实体。"""
        for ent in getattr(self.sim, "entities", ()):
            if in_deathrattle_limbo(ent):
                return True
            if has_pending_deathrattle_actions(ent):
                return True
        rt = getattr(self.sim, "vm_runtime", None)
        lc = getattr(rt, "lifecycle", None) if rt is not None else None
        if lc is not None and int(getattr(lc, "pending_deathrattle_together", 0) or 0) > 0:
            return True
        for q in (self._staging_intents, self._immediate_queue, self._followup_queue):
            for it in q:
                if (
                    is_deathrattle_priority_key(it.priority_key, self._priority_overrides)
                    and (it.allow_limbo or self._is_entity_alive(it.actor_id))
                ):
                    return True
        return False

    def has_pending_dead_insert_abort(self) -> bool:
        """检查是否存在已阵亡敌方尚未完成 on_dead_abort 中断结算的 TurnInsertAbility。"""
        for q in (self._staging_intents, self._immediate_queue, self._followup_queue):
            for it in q:
                if (
                    not it.allow_limbo
                    and it.on_dead_abort is not None
                    and not self._is_entity_alive(it.actor_id)
                ):
                    return True
        return False

    def has_pending_summon(self) -> bool:
        """检查当前是否存在待执行的补怪/召唤意图 (`MonsterSummon` / `DuringElationTime_MonsterSummon`)。"""
        for q in (self._staging_intents, self._immediate_queue):
            for it in q:
                if is_summon_priority_key(it.priority_key, self._priority_overrides):
                    return True
        return False

    def has_pending_elation_insert(self) -> bool:
        """检查当前是否存在待执行的欢愉技插队意图 (`UseElationSkill` / `DuringElationTime_UseElationSkill`)。"""
        for it in self._immediate_queue:
            if is_elation_skill_priority_key(it.priority_key, self._priority_overrides):
                return True
        return False

    @property
    def continuous_action_hold(self) -> bool:
        """当前是否处于连续行动锁定状态 (如 Archer 灵子回路连接连续施放战技期间)。"""
        return self._hold_depth > 0

    @continuous_action_hold.setter
    def continuous_action_hold(self, value: bool) -> None:
        self._hold_depth = 1 if value else 0

    def acquire_continuous_action_hold(self) -> None:
        """开启或加深连续行动锁定。"""
        self._hold_depth += 1

    def release_continuous_action_hold(self) -> None:
        """解除一层连续行动锁定。"""
        self._hold_depth = max(0, self._hold_depth - 1)

    @contextmanager
    def hold_continuous_action(self):
        """在上下文内保持连续行动锁定 (`continuous_action_hold=True`)。"""
        self.acquire_continuous_action_hold()
        try:
            yield
        finally:
            self.release_continuous_action_hold()

    @contextmanager
    def action_frame(self):
        """标记一个原子动作执行帧 (如自然回合主动作、追加回合动作或终结技)，帧内不发生半途插队。"""
        self._action_frame_depth += 1
        try:
            yield
        finally:
            self._action_frame_depth = max(0, self._action_frame_depth - 1)

    @contextmanager
    def drain_window(self, *, auto_ult: Optional[bool] = None):
        """在允许边界临时开放调度排空窗口，退出时严格恢复 `_action_frame_depth` 与 `auto_ult`。"""
        prev_depth = self._action_frame_depth
        has_prev_auto_ult = auto_ult is not None and hasattr(self.sim, "auto_ult")
        prev_auto_ult = getattr(self.sim, "auto_ult", None) if has_prev_auto_ult else None
        self._action_frame_depth = 0
        if has_prev_auto_ult:
            self.sim.auto_ult = bool(auto_ult)
        try:
            yield self
        finally:
            self._action_frame_depth = prev_depth
            if has_prev_auto_ult:
                self.sim.auto_ult = prev_auto_ult

    def drain_at_boundary(self, *, auto_ult: Optional[bool] = None) -> int:
        """在确认可开放边界时安全排空挂起动作（仅当存在待执行动作时开放窗口）。"""
        if not self.has_pending():
            return 0
        with self.drain_window(auto_ult=auto_ult):
            return self.drain()

    def can_auto_drain(self) -> bool:
        """当不处于原子动作帧内且未在 drain 循环中时，允许 EffectResolver.resolve_all() 自动触发排空。"""
        return self._action_frame_depth == 0 and not self._draining

    def has_pending(self) -> bool:
        return bool(
            self._staging_intents
            or self._immediate_queue
            or self._followup_queue
            or self._reserved_queue
            or self._voyage_queue
        )

    def has_pending_ahead_of_staging_ult(self) -> bool:
        """判断是否存在已提交追击/预约/旅姬队列动作或同波次中顺位不低于终结技的暂存意图。

        注：`_immediate_queue` (Tier 0) 始终严格先于 `_reserved_queue` (Tier 2) 执行，
        在 `_immediate_queue` 非空时允许就绪终结技入暂存波次不会抢占即时队列，
        反而能保证其在同一边界内按官方规则排在同波次 `RESERVED_EXTRA_TURN` 之前。
        """
        if (
            self._followup_queue
            or self._reserved_queue
            or self._voyage_queue
        ):
            return True
        return any(
            it.category not in (
                ActionScheduleCategory.RESERVED_EXTRA_TURN,
                ActionScheduleCategory.VOYAGE_EXTRA_TURN,
            )
            for it in self._staging_intents
        )

    def has_executable_pending(self) -> bool:
        """判断当前是否存在未被 continuous_action_hold 锁死的可执行派生动作。"""
        if self._staging_intents or self._immediate_queue or self._followup_queue:
            return True
        if self._reserved_queue:
            if not self.continuous_action_hold:
                return True
            return self._reserved_queue[0].category == ActionScheduleCategory.ULTIMATE
        if self._voyage_queue and not self.continuous_action_hold:
            return True
        return False

    def has_pending_ultimate(self, actor_id: str) -> bool:
        """检查指定角色是否已在暂存波次或预约队列中挂起了终结技。"""
        ent = self.sim.get_entity(actor_id)
        resolved = ent.name if ent is not None else actor_id
        for intent in self._staging_intents:
            if intent.category == ActionScheduleCategory.ULTIMATE and intent.actor_id == resolved:
                return True
        for intent in self._reserved_queue:
            if intent.category == ActionScheduleCategory.ULTIMATE and intent.actor_id == resolved:
                return True
        return False

    def count_pending_actions(self, actor_id: str, name: str) -> int:
        """统计指定实体当前已挂起但尚未执行的同名派生动作数量（用于 TurnInsertAbilityCondition PreCheck）。"""
        ent = self.sim.get_entity(actor_id)
        resolved = ent.name if ent is not None else actor_id
        cnt = 0
        for q in (
            self._staging_intents,
            self._immediate_queue,
            self._followup_queue,
            self._reserved_queue,
            self._voyage_queue,
        ):
            for intent in q:
                if intent.actor_id == resolved and intent.name == name:
                    cnt += 1
        return cnt

    def has_pending_non_limbo_insert(self, actor_id: str) -> bool:
        """检查指定实体是否仍持有待执行的非亡语悬停态 TurnInsertAbility（需待其 Abort 后再正式结算死亡）。"""
        ent = self.sim.get_entity(actor_id)
        resolved = ent.name if ent is not None else actor_id
        for q in (self._staging_intents, self._immediate_queue, self._followup_queue):
            for it in q:
                if it.actor_id == resolved and not it.allow_limbo and it.on_dead_abort is not None:
                    return True
        return False

    def abort_pending_actions(self, actor_ids: Optional[Sequence[str]], name: str) -> int:
        """从所有调度队列中取消指定实体的待执行同名派生动作（AbortInsertAbility）。"""
        if not name:
            return 0
        resolved_set: Optional[set[str]] = None
        if actor_ids is not None:
            resolved_set = set()
            for aid in actor_ids:
                ent = self.sim.get_entity(aid)
                resolved_set.add(ent.name if ent is not None else aid)
        removed = 0
        for q in (
            self._staging_intents,
            self._immediate_queue,
            self._followup_queue,
            self._reserved_queue,
            self._voyage_queue,
        ):
            kept = [
                it
                for it in q
                if not (it.name == name and (resolved_set is None or it.actor_id in resolved_set))
            ]
            removed += len(q) - len(kept)
            q.clear()
            q.extend(kept)
        if removed > 0:
            rt = getattr(self.sim, "vm_runtime", None)
            lc = getattr(rt, "lifecycle", None) if rt is not None else None
            if lc is not None and hasattr(lc, "finalize_deferred_insert_death"):
                for ent in list(getattr(self.sim, "entities", ())):
                    if has_deferred_insert_kill(ent) and not self.has_pending_non_limbo_insert(ent.name):
                        lc.finalize_deferred_insert_death(ent.name)
        return removed

    def _party_slot(self, actor_id: str) -> int:
        for idx, ent in enumerate(self.sim.entities):
            if ent.name == actor_id or str(getattr(ent, "avatar_id", "")) == str(actor_id):
                return idx
        return 999

    def resolve_entity_phase(self, entity: Optional["Entity"]) -> Optional[FollowUpPhase]:
        """解析某我方实体的追加攻击分组 (FollowUpPhase)。若该实体不具备追加攻击机制则返回 None。"""
        if entity is None or getattr(entity, "is_enemy", False) or getattr(entity, "is_countdown", False):
            return None
        explicit_ent_phase = getattr(entity, "follow_up_phase", None)
        if isinstance(explicit_ent_phase, FollowUpPhase):
            return explicit_ent_phase

        kit = getattr(entity, "kit", None)
        if kit is not None:
            explicit_kit_phase = getattr(kit, "follow_up_phase", None)
            if isinstance(explicit_kit_phase, FollowUpPhase):
                return explicit_kit_phase
            try:
                defn = kit.definition(ActionKind.FOLLOW_UP)
                if defn is not None:
                    return FollowUpPhase.NORMAL
            except Exception:
                pass
        return None

    def get_normal_group_candidates(self, current_wave_normal_actors: Optional[set] = None) -> List[str]:
        """按编队站位顺序获取全场属于常规追击组 (`FollowUpPhase.NORMAL`) 的存活我方实体名称列表。"""
        wave_actors = current_wave_normal_actors or set()
        candidates: List[str] = []
        for ent in self.sim.entities:
            if getattr(ent, "is_enemy", False) or getattr(ent, "is_countdown", False):
                continue
            if getattr(ent, "current_hp", 0.0) <= 0 and not getattr(ent, "is_infinite_hp", False):
                continue
            phase = self.resolve_entity_phase(ent)
            if phase == FollowUpPhase.NORMAL or (phase is None and ent.name in wave_actors):
                candidates.append(ent.name)
        return candidates

    def get_normal_group_shifted_order(self, current_wave_normal_actors: Optional[set] = None) -> List[str]:
        """计算常规追击组循环左移后的先后顺位 (`candidates[1:] + candidates[:1]`)。"""
        candidates = self.get_normal_group_candidates(current_wave_normal_actors)
        if len(candidates) <= 1:
            return candidates
        return candidates[1:] + candidates[:1]

    def enqueue(
        self,
        actor_id: str,
        callback: Callable[[], None],
        *,
        name: str = "",
        category: ActionScheduleCategory = ActionScheduleCategory.FOLLOW_UP,
        phase: Optional[FollowUpPhase] = None,
        action_kind: Optional[ActionKind] = None,
        skill_id: int = 0,
        publish_execute_event: bool = True,
        preempt_follow_up: bool = False,
        immediate_priority: int = 10,
        priority_key: Optional[str] = None,
        allow_limbo: bool = False,
        abort_on_wave_clear: bool = False,
        on_dead_abort: Optional[Callable[[], None]] = None,
        dynamic_values: Optional[Dict[int, float]] = None,
        custom_strings: Optional[Dict[str, str]] = None,
        skill_type: str = "",
    ) -> ScheduledActionIntent:
        """将一个派生动作意图挂入当前介入波次的暂存列表 (`_staging_intents`)。"""
        ent = self.sim.get_entity(actor_id)
        resolved_actor_id = ent.name if ent is not None else actor_id

        if phase is None:
            ent_phase = self.resolve_entity_phase(ent)
            resolved_phase = ent_phase if ent_phase is not None else FollowUpPhase.NORMAL
        else:
            resolved_phase = phase

        if action_kind is None:
            if category == ActionScheduleCategory.FOLLOW_UP:
                resolved_kind = ActionKind.FOLLOW_UP
            elif category == ActionScheduleCategory.ULTIMATE:
                resolved_kind = ActionKind.ULTIMATE
            elif category == ActionScheduleCategory.AUTO_SKILL:
                resolved_kind = ActionKind.SKILL
            elif category == ActionScheduleCategory.ELATION_SKILL:
                resolved_kind = ActionKind.ELATION_SKILL
            elif category in (
                ActionScheduleCategory.IMMEDIATE_EXTRA_TURN,
                ActionScheduleCategory.RESERVED_EXTRA_TURN,
                ActionScheduleCategory.VOYAGE_EXTRA_TURN,
            ):
                resolved_kind = ActionKind.SKILL
            else:
                resolved_kind = ActionKind.FOLLOW_UP
        else:
            resolved_kind = action_kind

        cur_turn_ent = getattr(self.sim, "_current_turn_entity", None)
        owner_turn_actor = cur_turn_ent.name if cur_turn_ent is not None else None
        owner_turn_id = getattr(self.sim, "_turn_id", None)

        self._seq_counter += 1
        intent = ScheduledActionIntent(
            actor_id=resolved_actor_id,
            callback=callback,
            name=name or (
                "FollowUpAttack"
                if resolved_kind == ActionKind.FOLLOW_UP
                else resolved_kind.name
            ),
            category=category,
            phase=resolved_phase,
            action_kind=resolved_kind,
            skill_id=skill_id,
            enqueue_seq=self._seq_counter,
            publish_execute_event=publish_execute_event,
            preempt_follow_up=preempt_follow_up,
            immediate_priority=immediate_priority,
            priority_key=priority_key,
            allow_limbo=allow_limbo,
            abort_on_wave_clear=abort_on_wave_clear,
            on_dead_abort=on_dead_abort,
            owner_turn_id=owner_turn_id,
            owner_turn_actor_id=owner_turn_actor,
            dynamic_values=dynamic_values,
            custom_strings=custom_strings,
            skill_type=skill_type,
        )
        self._staging_intents.append(intent)
        return intent

    def commit_reserved_wave(self) -> None:
        """将当前介入点 (如 `before_hit` / `after_hit` / `on_kill`) 暂存的非追击意图提交至各自队列尾部，
        同时保留 `FOLLOW_UP` 意图在 `_staging_intents` 中直至当前动作帧结束统一按追击波次排序。
        """
        if not self._staging_intents:
            return

        remaining_followups: List[ScheduledActionIntent] = []
        immediates: List[ScheduledActionIntent] = []
        reserved: List[ScheduledActionIntent] = []
        voyages: List[ScheduledActionIntent] = []

        for intent in self._staging_intents:
            if intent.category == ActionScheduleCategory.FOLLOW_UP:
                remaining_followups.append(intent)
            elif intent.category == ActionScheduleCategory.IMMEDIATE_EXTRA_TURN:
                immediates.append(intent)
            elif intent.category in RESERVED_CATEGORY_ORDER:
                reserved.append(intent)
            elif intent.category == ActionScheduleCategory.VOYAGE_EXTRA_TURN:
                voyages.append(intent)
            else:
                reserved.append(intent)

        self._staging_intents = remaining_followups

        if immediates:
            merged_immediates = list(self._immediate_queue) + immediates
            merged_immediates.sort(key=lambda i: (self.resolve_priority_rank(i), i.enqueue_seq))
            self._immediate_queue = deque(merged_immediates)

        if reserved:
            def _reserved_sort_key(intent: ScheduledActionIntent):
                cat_rank = RESERVED_CATEGORY_ORDER.get(intent.category, 99)
                if intent.category in (
                    ActionScheduleCategory.ULTIMATE,
                    ActionScheduleCategory.RESERVED_EXTRA_TURN,
                ):
                    # 终结技与预约型追加回合 (TurnInsertAction) 严格按预约先后顺序 (enqueue_seq) 排列
                    return (cat_rank, intent.enqueue_seq, 0)
                # 同介入波次同时被动触发的 AUTO_SKILL / ELATION_SKILL 按类别 -> 编队站位 -> 入队序号排列
                return (cat_rank, self._party_slot(intent.actor_id), intent.enqueue_seq)

            reserved.sort(key=_reserved_sort_key)
            self._reserved_queue.extend(reserved)

        if voyages:
            voyages.sort(key=lambda i: (self._party_slot(i.actor_id), i.enqueue_seq))
            self._voyage_queue.extend(voyages)

    def commit_staging_wave(self) -> None:
        """将当前动作边界内收集到的全部暂存意图按实机规则排序，并提交到各自优先级的执行队列尾部。"""
        if not self._staging_intents:
            return

        self.commit_reserved_wave()
        if not self._staging_intents:
            return

        followups = list(self._staging_intents)
        self._staging_intents.clear()

        if followups:
            def _fua_rank_name(actor_id: str) -> str:
                ent = self.sim.get_entity(actor_id)
                if (
                    ent is not None
                    and getattr(ent, "is_battle_event", False)
                    and getattr(ent, "master_name", None)
                ):
                    return str(ent.master_name)
                return actor_id

            normal_actors = {
                _fua_rank_name(i.actor_id) for i in followups if i.phase == FollowUpPhase.NORMAL
            }
            shifted_normal = self.get_normal_group_shifted_order(normal_actors)
            normal_rank = {name: idx for idx, name in enumerate(shifted_normal)}

            def _fua_sort_key(intent: ScheduledActionIntent):
                rname = _fua_rank_name(intent.actor_id)
                if intent.phase == FollowUpPhase.NORMAL:
                    pos_rank = normal_rank.get(rname, self._party_slot(rname) + 100)
                else:
                    pos_rank = self._party_slot(rname)
                return (intent.phase.value, pos_rank, intent.enqueue_seq)

            followups.sort(key=_fua_sort_key)
            self._followup_queue.extend(followups)

    def _is_entity_alive(self, actor_id: str) -> bool:
        ent = self.sim.get_entity(actor_id)
        if ent is None:
            return True
        return (
            getattr(ent, "current_hp", 1.0) > 0
            or getattr(ent, "is_infinite_hp", False)
            or in_deathrattle_limbo(ent)
        )

    def _discard_dead_heads(self) -> None:
        """清理各队列队首已阵亡实体的失效动作意图，防止阵亡角色造成死锁阻塞（保留带 on_dead_abort 的延后中断项）。"""
        for q in (self._immediate_queue, self._followup_queue, self._reserved_queue, self._voyage_queue):
            while q and not (
                q[0].allow_limbo
                or q[0].on_dead_abort is not None
                or self._is_entity_alive(q[0].actor_id)
            ):
                q.popleft()

    def _pop_immediate_with_deathrattle_fence(self, *, max_rank: Optional[int] = None) -> object:
        """从 `_immediate_queue` 按统一全序弹出动作，同时强制执行亡语栅栏（禁止 `MonsterSummon` 抢跑亡语/悬停态）。"""
        if not self._immediate_queue:
            return _EMPTY
        head = self._immediate_queue[0]
        head_rank = self.resolve_priority_rank(head)
        if max_rank is not None and head_rank >= max_rank:
            return _EMPTY
        if (
            is_summon_priority_key(head.priority_key, self._priority_overrides)
            and self.has_pending_deathrattle_or_limbo()
        ):
            for idx, it in enumerate(self._immediate_queue):
                if max_rank is not None and self.resolve_priority_rank(it) >= max_rank:
                    break
                if (
                    is_deathrattle_priority_key(it.priority_key, self._priority_overrides)
                    and (it.allow_limbo or self._is_entity_alive(it.actor_id))
                ):
                    del self._immediate_queue[idx]
                    return it
            return _BLOCKED
        if (
            is_summon_priority_key(head.priority_key, self._priority_overrides)
            and self.has_pending_dead_insert_abort()
        ):
            for idx, it in enumerate(self._immediate_queue):
                if max_rank is not None and self.resolve_priority_rank(it) >= max_rank:
                    break
                if not is_summon_priority_key(it.priority_key, self._priority_overrides):
                    del self._immediate_queue[idx]
                    return it
            return _EMPTY
        return self._immediate_queue.popleft()

    def _pop_next_intent(self) -> object:
        """按官方 PriorityConfig 全序表与四层队列语义弹出下一个待执行动作；阻塞返回 `_BLOCKED`，全空返回 `_EMPTY`。"""
        self._discard_dead_heads()

        # 1. 追击前置即时插队带 (rank < FOLLOW_UP_PRIORITY_BAND_START=95):
        #    包括 Highest / LevelPerform* / MonsterForceKill / MonsterChangePhase / StartElationTime /
        #    MonsterBattleCry / MonsterChangeState / DuringElationTime_* / EndElationTime / AvatarBuffSelf 等
        if self._immediate_queue:
            imm_head = self._immediate_queue[0]
            imm_key = self._priority_overrides.get(imm_head.priority_key, imm_head.priority_key)
            if imm_head.priority_key == "UseElationSkill" or imm_key == "DuringElationTime_UseElationSkill":
                director = getattr(self.sim, "_stage_director", None)
                diag_cb = getattr(self.sim, "timeline_diag_cb", None)
                if director is not None and hasattr(director, "is_next_wave_ready_for_transition"):
                    ready = director.is_next_wave_ready_for_transition()
                    if callable(diag_cb):
                        reason = None
                        if not ready and hasattr(director, "wave_transition_block_reason"):
                            reason = director.wave_transition_block_reason(
                                has_vm_infinite_summon=director._has_vm_infinite_summon(),
                                ignore_draining=True,
                            )
                        diag_cb(
                            "WFENCE",
                            f"head={imm_head.actor_id}:{imm_head.name} key={imm_key} ready={ready} reason={reason} qlen={len(self._immediate_queue)}",
                        )
                    if ready:
                        return _BLOCKED
        pre_res = self._pop_immediate_with_deathrattle_fence(max_rank=FOLLOW_UP_PRIORITY_BAND_START)
        if pre_res is not _EMPTY:
            return pre_res

        # 2. Tier 1 (_followup_queue): 真正追加攻击队列
        # 若场上已无任何存活可选敌方且存在怪物侧插队动作 (rank <= MONSTER_INSERT_ABILITY_MAX_RANK=247, 如 MonsterSummon),
        # 先结算亡语与补怪再执行我方追击，避免追击对空挥空 (如 Pure Fiction 团灭波次)
        if self._followup_queue:
            if (
                self._immediate_queue
                and self.resolve_priority_rank(self._immediate_queue[0]) <= MONSTER_INSERT_ABILITY_MAX_RANK
                and self._followup_queue[0].actor_id != "__LEVEL__"
            ):
                fu_ent = self.sim.get_entity(self._followup_queue[0].actor_id)
                if fu_ent is not None and not getattr(fu_ent, "is_enemy", False):
                    has_living_enemy = any(
                        getattr(e, "is_enemy", False)
                        and not getattr(e, "is_countdown", False)
                        and not getattr(e, "is_battle_event", False)
                        and not getattr(e, "is_unselectable", False)
                        and (getattr(e, "current_hp", 0.0) > 0 or getattr(e, "is_infinite_hp", False))
                        for e in getattr(self.sim, "entities", ())
                    )
                    if not has_living_enemy:
                        mon_res = self._pop_immediate_with_deathrattle_fence(
                            max_rank=MONSTER_INSERT_ABILITY_MAX_RANK + 1
                        )
                        if mon_res is not _EMPTY:
                            return mon_res
            return self._followup_queue.popleft()

        # 3. 追击后置即时插队带 (rank >= 95): MonsterBuffSelf / MonsterBuffOthers / MonsterDeathRattle* / MonsterSummon / AutoUseUltraSkill / Character_ChainSkill
        post_res = self._pop_immediate_with_deathrattle_fence()
        if post_res is not _EMPTY:
            return post_res

        # 4. Tier 2 (_reserved_queue) 与 Tier 3 (_voyage_queue):
        # 若当前波次已全灭且满足切波栅栏、正等待外层动作边界切换到下一波：
        # - 带 `abort_on_wave_clear=True` 的同波插动（如 TurnInsertAction / OnInsertAbort）须在切波前弹出并触发中止回调，不得跨波偷跑；
        # - 其余跨波预约行动/终结技（ULTIMATE / AUTO_SKILL / ELATION_SKILL / VOYAGE 等）暂停在此 (`_BLOCKED`)，
        #   等待外层动作边界切换到下一波后再在新波执行，避免在旧波空场上提前执行或被误中止。
        if self._reserved_queue or self._voyage_queue:
            director = getattr(self.sim, "_stage_director", None)
            if (
                director is not None
                and hasattr(director, "is_next_wave_ready_for_transition")
                and director.is_next_wave_ready_for_transition()
            ):
                for idx, it in enumerate(self._reserved_queue):
                    if it.abort_on_wave_clear:
                        if (
                            self.continuous_action_hold
                            and it.category != ActionScheduleCategory.ULTIMATE
                        ):
                            return _BLOCKED
                        del self._reserved_queue[idx]
                        return it
                return _BLOCKED

        # 统一预约动作队列 (ULTIMATE / AUTO_SKILL / ELATION_SKILL / RESERVED_EXTRA_TURN)
        if self._reserved_queue:
            head = self._reserved_queue[0]
            if (
                self.continuous_action_hold
                and head.category != ActionScheduleCategory.ULTIMATE
            ):
                return _BLOCKED
            return self._reserved_queue.popleft()

        # 5. Tier 3 (_voyage_queue): 旅姬小型追加回合 (连续行动锁定期间同样挂起等待)
        if self._voyage_queue:
            if self.continuous_action_hold:
                return _BLOCKED
            return self._voyage_queue.popleft()

        return _EMPTY

    def drain_with_status(self) -> DrainResult:
        """级联排空所有可执行派生动作，返回 `DrainResult(executed_count, blocked)`。"""
        if self._draining:
            return DrainResult(0, self.last_drain_blocked)

        self.commit_staging_wave()
        if not self.has_pending():
            self.last_drain_blocked = False
            self.last_drain_result = DrainResult(0, False)
            return self.last_drain_result

        self._draining = True
        self._drain_executed_count = 0
        executed_count = 0
        blocked = False
        try:
            while True:
                if self._staging_intents:
                    self.commit_staging_wave()

                popped = self._pop_next_intent()
                if popped is _EMPTY:
                    rt_end = getattr(self.sim, "vm_runtime", None)
                    lc_end = getattr(rt_end, "lifecycle", None) if rt_end is not None else None
                    finalized_any = False
                    if lc_end is not None and hasattr(lc_end, "finalize_deferred_insert_death"):
                        for ent_end in list(getattr(self.sim, "entities", ())):
                            if has_deferred_insert_kill(ent_end) and not self.has_pending_non_limbo_insert(ent_end.name):
                                lc_end.finalize_deferred_insert_death(ent_end.name)
                                finalized_any = True
                    if finalized_any:
                        self.sim.resolver.resolve_all()
                        self.commit_staging_wave()
                        if self.has_pending():
                            continue
                    blocked = False
                    break
                if popped is _BLOCKED:
                    blocked = True
                    break

                intent: ScheduledActionIntent = popped  # type: ignore[assignment]
                if not (intent.allow_limbo or self._is_entity_alive(intent.actor_id)):
                    if intent.on_dead_abort is not None:
                        intent.on_dead_abort()
                        self.sim.resolver.resolve_all()
                        self.commit_staging_wave()
                    continue
                if (
                    intent.action_kind == ActionKind.MEMOSPRITE_SKILL
                    and any(getattr(e, "is_enemy", False) for e in getattr(self.sim, "entities", ()))
                    and not any(
                        getattr(e, "is_enemy", False)
                        and (getattr(e, "current_hp", 0.0) > 0 or getattr(e, "is_infinite_hp", False))
                        for e in getattr(self.sim, "entities", ())
                    )
                ):
                    continue

                executed_count += 1
                self._drain_executed_count = executed_count
                if executed_count > MAX_SCHEDULED_ACTIONS_PER_DRAIN:
                    raise RuntimeError(
                        f"派生动作调度步数超过上限 ({MAX_SCHEDULED_ACTIONS_PER_DRAIN})，检测到潜在的无限递归追击/追加回合！"
                    )

                prev_intent = self.active_intent
                self.active_intent = intent
                try:
                    with self.action_frame():
                        if hasattr(self.sim, "_av_batch_seq"):
                            self.sim._av_batch_seq += 1
                        if intent.publish_execute_event:
                            if intent.category == ActionScheduleCategory.FOLLOW_UP:
                                desc = f"【{intent.actor_id}】触发追加攻击【{intent.name}】"
                            elif intent.category in (
                                ActionScheduleCategory.IMMEDIATE_EXTRA_TURN,
                                ActionScheduleCategory.RESERVED_EXTRA_TURN,
                                ActionScheduleCategory.VOYAGE_EXTRA_TURN,
                            ):
                                desc = f"【{intent.actor_id}】获得追加回合施放【{intent.name}】"
                            else:
                                desc = f"【{intent.actor_id}】自动施放【{intent.name}】"
                            if hasattr(self.sim, "_action_seq"):
                                self.sim._action_seq += 1
                                act_id = self.sim._action_seq
                            else:
                                act_id = 0
                            emit_sim_event(
                                self.sim,
                                ActionExecuteEvent(
                                    av=round(getattr(self.sim, "current_av", 0.0), 2),
                                    cycle=getattr(self.sim, "current_cycle", 0),
                                    actor_id=intent.actor_id,
                                    actor_name=intent.actor_id,
                                    action_type=intent.name,
                                    description=desc,
                                    action_kind=intent.action_kind,
                                    skill_config_id=intent.skill_id,
                                    action_id=act_id,
                                ),
                            )

                        intent.callback()
                        self.sim.resolver.resolve_all()
                        if intent.publish_execute_event:
                            act_id = getattr(self.sim, "_action_seq", 0)
                            emit_sim_event(
                                self.sim,
                                PrimaryDamageCompleteEvent(
                                    av=round(getattr(self.sim, "current_av", 0.0), 2),
                                    cycle=getattr(self.sim, "current_cycle", 0),
                                    actor_id=intent.actor_id,
                                    actor_name=intent.actor_id,
                                    action_type=intent.name,
                                    action_kind=intent.action_kind,
                                    skill_config_id=intent.skill_id,
                                    action_id=act_id,
                                ),
                            )
                            emit_sim_event(
                                self.sim,
                                ActionEndEvent(
                                    av=round(getattr(self.sim, "current_av", 0.0), 2),
                                    cycle=getattr(self.sim, "current_cycle", 0),
                                    actor_id=intent.actor_id,
                                    actor_name=intent.actor_id,
                                    action_type=intent.name,
                                    action_kind=intent.action_kind,
                                    skill_config_id=intent.skill_id,
                                    action_id=act_id,
                                ),
                            )
                finally:
                    self.active_intent = prev_intent

                hook = getattr(self.sim, "intervention_hook", None)
                on_drain_boundary = getattr(hook, "on_drain_boundary", None) if hook is not None else None
                if callable(on_drain_boundary):
                    on_drain_boundary()

                # 当前派生动作完整结算完毕后，将其诱发的新一波暂存动作立即排序入队，
                # 以便下一轮循环从最高优先级队列重新检查（实现跨级抢占与队列内 FIFO）
                self.commit_staging_wave()
                if getattr(self.sim, "auto_ult", False) and hasattr(self.sim, "enqueue_ready_ultimates"):
                    if (
                        intent.category == ActionScheduleCategory.ULTIMATE
                        or intent.action_kind == ActionKind.ULTIMATE
                    ):
                        drain_window = "after_ultimate"
                    elif (
                        intent.category == ActionScheduleCategory.FOLLOW_UP
                        or intent.action_kind == ActionKind.FOLLOW_UP
                    ):
                        drain_window = "after_followup"
                    else:
                        drain_window = "after_insert"
                    self.sim.enqueue_ready_ultimates(
                        window=drain_window,
                        window_actor=intent.actor_id,
                    )
                    self.commit_staging_wave()
        finally:
            self._draining = False
            self._drain_executed_count = 0

        self.last_drain_blocked = blocked
        self.last_drain_result = DrainResult(executed_count=executed_count, blocked=blocked)
        return self.last_drain_result

    def drain(self) -> int:
        """级联排空所有可执行派生动作，返回本次实际执行的动作数量。"""
        return self.drain_with_status().executed_count
