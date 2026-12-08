# coding: utf-8
"""Free-Run 条件策略、排轴 DSL 与 `PolicyController`（纯 StateBridge 只读决策）。

特性：
1. `DecisionContext` 严格经 `StateBridge` 读取 Buff/层数/剩余回合、资源、忆灵与阶段状态，
   绝不私有探入角色 Kit 内部字段；
2. 同时支持：
   - **手工确定性排轴**（`scripted_turns` 支持 `"E@boss"` / `"A@lowest_hp"` / `"E@ally:长夜月"` 等简写）；
   - **规则条件策略**（`turn_rules` + `fallback_cycle` + `ult_rules`），配装/速度变化后自适应；
3. 支持直接读取 Python DSL 或 JSON/字典配置（`TeamPolicy.from_dict` / `CharacterStrategy.from_spec`）。
"""
from __future__ import annotations

from dataclasses import dataclass, field
from enum import Enum
from typing import Any, Callable, Dict, List, Mapping, Optional, Sequence, Tuple, Union

from simulator.actions import ActionKind, TargetMode
from simulator.lifecycle import InterventionHook
from simulator.vm.state_bridge import ModifierSnapshot, StateBridge


def _norm_key(text: str) -> str:
    return (
        str(text or "")
        .replace("•", "")
        .replace("·", "")
        .replace(".", "")
        .replace(" ", "")
        .lower()
    )


def _is_alive(ent: Any) -> bool:
    return bool(
        ent is not None
        and (float(getattr(ent, "current_hp", 0.0)) > 0.0 or bool(getattr(ent, "is_infinite_hp", False)))
    )


def _living_enemies(sim: Any) -> List[Any]:
    return [
        e
        for e in getattr(sim, "entities", ())
        if getattr(e, "is_enemy", False)
        and not getattr(e, "is_countdown", False)
        and not getattr(e, "is_unselectable", False)
        and _is_alive(e)
    ]


def _living_allies(sim: Any, *, include_memosprites: bool = True) -> List[Any]:
    return [
        e
        for e in getattr(sim, "entities", ())
        if not getattr(e, "is_enemy", False)
        and not getattr(e, "is_countdown", False)
        and not getattr(e, "is_battle_event", False)
        and _is_alive(e)
        and (include_memosprites or not getattr(e, "is_memosprite", False))
    ]


class UltWindow(str, Enum):
    """终结技可插队窗口类型（覆盖开战、切波、回合初、动作后、终结技/追击/派生插入后、多动间隙、回合末前/后）。"""

    BATTLE_START = "battle_start"
    WAVE_START = "wave_start"
    TURN_BEGIN = "turn_begin"
    AFTER_ACTION = "after_action"
    AFTER_ULTIMATE = "after_ultimate"
    AFTER_FOLLOWUP = "after_followup"
    AFTER_INSERT = "after_insert"
    SUB_ACTION_END = "sub_action_end"
    PRE_TURN_END = "pre_turn_end"
    TURN_END = "turn_end"


