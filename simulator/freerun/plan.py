# coding: utf-8
"""声明式排轴 Plan Schema、规范化哈希键与 `PlanController`。

设计定位（M3 / M4 共享核心抽象）：
- 用「基础循环 + 稀疏按动次覆写 + 延大锚点 + 前缀锁」替代复杂脚本 DSL，
  既可直接人类手写排轴，又可直接作为 M4 自动搜轴与局部精炼的搜索空间；
- `canonical_key()` 提供确定性 JSON 序列化哈希键，供搜轴去重缓存与剪枝使用；
- `PlanController` 继承自 `PolicyController`，严格通过 `InterventionHook` 驱动
  `TurnSimulator`，零接触底层 VM 与任何角色硬编码。
"""
from __future__ import annotations

from dataclasses import dataclass, field, replace
import json
from typing import Any, Dict, List, Mapping, Optional, Sequence, Tuple, Union

from simulator.actions import ActionKind
from simulator.events import ActionExecuteEvent
from simulator.freerun.policy import (
    CharacterStrategy,
    DecisionContext,
    PolicyController,
    TeamPolicy,
    UltWindow,
    _norm_key,
    resolve_target,
)


ROTATION_PRESETS: Mapping[str, str] = {
    "skill": "E",
    "basic": "A",
    "skill-every-2": "EA",
    "skill-every-3": "EAA",
    "basic-every-2": "AE",
    "basic-every-3": "AEA",
}


def normalize_rotation(rotation: Optional[str]) -> Optional[str]:
    if rotation is None:
        return None
    raw = str(rotation).strip()
    if not raw:
        return None
    low = raw.lower()
    if low in ROTATION_PRESETS:
        return low
    return raw.upper()


def rotation_to_cycle(rotation: Optional[str], fallback: str = "EAA") -> str:
    if not rotation:
        return fallback
    low = str(rotation).strip().lower()
    if low in ROTATION_PRESETS:
        return ROTATION_PRESETS[low]
    return str(rotation).strip().upper() or fallback


def normalize_action_token(token: str) -> str:
    low = str(token or "").strip().lower()
    if low in ("e", "skill", "bpskill"):
        return "skill"
    if low in ("a", "basic", "normal"):
        return "basic"
    raise ValueError(f"不支持的动作标记: {token!r}（仅允许 skill/E 或 basic/A）")


@dataclass(frozen=True)
class UltAnchor:
    """单次终结技的延大 / 锚点释放规则。

    语义：
    - `hold_never=True`: 本次（及之后未解锁的）终结技保留不开；
    - `window`: 目标插大窗口（对应 `UltWindow` 值，如 `turn_begin` / `after_action` /
      `after_ultimate` / `after_followup` / `pre_turn_end` / `turn_end` / `wave_start` / `battle_start`）；
    - `actor`: 锚定对象（角色名 / 敌方名 / `"self"` / `"boss"` / `None` 表示不限）；
    - `action`: 锚定对象达到的第 N 次行动或第 N 次终结技（1-based；`None` 表示不限次数）；
    - `wave`: 限定波次（1-based；`None` 表示不限）。
    """

    window: str = UltWindow.AFTER_ACTION.value
    actor: Optional[str] = None
    action: Optional[int] = None
    wave: Optional[int] = None
    hold_never: bool = False

    def to_canonical_dict(self) -> Dict[str, Any]:
        if self.hold_never:
            return {"hold_never": True}
        out: Dict[str, Any] = {"window": str(self.window)}
        if self.actor is not None:
            out["actor"] = str(self.actor)
        if self.action is not None:
            out["action"] = int(self.action)
        if self.wave is not None:
            out["wave"] = int(self.wave)
        return out

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> "UltAnchor":
        return cls(
            window=str(data.get("window", UltWindow.AFTER_ACTION.value)),
            actor=str(data["actor"]) if data.get("actor") is not None else None,
            action=int(data["action"]) if data.get("action") is not None else None,
            wave=int(data["wave"]) if data.get("wave") is not None else None,
            hold_never=bool(data.get("hold_never", False)),
        )


