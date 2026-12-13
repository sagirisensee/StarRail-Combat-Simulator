# coding: utf-8
"""阵亡收口状态机：亡语悬停、延迟击杀与待完成亡语动作的唯一读写入口。

官方 `ConfigAbility` 里，"血量归零" 与 "实体正式退场" 之间允许插队结算
（`on_dead_abort`、亡语、`TurnInsertAbility`）。因此引擎必须显式记录三类中间态：

- `limbo`：亡语悬停（`_in_deathrattle_limbo`），等临终反噬/亡语动作完成；
- `deferred kill`：延迟击杀归属（`_deferred_insert_death_killer` /
  `_deferred_defeat_killer`），决定击杀回能与伤害归属；
- `pending actions`：尚未完成的亡语插队动作计数（`_pending_deathrattle_actions`）。

本模块是这三类状态的**唯一策略入口**：其它模块只允许调用这里的读写函数，
不得再用 `getattr(ent, "_in_deathrattle_limbo", False)` / `setattr(...)` 直接触达字段。
迁移进度由 `simulator/test_death_funnel_boundary.py` 的棘轮预算守护（只许降不许升）。
"""

from __future__ import annotations

from typing import Any, Dict, Tuple

LIMBO_ATTR = "_in_deathrattle_limbo"
PENDING_ACTIONS_ATTR = "_pending_deathrattle_actions"
DEFERRED_INSERT_KILLER_ATTR = "_deferred_insert_death_killer"
DEFERRED_DEFEAT_KILLER_ATTR = "_deferred_defeat_killer"
DEATHRATTLE_STRIPPED_ATTR = "_deathrattle_stripped"
DEFERRED_LISTEN_DIE_ATTR = "_deferred_listen_die"

MARKER_ATTRS: Tuple[str, ...] = (
    LIMBO_ATTR,
    PENDING_ACTIONS_ATTR,
    DEFERRED_INSERT_KILLER_ATTR,
    DEFERRED_DEFEAT_KILLER_ATTR,
    DEATHRATTLE_STRIPPED_ATTR,
    DEFERRED_LISTEN_DIE_ATTR,
)


def _get(ent: Any, attr: str, default: Any) -> Any:
    return getattr(ent, attr, default)


# ---------------------------------------------------------------------------
# 亡语悬停态
# ---------------------------------------------------------------------------


def in_deathrattle_limbo(ent: Any) -> bool:
    """实体是否处于亡语悬停态（血量为零但尚未正式退场）。"""
    return bool(ent is not None and _get(ent, LIMBO_ATTR, False))


def enter_deathrattle_limbo(ent: Any) -> None:
    """将实体置入亡语悬停态，等待其临终反噬/亡语插队动作完成再正式退场。"""
    if ent is not None:
        setattr(ent, LIMBO_ATTR, True)
        setattr(ent, DEATHRATTLE_STRIPPED_ATTR, False)


def clear_deathrattle_limbo(ent: Any, *, clear_deferred_die: bool = True) -> Tuple[bool, bool]:
    """清理实体的亡语悬停态及计数标志，返回 `(was_limbo, was_deferred_die)`。"""
    if ent is None:
        return False, False
    was_limbo = bool(_get(ent, LIMBO_ATTR, False))
    was_deferred_die = bool(_get(ent, DEFERRED_LISTEN_DIE_ATTR, False))
    if was_limbo:
        setattr(ent, LIMBO_ATTR, False)
    if clear_deferred_die and was_deferred_die:
        setattr(ent, DEFERRED_LISTEN_DIE_ATTR, False)
    setattr(ent, DEATHRATTLE_STRIPPED_ATTR, False)
    setattr(ent, "_die_immediately_after_deathrattle", False)
    setattr(ent, PENDING_ACTIONS_ATTR, 0)
    return was_limbo, was_deferred_die


# ---------------------------------------------------------------------------
# 待完成亡语动作计数
# ---------------------------------------------------------------------------