@dataclass
class DecisionContext:
    """单次行动/终结技决策时的只读战斗现场上下文。"""

    sim: Any
    bridge: StateBridge
    actor: Any
    turn_count: int = 0
    global_step: int = 0
    is_natural_turn: bool = True
    window: str = "turn_action"
    turn_actor_name: str = ""
    trigger_actor_name: str = ""

    @property
    def actor_name(self) -> str:
        return str(getattr(self.actor, "name", "") or "")

    @property
    def current_av(self) -> float:
        return float(getattr(self.sim, "current_av", 0.0) or 0.0)

    @property
    def current_cycle(self) -> int:
        return int(getattr(self.sim, "current_cycle", 0) or 0)

    @property
    def wave(self) -> int:
        """1-based 当前波次编号（第 1 波为 1）。"""
        snap = self.bridge.get_stage_snapshot()
        if snap is not None:
            return int(snap.wave_index) + 1
        return int(getattr(self.sim, "current_wave", 1) or 1)

    @property
    def sp(self) -> int:
        sp_mgr = getattr(self.sim, "sp", None)
        return int(getattr(sp_mgr, "current_sp", 0) or 0)

    @property
    def max_sp(self) -> int:
        sp_mgr = getattr(self.sim, "sp", None)
        return int(getattr(sp_mgr, "max_sp", 5) or 5)

    @property
    def living_enemies(self) -> List[Any]:
        return _living_enemies(self.sim)

    @property
    def living_allies(self) -> List[Any]:
        return _living_allies(self.sim, include_memosprites=True)

    @property
    def living_avatars(self) -> List[Any]:
        return _living_allies(self.sim, include_memosprites=False)

    def resolve_owner(self, owner: str = "self") -> str:
        key = str(owner or "self").strip()
        low = key.lower()
        if low in ("self", "actor", ""):
            return self.actor_name
        if low == "boss":
            enemies = self.living_enemies
            if not enemies:
                return ""
            boss = max(
                enemies,
                key=lambda e: (
                    bool(getattr(e, "is_boss", False)),
                    float(getattr(e, "max_hp", 0.0)),
                    float(getattr(e, "current_hp", 0.0)),
                ),
            )
            return str(boss.name)
        if low.startswith("slot:"):
            idx = int(low.split(":", 1)[1])
            enemies = self.living_enemies
            return str(enemies[idx].name) if 0 <= idx < len(enemies) else ""
        if low.startswith("ally_slot:"):
            idx = int(low.split(":", 1)[1])
            avatars = self.living_avatars
            return str(avatars[idx].name) if 0 <= idx < len(avatars) else ""
        if low.startswith("ally:"):
            target_q = key.split(":", 1)[1].strip()
            return self.resolve_owner(target_q)

        ent = self.sim.get_entity(key) if hasattr(self.sim, "get_entity") else None
        if ent is not None:
            return str(ent.name)
        norm_q = _norm_key(key)
        for e in getattr(self.sim, "entities", ()):
            if _norm_key(getattr(e, "name", "")) == norm_q:
                return str(e.name)
        for e in getattr(self.sim, "entities", ()):
            if norm_q and norm_q in _norm_key(getattr(e, "name", "")):
                return str(e.name)
        return key

    def matching_mods(self, owner: str, name_or_substr: str) -> Tuple[ModifierSnapshot, ...]:
        oid = self.resolve_owner(owner)
        if not oid:
            return ()
        pat = str(name_or_substr or "")
        mods = self.bridge.get_modifiers(oid)
        exact = tuple(m for m in mods if m.name == pat)
        if exact:
            return exact
        sub = tuple(m for m in mods if pat and pat in m.name)
        if sub:
            return sub
        low = pat.lower()
        return tuple(m for m in mods if low and low in m.name.lower())

    def has_mod(self, owner: str, name_or_substr: str) -> bool:
        return bool(self.matching_mods(owner, name_or_substr))

    def mod_layers(self, owner: str, name_or_substr: str) -> int:
        return sum(int(m.layer) for m in self.matching_mods(owner, name_or_substr))

    def mod_life(self, owner: str, name_or_substr: str) -> Optional[float]:
        lifes = [float(m.life_time) for m in self.matching_mods(owner, name_or_substr) if m.life_time is not None]
        return min(lifes) if lifes else None

    def resource(self, owner: str, key: str) -> float:
        oid = self.resolve_owner(owner)
        if not oid:
            return 0.0
        return float(self.bridge.get_resource(oid, key))

    def hp_ratio(self, owner: str = "self") -> float:
        oid = self.resolve_owner(owner)
        if not oid:
            return 0.0
        cur = self.bridge.get_resource(oid, "hp")
        mx = self.bridge.get_resource(oid, "max_hp")
        return (cur / mx) if mx > 0.0 else 0.0

    def energy_ratio(self, owner: str = "self") -> float:
        oid = self.resolve_owner(owner)
        if not oid:
            return 0.0
        cur = self.bridge.get_resource(oid, "energy")
        mx = self.bridge.get_resource(oid, "max_energy")
        return (cur / mx) if mx > 0.0 else 0.0

    def enemy_count(self) -> int:
        return len(self.living_enemies)

    def any_enemy_broken(self) -> bool:
        return any(bool(getattr(e, "is_broken", False)) for e in self.living_enemies)

    def in_elation_time(self) -> bool:
        snap = self.bridge.get_stage_snapshot()
        if snap is not None:
            return bool(snap.in_elation_time)
        rt = self.bridge.vm_runtime
        return bool(getattr(rt, "in_elation_time", False)) if rt is not None else False

    def has_memosprite(self, master: str = "self") -> bool:
        oid = self.resolve_owner(master)
        if not oid:
            return False
        return any(ms.active for ms in self.bridge.get_memosprites(master_id=oid))


Condition = Callable[[DecisionContext], bool]


# ----------------------------------------------------------------------
# 可组合条件构造器（全部只读查询 StateBridge / DecisionContext）
# ----------------------------------------------------------------------


def always() -> Condition:
    return lambda _ctx: True


def sp_gte(n: int) -> Condition:
    req = int(n)
    return lambda ctx: ctx.sp >= req


def sp_lte(n: int) -> Condition:
    req = int(n)
    return lambda ctx: ctx.sp <= req


def hp_below(ratio: float, owner: str = "self") -> Condition:
    thr = float(ratio)
    return lambda ctx: ctx.hp_ratio(owner) < thr


def hp_above(ratio: float, owner: str = "self") -> Condition:
    thr = float(ratio)
    return lambda ctx: ctx.hp_ratio(owner) > thr


def energy_gte(val: float, owner: str = "self") -> Condition:
    thr = float(val)
    return lambda ctx: ctx.resource(owner, "energy") >= thr - 1e-6


def energy_ratio_gte(ratio: float, owner: str = "self") -> Condition:
    thr = float(ratio)
    return lambda ctx: ctx.energy_ratio(owner) >= thr - 1e-9


def mod_present(owner: str, name_or_substr: str) -> Condition:
    return lambda ctx: ctx.has_mod(owner, name_or_substr)


def mod_missing(owner: str, name_or_substr: str) -> Condition:
    return lambda ctx: not ctx.has_mod(owner, name_or_substr)


def mod_layers_gte(owner: str, name_or_substr: str, n: int) -> Condition:
    req = int(n)
    return lambda ctx: ctx.mod_layers(owner, name_or_substr) >= req


def mod_life_lte(owner: str, name_or_substr: str, turns: float, *, when_missing: bool = True) -> Condition:
    thr = float(turns)

    def _cond(ctx: DecisionContext) -> bool:
        mods = ctx.matching_mods(owner, name_or_substr)
        if not mods:
            return bool(when_missing)
        life = ctx.mod_life(owner, name_or_substr)
        return life is not None and life <= thr + 1e-9

    return _cond


def resource_gte(owner: str, key: str, val: float) -> Condition:
    thr = float(val)
    return lambda ctx: ctx.resource(owner, key) >= thr - 1e-9


def resource_lte(owner: str, key: str, val: float) -> Condition:
    thr = float(val)
    return lambda ctx: ctx.resource(owner, key) <= thr + 1e-9


def wave_eq(w: int) -> Condition:
    req = int(w)
    return lambda ctx: ctx.wave == req


def wave_gte(w: int) -> Condition:
    req = int(w)
    return lambda ctx: ctx.wave >= req