@dataclass(frozen=True)
class MemberPlan:
    """单个角色的声明式排轴方案（基础循环 + 稀疏覆写 + 延大锚点）。"""

    member: str
    rotation: Optional[str] = None
    actions: Mapping[int, str] = field(default_factory=dict)
    targets: Mapping[int, str] = field(default_factory=dict)
    default_target: Optional[str] = None
    ult_targets: Mapping[int, str] = field(default_factory=dict)
    ult_delays: Mapping[int, UltAnchor] = field(default_factory=dict)
    auto_ult: bool = True

    def __post_init__(self) -> None:
        object.__setattr__(self, "member", str(self.member))
        object.__setattr__(self, "rotation", normalize_rotation(self.rotation))
        norm_actions = {
            int(k): normalize_action_token(v)
            for k, v in sorted((self.actions or {}).items(), key=lambda kv: int(kv[0]))
            if v is not None
        }
        norm_targets = {
            int(k): str(v)
            for k, v in sorted((self.targets or {}).items(), key=lambda kv: int(kv[0]))
            if v is not None
        }
        norm_ult_targets = {
            int(k): str(v)
            for k, v in sorted((self.ult_targets or {}).items(), key=lambda kv: int(kv[0]))
            if v is not None
        }
        norm_delays: Dict[int, UltAnchor] = {}
        for k, v in sorted((self.ult_delays or {}).items(), key=lambda kv: int(kv[0])):
            if v is None:
                continue
            norm_delays[int(k)] = v if isinstance(v, UltAnchor) else UltAnchor.from_dict(v)
        object.__setattr__(self, "actions", norm_actions)
        object.__setattr__(self, "targets", norm_targets)
        object.__setattr__(self, "ult_targets", norm_ult_targets)
        object.__setattr__(self, "ult_delays", norm_delays)

    def override_count(self) -> int:
        return (
            (1 if self.rotation is not None else 0)
            + (1 if self.default_target is not None else 0)
            + (0 if self.auto_ult else 1)
            + len(self.actions)
            + len(self.targets)
            + len(self.ult_targets)
            + len(self.ult_delays)
        )

    def to_canonical_dict(self) -> Dict[str, Any]:
        out: Dict[str, Any] = {"member": self.member}
        if self.rotation is not None:
            out["rotation"] = self.rotation
        if self.actions:
            out["actions"] = {str(k): v for k, v in sorted(self.actions.items())}
        if self.targets:
            out["targets"] = {str(k): v for k, v in sorted(self.targets.items())}
        if self.default_target is not None:
            out["default_target"] = self.default_target
        if self.ult_targets:
            out["ult_targets"] = {str(k): v for k, v in sorted(self.ult_targets.items())}
        if self.ult_delays:
            out["ult_delays"] = {str(k): v.to_canonical_dict() for k, v in sorted(self.ult_delays.items())}
        if not self.auto_ult:
            out["auto_ult"] = False
        return out

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> "MemberPlan":
        return cls(
            member=str(data["member"]),
            rotation=data.get("rotation"),
            actions={int(k): str(v) for k, v in (data.get("actions") or {}).items()},
            targets={int(k): str(v) for k, v in (data.get("targets") or {}).items()},
            default_target=data.get("default_target"),
            ult_targets={int(k): str(v) for k, v in (data.get("ult_targets") or {}).items()},
            ult_delays={
                int(k): UltAnchor.from_dict(v)
                for k, v in (data.get("ult_delays") or {}).items()
                if v is not None
            },
            auto_ult=bool(data.get("auto_ult", True)),
        )


@dataclass(frozen=True)
class PlanLock:
    """前缀锁：锁死各成员前 N 次回合行动与前 M 次终结技，搜轴/精炼仅变异锁之后的后缀。"""

    actions: Mapping[str, int] = field(default_factory=dict)
    ults: Mapping[str, int] = field(default_factory=dict)

    def __post_init__(self) -> None:
        object.__setattr__(
            self,
            "actions",
            {str(k): max(0, int(v)) for k, v in sorted((self.actions or {}).items()) if int(v) > 0},
        )
        object.__setattr__(
            self,
            "ults",
            {str(k): max(0, int(v)) for k, v in sorted((self.ults or {}).items()) if int(v) > 0},
        )

    def locked_actions(self, member: str) -> int:
        if member in self.actions:
            return self.actions[member]
        nm = _norm_key(member)
        for k, v in self.actions.items():
            if _norm_key(k) == nm:
                return v
        return 0

    def locked_ults(self, member: str) -> int:
        if member in self.ults:
            return self.ults[member]
        nm = _norm_key(member)
        for k, v in self.ults.items():
            if _norm_key(k) == nm:
                return v
        return 0

    def is_action_locked(self, member: str, action_index: int) -> bool:
        return int(action_index) <= self.locked_actions(member)

    def is_ult_locked(self, member: str, ult_index: int) -> bool:
        return int(ult_index) <= self.locked_ults(member)

    def to_canonical_dict(self) -> Dict[str, Any]:
        out: Dict[str, Any] = {}
        if self.actions:
            out["actions"] = dict(sorted(self.actions.items()))
        if self.ults:
            out["ults"] = dict(sorted(self.ults.items()))
        return out

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> "PlanLock":
        return cls(
            actions={str(k): int(v) for k, v in (data.get("actions") or {}).items()},
            ults={str(k): int(v) for k, v in (data.get("ults") or {}).items()},
        )