def pending_deathrattle_actions(ent: Any) -> int:
    """实体尚未完成的异步亡语插队动作数量。"""
    return int(_get(ent, PENDING_ACTIONS_ATTR, 0) or 0)


def has_pending_deathrattle_actions(ent: Any) -> bool:
    return pending_deathrattle_actions(ent) > 0


def increment_deathrattle_actions(ent: Any) -> int:
    """递增实体待完成的异步亡语插队动作计数。"""
    if ent is None:
        return 0
    cnt = pending_deathrattle_actions(ent) + 1
    setattr(ent, PENDING_ACTIONS_ATTR, cnt)
    return cnt


def decrement_deathrattle_actions(ent: Any) -> int:
    """递减实体待完成的异步亡语插队动作计数（钳位至 >= 0）。"""
    if ent is None:
        return 0
    cnt = max(0, pending_deathrattle_actions(ent) - 1)
    setattr(ent, PENDING_ACTIONS_ATTR, cnt)
    return cnt


# ---------------------------------------------------------------------------
# 延迟击杀归属
# ---------------------------------------------------------------------------


def deferred_insert_killer(ent: Any) -> str:
    """延迟的 `TurnInsertAbility` 击杀归属（空串表示无延迟击杀）。"""
    return str(_get(ent, DEFERRED_INSERT_KILLER_ATTR, "") or "")


def has_deferred_insert_kill(ent: Any) -> bool:
    return bool(deferred_insert_killer(ent))


def defer_insert_kill(ent: Any, killer: str) -> None:
    """登记延迟击杀：等场上排队中的插队动作结束后再正式结算该次击杀。"""
    if ent is not None:
        setattr(ent, DEFERRED_INSERT_KILLER_ATTR, str(killer or ""))


def consume_deferred_insert_killer(ent: Any) -> str:
    """取出并清空延迟击杀归属。"""
    killer = deferred_insert_killer(ent)
    if killer:
        setattr(ent, DEFERRED_INSERT_KILLER_ATTR, "")
    return killer


def deferred_defeat_killer(ent: Any) -> str:
    """延迟的亡语退场击杀归属（空串表示无延迟退场）。"""
    return str(_get(ent, DEFERRED_DEFEAT_KILLER_ATTR, "") or "")


def has_deferred_defeat_kill(ent: Any) -> bool:
    return bool(deferred_defeat_killer(ent))


def defer_defeat_kill(ent: Any, killer: str) -> None:
    """登记延迟退场击杀：等亡语队列排空后再正式结算。"""
    if ent is not None:
        setattr(ent, DEFERRED_DEFEAT_KILLER_ATTR, str(killer or ""))


def consume_deferred_defeat_killer(ent: Any) -> str:
    """取出并清空延迟退场击杀归属。"""
    killer = deferred_defeat_killer(ent)
    if killer:
        setattr(ent, DEFERRED_DEFEAT_KILLER_ATTR, "")
    return killer


def has_deferred_kill(ent: Any) -> bool:
    """实体是否存在任一未清空的延迟击杀归属。"""
    if ent is None:
        return False
    return has_deferred_insert_kill(ent) or has_deferred_defeat_kill(ent)


# ---------------------------------------------------------------------------
# 组合判定与诊断
# ---------------------------------------------------------------------------


def is_entity_alive_or_limbo(ent: Any) -> bool:
    """判断实体是否仍处于存活、无限生命或亡语悬停态。"""
    return bool(
        ent is not None
        and (
            float(getattr(ent, "current_hp", 0.0)) > 0.0
            or bool(getattr(ent, "is_infinite_hp", False))
            or in_deathrattle_limbo(ent)
        )
    )


def state_of(ent: Any) -> Dict[str, Any]:
    """返回实体的阵亡收口状态快照（供 `diff_log_turn.py` 等诊断工具打印）。"""
    if ent is None:
        return {}
    return {
        "limbo": in_deathrattle_limbo(ent),
        "pending": pending_deathrattle_actions(ent),
        "insert_killer": deferred_insert_killer(ent),
        "defeat_killer": deferred_defeat_killer(ent),
    }