def cycle_eq(c: int) -> Condition:
    req = int(c)
    return lambda ctx: ctx.current_cycle == req


def cycle_gte(c: int) -> Condition:
    req = int(c)
    return lambda ctx: ctx.current_cycle >= req


def av_gte(av: float) -> Condition:
    thr = float(av)
    return lambda ctx: ctx.current_av >= thr - 1e-9


def av_lte(av: float) -> Condition:
    thr = float(av)
    return lambda ctx: ctx.current_av <= thr + 1e-9


def turn_eq(n: int) -> Condition:
    req = int(n)
    return lambda ctx: ctx.turn_count == req


def turn_gte(n: int) -> Condition:
    req = int(n)
    return lambda ctx: ctx.turn_count >= req


def enemy_count_gte(n: int) -> Condition:
    req = int(n)
    return lambda ctx: ctx.enemy_count() >= req


def enemy_count_lte(n: int) -> Condition:
    req = int(n)
    return lambda ctx: ctx.enemy_count() <= req


def any_enemy_broken() -> Condition:
    return lambda ctx: ctx.any_enemy_broken()


def in_elation_time() -> Condition:
    return lambda ctx: ctx.in_elation_time()


def has_memosprite(master: str = "self") -> Condition:
    return lambda ctx: ctx.has_memosprite(master)


def in_window(*windows: Union[str, UltWindow]) -> Condition:
    allowed = {w.value if isinstance(w, UltWindow) else str(w).strip().lower() for w in windows}
    return lambda ctx: str(getattr(ctx, "window", "") or "").lower() in allowed


def turn_actor_is(owner: str) -> Condition:
    raw_pat = str(owner or "").strip()

    def _cond(ctx: DecisionContext) -> bool:
        tname = str(getattr(ctx, "turn_actor_name", "") or "")
        if not tname:
            return False
        resolved = ctx.resolve_owner(raw_pat)
        return bool(resolved and (tname == resolved or _norm_key(tname) == _norm_key(resolved)))

    return _cond


def trigger_actor_is(owner: str) -> Condition:
    """判断刚刚结束并打开当前插大窗口的动作执行者（如刚放完终结技/追击/插入动作的角色）是否为指定单位。"""
    raw_pat = str(owner or "").strip()

    def _cond(ctx: DecisionContext) -> bool:
        aname = str(getattr(ctx, "trigger_actor_name", "") or getattr(ctx, "turn_actor_name", "") or "")
        if not aname:
            return False
        resolved = ctx.resolve_owner(raw_pat)
        return bool(resolved and (aname == resolved or _norm_key(aname) == _norm_key(resolved)))

    return _cond


def turn_actor_is_enemy() -> Condition:
    def _cond(ctx: DecisionContext) -> bool:
        tname = str(getattr(ctx, "turn_actor_name", "") or "")
        ent = ctx.sim.get_entity(tname) if (tname and hasattr(ctx.sim, "get_entity")) else None
        return bool(ent is not None and getattr(ent, "is_enemy", False))

    return _cond


def turn_actor_is_ally() -> Condition:
    def _cond(ctx: DecisionContext) -> bool:
        tname = str(getattr(ctx, "turn_actor_name", "") or "")
        ent = ctx.sim.get_entity(tname) if (tname and hasattr(ctx.sim, "get_entity")) else None
        return bool(ent is not None and not getattr(ent, "is_enemy", False))

    return _cond


def all_of(*conds: Condition) -> Condition:
    items = tuple(conds)
    return lambda ctx: all(c(ctx) for c in items)


def any_of(*conds: Condition) -> Condition:
    items = tuple(conds)
    return lambda ctx: any(c(ctx) for c in items)


def not_(cond: Condition) -> Condition:
    return lambda ctx: not cond(ctx)