@dataclass(frozen=True)
class RotationPlan:
    """整支队伍的声明式排轴方案，作为 M3 排轴与 M4 自动搜轴的统一数据契约。"""

    members: Tuple[MemberPlan, ...] = ()
    aim: str = "boss"
    ult_order: Optional[Tuple[str, ...]] = None
    lock: Optional[PlanLock] = None

    def __post_init__(self) -> None:
        m_list = tuple(
            m if isinstance(m, MemberPlan) else MemberPlan.from_dict(m)
            for m in (self.members or ())
        )
        object.__setattr__(self, "members", m_list)
        object.__setattr__(self, "aim", str(self.aim or "boss").strip().lower())
        if self.ult_order is not None:
            object.__setattr__(self, "ult_order", tuple(str(x) for x in self.ult_order))

    def get_member(self, name: str) -> Optional[MemberPlan]:
        for m in self.members:
            if m.member == name:
                return m
        nm = _norm_key(name)
        for m in self.members:
            if _norm_key(m.member) == nm:
                return m
        return None

    def with_member(self, idx: int, new_member: MemberPlan) -> "RotationPlan":
        lst = list(self.members)
        lst[idx] = new_member
        return replace(self, members=tuple(lst))

    def override_count(self) -> int:
        cnt = sum(m.override_count() for m in self.members)
        if self.aim != "boss":
            cnt += 1
        if self.ult_order is not None:
            cnt += 1
        return cnt

    def to_canonical_dict(self) -> Dict[str, Any]:
        out: Dict[str, Any] = {
            "aim": self.aim,
            "members": [m.to_canonical_dict() for m in self.members],
        }
        if self.ult_order is not None:
            out["ult_order"] = list(self.ult_order)
        if self.lock is not None:
            ld = self.lock.to_canonical_dict()
            if ld:
                out["lock"] = ld
        return out

    def canonical_key(self) -> str:
        """确定性规范化 JSON 哈希键，用于搜轴去重缓存。"""
        return json.dumps(self.to_canonical_dict(), ensure_ascii=False, sort_keys=True, separators=(",", ":"))

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> "RotationPlan":
        return cls(
            members=tuple(MemberPlan.from_dict(m) for m in (data.get("members") or ())),
            aim=str(data.get("aim", "boss")),
            ult_order=tuple(data["ult_order"]) if data.get("ult_order") is not None else None,
            lock=PlanLock.from_dict(data["lock"]) if data.get("lock") else None,
        )

    @classmethod
    def default_for_members(
        cls,
        member_names: Sequence[str],
        *,
        rotations: Optional[Mapping[str, str]] = None,
        aim: str = "boss",
    ) -> "RotationPlan":
        rots = rotations or {}
        return cls(
            members=tuple(MemberPlan(member=str(n), rotation=rots.get(str(n))) for n in member_names),
            aim=aim,
        )


def _aim_to_target_spec(aim: str) -> str:
    low = str(aim or "boss").strip().lower()
    if low == "adds":
        return "lowest_hp"
    return low or "boss"


class PlanController(PolicyController):
    """直接执行声明式 `RotationPlan` 的策略控制器（供 M3 排轴与 M4 搜轴共享）。"""

    def __init__(
        self,
        plan: RotationPlan,
        *,
        base_policy: Optional[TeamPolicy] = None,
    ) -> None:
        super().__init__(base_policy or TeamPolicy())
        self.plan = plan
        self._ult_cast_counts: Dict[str, int] = {}
        self._member_plan_cache: Dict[str, Optional[MemberPlan]] = {}
        self._bound_event_bus_id: Optional[int] = None

    def bind(self, sim: Any) -> "PlanController":
        super().bind(sim)
        self._ult_cast_counts.clear()
        self._member_plan_cache.clear()
        bus = getattr(sim, "event_bus", None)
        if bus is not None and id(bus) != self._bound_event_bus_id:

            def _on_action_execute(ev: ActionExecuteEvent) -> None:
                is_ult = getattr(ev, "action_kind", None) == ActionKind.ULTIMATE or str(
                    getattr(ev, "action_type", "")
                ).startswith("Ultimate")
                if not is_ult:
                    return
                ent = sim.get_entity(ev.actor_name) if hasattr(sim, "get_entity") else None
                if ent is not None and getattr(ent, "is_enemy", False):
                    return
                self._ult_cast_counts[ev.actor_name] = self._ult_cast_counts.get(ev.actor_name, 0) + 1

            bus.subscribe(ActionExecuteEvent, _on_action_execute)
            self._bound_event_bus_id = id(bus)
        return self

    def _plan_for(self, actor_name: str) -> Optional[MemberPlan]:
        if actor_name not in self._member_plan_cache:
            self._member_plan_cache[actor_name] = self.plan.get_member(actor_name)
        return self._member_plan_cache[actor_name]

    def _matches_ult_anchor(self, anchor: UltAnchor, ctx: DecisionContext) -> bool:
        if anchor.hold_never:
            return False
        if anchor.wave is not None and ctx.wave < int(anchor.wave):
            return False
        if anchor.window and str(ctx.window).lower() != str(anchor.window).lower():
            return False
        if anchor.actor is not None:
            resolved = ctx.resolve_owner(anchor.actor)
            if not resolved:
                return False
            actual = (
                ctx.trigger_actor_name
                if ctx.window in (
                    UltWindow.AFTER_ULTIMATE.value,
                    UltWindow.AFTER_FOLLOWUP.value,
                    UltWindow.AFTER_INSERT.value,
                )
                else (ctx.turn_actor_name or ctx.trigger_actor_name)
            )
            if not actual or (actual != resolved and _norm_key(actual) != _norm_key(resolved)):
                return False
            if anchor.action is not None:
                if ctx.window == UltWindow.AFTER_ULTIMATE.value:
                    seen = self._ult_cast_counts.get(resolved, 0)
                elif ctx.window == UltWindow.TURN_BEGIN.value:
                    # on_turn_begin 早于 decide_turn_action，此时即将开始的回合尚未计入 _turn_counts
                    seen = self._turn_counts.get(resolved, 0) + 1
                else:
                    seen = self._turn_counts.get(resolved, 0)
                if seen < int(anchor.action):
                    return False
        elif anchor.action is not None:
            turn_seen = ctx.turn_count + 1 if ctx.window == UltWindow.TURN_BEGIN.value else ctx.turn_count
            if turn_seen < int(anchor.action):
                return False
        return True

    def decide_turn_action(
        self,
        actor: Any,
        *,
        is_natural_turn: bool = True,
    ) -> Optional[Tuple[Optional[ActionKind], Optional[Tuple[str, ...]]]]:
        if actor is None or getattr(actor, "is_enemy", False) or getattr(actor, "is_countdown", False):
            return None

        mplan = self._plan_for(actor.name)
        if mplan is None:
            dec = super().decide_turn_action(actor, is_natural_turn=is_natural_turn)
            if dec is not None and dec[1] is None and self.plan.aim != "boss":
                bridge = self._ensure_bridge()
                ctx = DecisionContext(
                    sim=self.sim,
                    bridge=bridge,
                    actor=actor,
                    turn_count=self._turn_counts.get(actor.name, 0),
                    global_step=self.global_step,
                    is_natural_turn=is_natural_turn,
                    window="turn_action",
                    turn_actor_name=actor.name,
                )
                for_ally = self._is_ally_target_skill(actor, dec[0] or ActionKind.BASIC)
                if for_ally is False:
                    t = resolve_target(_aim_to_target_spec(self.plan.aim), ctx, for_ally=False)
                    return dec[0], ((t,) if t else None)
            return dec

        bridge = self._ensure_bridge()
        self.global_step += 1
        t_cnt = self._turn_counts.get(actor.name, 0) + 1
        self._turn_counts[actor.name] = t_cnt

        ctx = DecisionContext(
            sim=self.sim,
            bridge=bridge,
            actor=actor,
            turn_count=t_cnt,
            global_step=self.global_step,
            is_natural_turn=is_natural_turn,
            window="turn_action",
            turn_actor_name=actor.name,
            trigger_actor_name=actor.name,
        )
        strat = self.team_policy.get_strategy(actor, slot_idx=self._slot_map.get(actor.name))

        # 1. 优先稀疏按动次覆写 -> 2. 基础循环 rotation -> 3. fallback_cycle
        # 直接按 1-based 动次取模，避免覆写单动导致后续循环游标漂移
        override_tok = mplan.actions.get(t_cnt)
        if override_tok is not None:
            want_skill = override_tok == "skill"
        else:
            cycle = rotation_to_cycle(mplan.rotation, fallback=strat.fallback_cycle or "EAA")
            ch = cycle[(t_cnt - 1) % len(cycle)]
            want_skill = (ch != "A") if getattr(actor, "is_memosprite", False) else (ch == "E")

        if getattr(actor, "is_memosprite", False):
            kit = getattr(actor, "kit", None)
            has_s2 = bool(kit is not None and hasattr(kit, "_has_servant_skill02") and kit._has_servant_skill02())
            chosen_kind = ActionKind.SKILL if (want_skill and has_s2) else ActionKind.BASIC
        else:
            chosen_kind = ActionKind.SKILL if want_skill else ActionKind.BASIC

        explicit_tgt: Optional[Any] = mplan.targets.get(t_cnt)
        if explicit_tgt is None:
            for_ally = self._is_ally_target_skill(actor, chosen_kind)
            if for_ally is True and mplan.default_target is not None:
                explicit_tgt = mplan.default_target
            elif for_ally is False:
                explicit_tgt = mplan.default_target if mplan.default_target is not None else _aim_to_target_spec(self.plan.aim)

        tgts = self._resolve_for_action(actor, chosen_kind, strat, ctx, explicit_tgt)
        return chosen_kind, tgts

    def decide_ultimates(
        self,
        ready_entities: Sequence[Any],
    ) -> Optional[Sequence[Tuple[str, Optional[Tuple[str, ...]]]]]:
        if not ready_entities or not getattr(self.sim, "auto_ult", True):
            return []

        bridge = self._ensure_bridge()
        window_val = str(getattr(self.sim, "_ult_window", UltWindow.AFTER_ACTION.value) or UltWindow.AFTER_ACTION.value)
        cur_turn_ent = getattr(self.sim, "current_turn_entity", None)
        raw_window_actor = str(getattr(self.sim, "_ult_window_actor", None) or "")
        turn_actor = str(getattr(cur_turn_ent, "name", "") or raw_window_actor)
        trigger_actor = raw_window_actor or turn_actor

        order_rank: Dict[str, int] = {}
        if self.plan.ult_order:
            for i, name in enumerate(self.plan.ult_order):
                order_rank[_norm_key(name)] = i

        sched = getattr(self.sim, "scheduler", None)
        selected: List[Tuple[int, int, str, Optional[Tuple[str, ...]]]] = []
        for idx, ent in enumerate(ready_entities):
            if sched is not None and sched.has_pending_ultimate(ent.name):
                continue
            mplan = self._plan_for(ent.name)
            strat = self.team_policy.get_strategy(ent, slot_idx=self._slot_map.get(ent.name))
            next_ult_idx = self._ult_cast_counts.get(ent.name, 0) + 1
            ctx = DecisionContext(
                sim=self.sim,
                bridge=bridge,
                actor=ent,
                turn_count=self._turn_counts.get(ent.name, 0),
                global_step=self.global_step,
                is_natural_turn=False,
                window=window_val,
                turn_actor_name=turn_actor,
                trigger_actor_name=trigger_actor,
            )

            if mplan is not None:
                if not mplan.auto_ult:
                    continue
                anchor = mplan.ult_delays.get(next_ult_idx)
                if anchor is not None and not self._matches_ult_anchor(anchor, ctx):
                    continue
                explicit_tgt: Optional[Any] = mplan.ult_targets.get(next_ult_idx)
                if explicit_tgt is None:
                    for_ally = self._is_ally_target_skill(ent, ActionKind.ULTIMATE)
                    if for_ally is True and mplan.default_target is not None:
                        explicit_tgt = mplan.default_target
                    elif for_ally is False:
                        explicit_tgt = _aim_to_target_spec(self.plan.aim)
                tgt = self._resolve_for_action(ent, ActionKind.ULTIMATE, strat, ctx, explicit_tgt)
            else:
                if not strat.auto_ult:
                    continue
                for_ally = self._is_ally_target_skill(ent, ActionKind.ULTIMATE)
                explicit_tgt = _aim_to_target_spec(self.plan.aim) if for_ally is False else None
                tgt = self._resolve_for_action(ent, ActionKind.ULTIMATE, strat, ctx, explicit_tgt)

            rank = order_rank.get(_norm_key(ent.name), 1000 + idx)
            selected.append((rank, idx, ent.name, tgt))

        selected.sort(key=lambda item: (item[0], item[1]))
        return [(name, tgt) for _, _, name, tgt in selected]