def condition_from_spec(spec: Any) -> Condition:
    """从可调用对象 / 简写字符串 / 字典 / 序列构造 `Condition`。"""
    if callable(spec):
        return spec
    if spec is None or spec is True:
        return always()
    if spec is False:
        return lambda _ctx: False
    if isinstance(spec, (list, tuple)):
        return all_of(*(condition_from_spec(item) for item in spec))
    if isinstance(spec, str):
        text = spec.strip()
        low = text.lower()
        if low in ("", "always", "true"):
            return always()
        if low in ("any_enemy_broken", "enemy_broken", "broken"):
            return any_enemy_broken()
        if low in ("in_elation_time", "elation_time"):
            return in_elation_time()
        if low in ("has_memosprite", "memosprite"):
            return has_memosprite()
        if low == "turn_actor_is_enemy":
            return turn_actor_is_enemy()
        if low == "turn_actor_is_ally":
            return turn_actor_is_ally()
        for prefix, fn in (
            ("sp>=", lambda rhs: sp_gte(int(rhs))),
            ("sp<=", lambda rhs: sp_lte(int(rhs))),
            ("av>=", lambda rhs: av_gte(float(rhs))),
            ("av<=", lambda rhs: av_lte(float(rhs))),
            ("wave==", lambda rhs: wave_eq(int(rhs))),
            ("wave>=", lambda rhs: wave_gte(int(rhs))),
            ("cycle==", lambda rhs: cycle_eq(int(rhs))),
            ("cycle>=", lambda rhs: cycle_gte(int(rhs))),
            ("turn==", lambda rhs: turn_eq(int(rhs))),
            ("turn>=", lambda rhs: turn_gte(int(rhs))),
            ("enemy_count>=", lambda rhs: enemy_count_gte(int(rhs))),
            ("enemy_count<=", lambda rhs: enemy_count_lte(int(rhs))),
            ("window==", lambda rhs: in_window(rhs)),
        ):
            compact = low.replace(" ", "")
            if compact.startswith(prefix):
                return fn(compact[len(prefix):])
        raise ValueError(f"无法识别的条件简写字符串: {spec!r}")

    if isinstance(spec, Mapping):
        kind = str(spec.get("type") or spec.get("op") or "").strip().lower()
        if kind in ("always", "true"):
            return always()
        if kind in ("all_of", "and"):
            return all_of(*(condition_from_spec(c) for c in (spec.get("conds") or spec.get("items") or ())))
        if kind in ("any_of", "or"):
            return any_of(*(condition_from_spec(c) for c in (spec.get("conds") or spec.get("items") or ())))
        if kind in ("not", "not_"):
            inner = spec.get("cond") if "cond" in spec else spec.get("item")
            return not_(condition_from_spec(inner))
        if kind == "sp_gte":
            return sp_gte(int(spec["value"]))
        if kind == "sp_lte":
            return sp_lte(int(spec["value"]))
        if kind == "hp_below":
            return hp_below(float(spec["value"]), str(spec.get("owner", "self")))
        if kind == "hp_above":
            return hp_above(float(spec["value"]), str(spec.get("owner", "self")))
        if kind == "energy_gte":
            return energy_gte(float(spec["value"]), str(spec.get("owner", "self")))
        if kind == "energy_ratio_gte":
            return energy_ratio_gte(float(spec["value"]), str(spec.get("owner", "self")))
        if kind == "mod_present":
            return mod_present(str(spec.get("owner", "self")), str(spec["mod"]))
        if kind == "mod_missing":
            return mod_missing(str(spec.get("owner", "self")), str(spec["mod"]))
        if kind == "mod_layers_gte":
            return mod_layers_gte(str(spec.get("owner", "self")), str(spec["mod"]), int(spec["value"]))
        if kind == "mod_life_lte":
            return mod_life_lte(
                str(spec.get("owner", "self")),
                str(spec["mod"]),
                float(spec["value"]),
                when_missing=bool(spec.get("when_missing", True)),
            )
        if kind == "resource_gte":
            return resource_gte(str(spec.get("owner", "self")), str(spec["key"]), float(spec["value"]))
        if kind == "resource_lte":
            return resource_lte(str(spec.get("owner", "self")), str(spec["key"]), float(spec["value"]))
        if kind == "wave_eq":
            return wave_eq(int(spec["value"]))
        if kind == "wave_gte":
            return wave_gte(int(spec["value"]))
        if kind == "cycle_eq":
            return cycle_eq(int(spec["value"]))
        if kind == "cycle_gte":
            return cycle_gte(int(spec["value"]))
        if kind == "av_gte":
            return av_gte(float(spec["value"]))
        if kind == "av_lte":
            return av_lte(float(spec["value"]))
        if kind == "turn_eq":
            return turn_eq(int(spec["value"]))
        if kind == "turn_gte":
            return turn_gte(int(spec["value"]))
        if kind == "enemy_count_gte":
            return enemy_count_gte(int(spec["value"]))
        if kind == "enemy_count_lte":
            return enemy_count_lte(int(spec["value"]))
        if kind == "any_enemy_broken":
            return any_enemy_broken()
        if kind == "in_elation_time":
            return in_elation_time()
        if kind == "has_memosprite":
            return has_memosprite(str(spec.get("master", "self")))
        if kind == "in_window":
            raw_wins = spec.get("windows") if "windows" in spec else spec.get("value")
            if isinstance(raw_wins, (list, tuple, set)):
                return in_window(*raw_wins)
            return in_window(str(raw_wins or ""))
        if kind == "turn_actor_is":
            return turn_actor_is(str(spec.get("owner") or spec.get("value") or "self"))
        if kind == "trigger_actor_is":
            return trigger_actor_is(str(spec.get("owner") or spec.get("value") or "self"))
        if kind == "turn_actor_is_enemy":
            return turn_actor_is_enemy()
        if kind == "turn_actor_is_ally":
            return turn_actor_is_ally()
        raise ValueError(f"未知字典条件类型: {kind!r}")

    raise TypeError(f"不支持的条件类型: {type(spec).__name__}")


# ----------------------------------------------------------------------
# 目标解析与策略数据模型
# ----------------------------------------------------------------------


def resolve_target(spec: Any, ctx: DecisionContext, *, for_ally: Optional[bool] = False) -> Optional[str]:
    """根据选择器解析目标实体名；未指定友方目标时返回 None 以走官方 TargetFilter。"""
    if callable(spec):
        res = spec(ctx)
        return str(getattr(res, "name", res)) if res else None

    if spec is None:
        if for_ally:
            return None
        spec = "boss"

    raw = str(spec).strip()
    if not raw:
        return None if for_ally else resolve_target("boss", ctx, for_ally=False)
    low = raw.lower()

    if for_ally or low in ("self", "lowest_hp_ally", "highest_atk_ally", "highest_hp_ally") or low.startswith(("ally:", "ally_slot:")):
        allies = ctx.living_allies
        avatars = ctx.living_avatars
        if not allies:
            return None
        if low == "self":
            return ctx.actor_name
        if low == "lowest_hp_ally":
            pool = avatars or allies
            return str(min(pool, key=lambda e: float(getattr(e, "current_hp", 0.0)) / max(1.0, float(getattr(e, "max_hp", 1.0)))).name)
        if low == "highest_atk_ally":
            pool = avatars or allies
            return str(max(pool, key=lambda e: float(getattr(e, "atk", 0.0))).name)
        if low == "highest_hp_ally":
            pool = avatars or allies
            return str(max(pool, key=lambda e: float(getattr(e, "max_hp", 0.0))).name)
        if low.startswith("ally_slot:"):
            idx = int(low.split(":", 1)[1])
            pool = avatars or allies
            return str(pool[idx].name) if 0 <= idx < len(pool) else (str(pool[0].name) if pool else None)
        q = raw.split(":", 1)[1].strip() if low.startswith("ally:") else raw
        norm_q = _norm_key(q)
        for e in allies:
            if e.name == q or _norm_key(e.name) == norm_q:
                return str(e.name)
        for e in allies:
            if norm_q and norm_q in _norm_key(e.name):
                return str(e.name)
        return None

    enemies = ctx.living_enemies
    if not enemies:
        return None
    if low == "boss":
        bosses = [e for e in enemies if bool(getattr(e, "is_boss", False))]
        if bosses:
            ent = max(
                bosses,
                key=lambda e: (
                    float(getattr(e, "max_hp", 0.0)),
                    float(getattr(e, "current_hp", 0.0)),
                ),
            )
            return str(ent.name)
        return str(enemies[(len(enemies) - 1) // 2].name)
    if low == "adds":
        adds = [e for e in enemies if not bool(getattr(e, "is_boss", False))]
        pool = adds or enemies
        return str(min(pool, key=lambda e: float(getattr(e, "current_hp", 0.0))).name)
    if low == "highest_hp":
        return str(max(enemies, key=lambda e: float(getattr(e, "current_hp", 0.0))).name)
    if low == "lowest_hp":
        return str(min(enemies, key=lambda e: float(getattr(e, "current_hp", 0.0))).name)
    if low == "highest_max_hp":
        return str(max(enemies, key=lambda e: float(getattr(e, "max_hp", 0.0))).name)
    if low == "broken":
        br = [e for e in enemies if bool(getattr(e, "is_broken", False))]
        if br:
            return str(max(br, key=lambda e: (bool(getattr(e, "is_boss", False)), float(getattr(e, "max_hp", 0.0)))).name)
        return resolve_target("boss", ctx, for_ally=False)
    if low == "unbroken":
        ub = [e for e in enemies if not bool(getattr(e, "is_broken", False)) and float(getattr(e, "max_toughness", 0.0)) > 0.0]
        if ub:
            return str(max(ub, key=lambda e: (bool(getattr(e, "is_boss", False)), float(getattr(e, "max_hp", 0.0)))).name)
        return resolve_target("boss", ctx, for_ally=False)
    if low == "center":
        return str(enemies[(len(enemies) - 1) // 2].name)
    if low == "left":
        return str(enemies[0].name)
    if low == "right":
        return str(enemies[-1].name)
    if low.startswith("slot:"):
        idx = int(low.split(":", 1)[1])
        return str(enemies[idx].name) if 0 <= idx < len(enemies) else resolve_target("boss", ctx, for_ally=False)

    q = raw.split(":", 1)[1].strip() if low.startswith("name:") else raw
    norm_q = _norm_key(q)
    for e in enemies:
        if e.name == q or _norm_key(e.name) == norm_q:
            return str(e.name)
    for e in enemies:
        if norm_q and norm_q in _norm_key(e.name):
            return str(e.name)
    return resolve_target("boss", ctx, for_ally=False)


def _parse_action_kind(action: Union[str, ActionKind]) -> ActionKind:
    if isinstance(action, ActionKind):
        return action
    text = str(action or "A").strip().upper()
    if text in ("E", "SKILL", "BPSKILL"):
        return ActionKind.SKILL
    if text in ("A", "BASIC", "NORMAL"):
        return ActionKind.BASIC
    if text in ("Q", "ULT", "ULTIMATE", "ULTRA"):
        return ActionKind.ULTIMATE
    raise ValueError(f"未知动作类型: {action!r}")


@dataclass(frozen=True)
class ActionDecision:
    """解析后的单步动作与目标选择器。"""

    kind: ActionKind
    target: Optional[Any] = None

    @classmethod
    def from_spec(cls, spec: Union[str, Mapping[str, Any], "ActionDecision"]) -> "ActionDecision":
        if isinstance(spec, ActionDecision):
            return spec
        if isinstance(spec, str):
            text = spec.strip()
            if "@" in text:
                act_s, tgt_s = text.split("@", 1)
                return cls(kind=_parse_action_kind(act_s), target=tgt_s.strip() or None)
            return cls(kind=_parse_action_kind(text), target=None)
        if isinstance(spec, Mapping):
            return cls(kind=_parse_action_kind(spec["action"]), target=spec.get("target"))
        raise TypeError(f"不支持的动作决策规格: {type(spec).__name__}")


@dataclass(frozen=True)
class ActionRule:
    """条件回合动作规则。"""

    condition: Any
    action: Union[str, ActionKind]
    target: Optional[Any] = None

    def __post_init__(self) -> None:
        if not callable(self.condition):
            object.__setattr__(self, "condition", condition_from_spec(self.condition))

    @property
    def action_kind(self) -> ActionKind:
        return _parse_action_kind(self.action)

    @classmethod
    def from_spec(cls, spec: Union[Mapping[str, Any], "ActionRule"]) -> "ActionRule":
        if isinstance(spec, ActionRule):
            return spec
        return cls(
            condition=condition_from_spec(spec.get("when", spec.get("condition"))),
            action=spec["action"],
            target=spec.get("target"),
        )


@dataclass(frozen=True)
class UltRule:
    """条件终结技插队规则。"""

    condition: Any = field(default_factory=always)
    target: Optional[Any] = None
    priority: int = 0

    def __post_init__(self) -> None:
        if not callable(self.condition):
            object.__setattr__(self, "condition", condition_from_spec(self.condition))

    @classmethod
    def from_spec(cls, spec: Union[str, Mapping[str, Any], "UltRule"]) -> "UltRule":
        if isinstance(spec, UltRule):
            return spec
        if isinstance(spec, str):
            return cls(condition=condition_from_spec(spec))
        return cls(
            condition=condition_from_spec(spec.get("when", spec.get("condition", True))),
            target=spec.get("target"),
            priority=int(spec.get("priority", 0) or 0),
        )


@dataclass(frozen=True)
class CharacterStrategy:
    """单个角色的完整无日志动作与终结技策略。"""

    turn_rules: Tuple[ActionRule, ...] = ()
    fallback_cycle: str = "EAA"
    scripted_turns: Tuple[Union[str, ActionDecision], ...] = ()
    ult_rules: Tuple[UltRule, ...] = ()
    auto_ult: bool = True
    default_enemy_target: Any = "boss"
    default_ally_target: Optional[Any] = None
    skill_target: Optional[Any] = None
    basic_target: Optional[Any] = None
    ult_target: Optional[Any] = None
    ult_priority: int = 0

    @classmethod
    def from_spec(cls, spec: Union[str, Mapping[str, Any], "CharacterStrategy"]) -> "CharacterStrategy":
        if isinstance(spec, CharacterStrategy):
            return spec
        if isinstance(spec, str):
            return cls(fallback_cycle=spec.strip().upper() or "EAA")
        if isinstance(spec, Mapping):
            return cls(
                turn_rules=tuple(ActionRule.from_spec(r) for r in (spec.get("turn_rules") or ())),
                fallback_cycle=str(spec.get("fallback_cycle", spec.get("cycle", "EAA")) or "EAA").strip().upper(),
                scripted_turns=tuple(
                    ActionDecision.from_spec(item) for item in (spec.get("scripted_turns") or ())
                ),
                ult_rules=tuple(UltRule.from_spec(u) for u in (spec.get("ult_rules") or ())),
                auto_ult=bool(spec.get("auto_ult", True)),
                default_enemy_target=spec.get("default_enemy_target", "boss"),
                default_ally_target=spec.get("default_ally_target"),
                skill_target=spec.get("skill_target"),
                basic_target=spec.get("basic_target"),
                ult_target=spec.get("ult_target"),
                ult_priority=int(spec.get("ult_priority", 0) or 0),
            )
        raise TypeError(f"不支持的角色策略配置: {type(spec).__name__}")


class TeamPolicy:
    """整支队伍的策略路由表（支持按角色名、归一化名或 slot:<index> 匹配）。"""

    def __init__(
        self,
        strategies: Optional[Mapping[str, Union[str, Mapping[str, Any], CharacterStrategy]]] = None,
        *,
        default_strategy: Optional[Union[str, Mapping[str, Any], CharacterStrategy]] = None,
    ) -> None:
        self.strategies: Dict[str, CharacterStrategy] = {}
        self._norm_strategies: Dict[str, CharacterStrategy] = {}
        for k, v in (strategies or {}).items():
            strat = CharacterStrategy.from_spec(v)
            self.strategies[str(k)] = strat
            self._norm_strategies[_norm_key(str(k))] = strat
        self.default_strategy = (
            CharacterStrategy.from_spec(default_strategy)
            if default_strategy is not None
            else CharacterStrategy()
        )

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> "TeamPolicy":
        if not data:
            return cls()
        if "strategies" in data or "default_strategy" in data:
            return cls(
                strategies=data.get("strategies"),
                default_strategy=data.get("default_strategy"),
            )
        return cls(strategies=data)

    def get_strategy(
        self,
        actor: Any,
        *,
        slot_idx: Optional[int] = None,
    ) -> CharacterStrategy:
        name = str(getattr(actor, "name", actor) or "")
        if name in self.strategies:
            return self.strategies[name]
        norm = _norm_key(name)
        if norm in self._norm_strategies:
            return self._norm_strategies[norm]
        if slot_idx is not None:
            for key in (f"slot:{slot_idx}", str(slot_idx)):
                if key in self.strategies:
                    return self.strategies[key]
        # 从实体自身的 fallback policy 属性构造兼容策略
        ent_pol = str(getattr(actor, "policy", "") or "").strip().upper()
        if ent_pol:
            return CharacterStrategy(
                turn_rules=self.default_strategy.turn_rules,
                fallback_cycle=ent_pol,
                scripted_turns=self.default_strategy.scripted_turns,
                ult_rules=self.default_strategy.ult_rules,
                auto_ult=self.default_strategy.auto_ult,
                default_enemy_target=self.default_strategy.default_enemy_target,
                default_ally_target=self.default_strategy.default_ally_target,
                skill_target=self.default_strategy.skill_target,
                basic_target=self.default_strategy.basic_target,
                ult_target=self.default_strategy.ult_target,
                ult_priority=self.default_strategy.ult_priority,
            )
        return self.default_strategy


class PolicyController(InterventionHook):
    """接入 `TurnSimulator.intervention_hook` 的无日志策略控制器。"""

    def __init__(self, team_policy: Optional[TeamPolicy] = None) -> None:
        self.team_policy = team_policy or TeamPolicy()
        self.sim: Any = None
        self.bridge: Optional[StateBridge] = None
        self.global_step: int = 0
        self.should_stop: bool = False
        self._turn_counts: Dict[str, int] = {}
        self._cycle_cursor: Dict[str, int] = {}
        self._slot_map: Dict[str, int] = {}

    def bind(self, sim: Any) -> "PolicyController":
        self.sim = sim
        self.bridge = StateBridge(sim)
        self._slot_map.clear()
        idx = 0
        for e in getattr(sim, "entities", ()):
            if (
                not getattr(e, "is_enemy", False)
                and not getattr(e, "is_memosprite", False)
                and not getattr(e, "is_countdown", False)
                and not getattr(e, "is_battle_event", False)
            ):
                self._slot_map[e.name] = idx
                idx += 1
        sim.intervention_hook = self
        return self

    def _ensure_bridge(self) -> StateBridge:
        if self.bridge is None:
            if self.sim is None:
                raise RuntimeError("PolicyController 尚未通过 bind(sim) 绑定 TurnSimulator")
            self.bridge = StateBridge(self.sim)
        return self.bridge

    def _is_ally_target_skill(self, actor: Any, kind: ActionKind) -> Optional[bool]:
        kit = getattr(actor, "kit", None)
        if kit is None:
            return False
        t_infos = getattr(kit, "_skill_target_infos", None)
        if isinstance(t_infos, Mapping) and hasattr(kit, "_resolve_control_skill_key"):
            if getattr(actor, "is_memosprite", False):
                if kind == ActionKind.SKILL and hasattr(kit, "_has_servant_skill02") and kit._has_servant_skill02():
                    sk_key = kit._resolve_control_skill_key("ControlSkill02", "Skill02")
                else:
                    sk_key = kit._resolve_control_skill_key("ControlSkill01", "Skill01")
            else:
                ctrl_map = {
                    ActionKind.BASIC: ("ControlSkill01", "Skill01"),
                    ActionKind.SKILL: ("ControlSkill02", "Skill02"),
                    ActionKind.ULTIMATE: ("ControlSkill03", "Skill03"),
                    ActionKind.MEMOSPRITE_SKILL: ("ControlSkill01", "Skill01"),
                }
                ctrl_t, def_k = ctrl_map.get(kind, ("ControlSkill01", "Skill01"))
                sk_key = kit._resolve_control_skill_key(ctrl_t, def_k)
            t_info = t_infos.get(sk_key) or {}
            t_type = str(t_info.get("TargetType", ""))
            if t_type == "FriendSelect":
                return True
            if t_type == "EnemySelect":
                return False
            return None
        try:
            defn = kit.definition(kind)
            if defn.target_mode == TargetMode.SINGLE_ALLY:
                return True
            if defn.target_mode == TargetMode.SINGLE_ENEMY:
                return False
        except Exception:
            pass
        return None

    def _resolve_for_action(
        self,
        actor: Any,
        kind: ActionKind,
        strat: CharacterStrategy,
        ctx: DecisionContext,
        explicit_target: Optional[Any],
    ) -> Optional[Tuple[str, ...]]:
        eff_kind = kind
        if eff_kind == ActionKind.SKILL and getattr(actor, "kit", None) is not None:
            try:
                defn = actor.kit.definition(ActionKind.SKILL)
                if defn.cost.sp > 0 and not self.sim.can_consume_sp(actor.name, defn.cost.sp):
                    eff_kind = ActionKind.BASIC
            except Exception:
                pass

        for_ally = self._is_ally_target_skill(actor, eff_kind)
        if explicit_target is not None:
            tgt_name = resolve_target(explicit_target, ctx, for_ally=for_ally)
            return (tgt_name,) if tgt_name else None

        if for_ally is True:
            cand_spec = (
                strat.ult_target
                if eff_kind == ActionKind.ULTIMATE
                else (strat.skill_target if eff_kind == ActionKind.SKILL else strat.basic_target)
            )
            if cand_spec is None:
                cand_spec = strat.default_ally_target
            tgt_name = resolve_target(cand_spec, ctx, for_ally=True)
            return (tgt_name,) if tgt_name else None

        if for_ally is False:
            cand_spec = (
                strat.ult_target
                if eff_kind == ActionKind.ULTIMATE
                else (strat.skill_target if eff_kind == ActionKind.SKILL else strat.basic_target)
            )
            if cand_spec is None:
                cand_spec = strat.default_enemy_target
            tgt_name = resolve_target(cand_spec, ctx, for_ally=False)
            return (tgt_name,) if tgt_name else None

        return None

    def decide_turn_action(
        self,
        actor: Any,
        *,
        is_natural_turn: bool = True,
    ) -> Optional[Tuple[Optional[ActionKind], Optional[Tuple[str, ...]]]]:
        if actor is None or getattr(actor, "is_enemy", False) or getattr(actor, "is_countdown", False):
            return None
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
        )
        strat = self.team_policy.get_strategy(actor, slot_idx=self._slot_map.get(actor.name))

        chosen_kind: Optional[ActionKind] = None
        explicit_target: Optional[Any] = None

        if 0 <= (t_cnt - 1) < len(strat.scripted_turns):
            dec = ActionDecision.from_spec(strat.scripted_turns[t_cnt - 1])
            chosen_kind = dec.kind
            explicit_target = dec.target
        else:
            for rule in strat.turn_rules:
                if rule.condition(ctx):
                    chosen_kind = rule.action_kind
                    explicit_target = rule.target
                    break

        if chosen_kind is None:
            cycle = strat.fallback_cycle or "EAA"
            cur = self._cycle_cursor.get(actor.name, 0)
            ch = cycle[cur % len(cycle)]
            self._cycle_cursor[actor.name] = cur + 1
            if getattr(actor, "is_memosprite", False):
                kit = getattr(actor, "kit", None)
                has_s2 = bool(kit is not None and hasattr(kit, "_has_servant_skill02") and kit._has_servant_skill02())
                chosen_kind = ActionKind.SKILL if (has_s2 and ch != "A") else ActionKind.BASIC
            else:
                chosen_kind = ActionKind.SKILL if ch == "E" else ActionKind.BASIC

        tgts = self._resolve_for_action(actor, chosen_kind, strat, ctx, explicit_target)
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
        selected: List[Tuple[int, int, str, Optional[Tuple[str, ...]]]] = []
        for idx, ent in enumerate(ready_entities):
            strat = self.team_policy.get_strategy(ent, slot_idx=self._slot_map.get(ent.name))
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
            if strat.ult_rules:
                matched_rule: Optional[UltRule] = None
                for rule in strat.ult_rules:
                    if rule.condition(ctx):
                        matched_rule = rule
                        break
                if matched_rule is None:
                    continue
                prio = int(matched_rule.priority or strat.ult_priority)
                tgt = self._resolve_for_action(ent, ActionKind.ULTIMATE, strat, ctx, matched_rule.target)
                selected.append((-prio, idx, ent.name, tgt))
            elif strat.auto_ult:
                tgt = self._resolve_for_action(ent, ActionKind.ULTIMATE, strat, ctx, None)
                selected.append((-int(strat.ult_priority), idx, ent.name, tgt))

        selected.sort(key=lambda item: (item[0], item[1]))
        return [(name, tgt) for _, _, name, tgt in selected]

    def decide_insert_action(
        self,
        actor_name: str,
    ) -> Optional[Tuple[Optional[ActionKind], Optional[Tuple[str, ...]]]]:
        if self.sim is None:
            return None
        ent = self.sim.get_entity(actor_name)
        if ent is None or getattr(ent, "is_battle_event", False):
            return None

        # 受玩家控制的忆灵：不可返回 None 否则 core.py._run_char_one_more_chain 会取消其行动
        if getattr(ent, "is_memosprite", False) and getattr(getattr(ent, "kit", None), "is_player_controlled", False):
            if ent.name in self.team_policy.strategies or _norm_key(ent.name) in self.team_policy._norm_strategies:
                dec = self.decide_turn_action(ent, is_natural_turn=False)
                if dec is not None and dec[0] is not None:
                    return dec
            kit = ent.kit
            has_s2 = bool(hasattr(kit, "_has_servant_skill02") and kit._has_servant_skill02())
            kind = ActionKind.SKILL if has_s2 else ActionKind.BASIC
            bridge = self._ensure_bridge()
            ctx = DecisionContext(
                sim=self.sim,
                bridge=bridge,
                actor=ent,
                turn_count=self._turn_counts.get(ent.name, 0),
                global_step=self.global_step,
                is_natural_turn=False,
            )
            strat = self.team_policy.get_strategy(ent, slot_idx=self._slot_map.get(ent.name))
            tgts = self._resolve_for_action(ent, kind, strat, ctx, None)
            return kind, tgts

        # 连续战技锁定（如 Archer 灵子回路连接）：SP 足够且策略选 E 时继续，否则返回 None 结束连段
        sched = getattr(self.sim, "scheduler", None)
        if sched is not None and getattr(sched, "continuous_action_hold", False):
            try:
                defn = ent.kit.definition(ActionKind.SKILL)
                if defn.cost.sp > 0 and not self.sim.can_consume_sp(ent.name, defn.cost.sp):
                    return None
            except Exception:
                return None
            dec = self.decide_turn_action(ent, is_natural_turn=False)
            if dec is not None and dec[0] == ActionKind.SKILL:
                return dec
            return None

        # 常规角色追加回合（如流萤 2 命再动、希儿再现等 TurnInsertAction）：
        # 交由当前策略/排轴计划决定操作与目标，避免回退为硬编码普攻
        if (
            not getattr(ent, "is_enemy", False)
            and not getattr(ent, "is_countdown", False)
            and not getattr(ent, "is_memosprite", False)
        ):
            return self.decide_turn_action(ent, is_natural_turn=False)

        return None

    def _poll_conditional_ultimates(
        self,
        *,
        window: str = UltWindow.AFTER_ACTION.value,
        window_actor: Optional[str] = None,
    ) -> None:
        if self.sim is None:
            return
        if getattr(self.sim, "auto_ult", True) and not getattr(self.sim.scheduler, "continuous_action_hold", False):
            self.sim.enqueue_ready_ultimates(window=window, window_actor=window_actor)

    def poll_window(
        self,
        window: Union[str, UltWindow],
        *,
        window_actor: Optional[str] = None,
    ) -> None:
        """在顶层安全边界触发一次终结技窗口检测并立即排空预约大招。"""
        if self.sim is None:
            return
        w_val = window.value if isinstance(window, UltWindow) else str(window)
        self._poll_conditional_ultimates(window=w_val, window_actor=window_actor)
        if self.sim.scheduler.has_pending() and self.sim.scheduler.can_auto_drain():
            self.sim.scheduler.drain()

    def on_turn_begin(self, actor: Any) -> None:
        self._poll_conditional_ultimates(
            window=UltWindow.TURN_BEGIN.value,
            window_actor=getattr(actor, "name", None),
        )

    def on_sub_action_end(
        self,
        actor: Any,
        *,
        sub_action_index: int,
        has_next_sub_action: bool,
    ) -> None:
        if has_next_sub_action:
            self._poll_conditional_ultimates(
                window=UltWindow.SUB_ACTION_END.value,
                window_actor=getattr(actor, "name", None),
            )

    def on_pre_turn_end(self, actor: Any) -> None:
        self._poll_conditional_ultimates(
            window=UltWindow.PRE_TURN_END.value,
            window_actor=getattr(actor, "name", None),
        )

    def on_turn_action_completed(self, actor: Any) -> None:
        self._poll_conditional_ultimates(
            window=UltWindow.TURN_END.value,
            window_actor=getattr(actor, "name", None),
        )
