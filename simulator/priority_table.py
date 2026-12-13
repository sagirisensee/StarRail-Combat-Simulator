# coding: utf-8
"""官方回合插队/插动统一优先级全序表 (Single Source of Truth).

严格映射自官方配置 `data/TurnBasedGameData/Config/GlobalConfig/PriorityConfig.json` 的
`InsertAbilityPriority` 与 `InsertActionPriority`，将所有 `TurnInsertAbility` / `TurnInsertAction`
及调度器内部插队动作统一收敛至同一数值全序轴（数值越小越先执行）：

- `< 95` (`FOLLOW_UP_PRIORITY_BAND_START`): 追击前置带 (`Pre-FollowUp Immediate`)
  包括 `Highest(0)`, `LevelPerform*(14~25)`, `MonsterForceKill(34)`, `MonsterChangePhase(35)`,
  `UseElationSkill(44)`, `StartElationTime(50)`, `MonsterBattleCry(60)`, `MonsterChangeState(62)`,
  `DuringElationTime_Monster*(71~80)`, `DuringElationTime_UseElationSkill(81)`,
  `EndElationTime(82)`, `AvatarBuffSelf(85)`；
- `95 ~ 136`: 我方追加攻击组 (`FOLLOW_UP`) —— `AvatarInsertAttackSelf(95)` 等，由 `_followup_queue`
  按 `FAST -> NORMAL循环左移 -> SLOW -> COUNTER` 结算；
- `145 ~ 247`: 追击后置敌方插队带 (`Post-FollowUp Immediate`, `<= MONSTER_INSERT_ABILITY_MAX_RANK`)
  包括 `MonsterBuffSelf(185)`, `MonsterBuffOthers(225)`, `MonsterDeathRattleByLevel(243)`,
  `MonsterDeathRattleTogether(244)`, `MonsterDeathRattle(245)`, `MonsterSummon(246)`；
- `250 ~ 310`: 绑定超必杀 (`AutoUseUltraSkill=250`) 与角色追加行动 (`Character_ChainSkill=300` 等)。
"""

from __future__ import annotations

from typing import Dict, FrozenSet, Mapping, Optional

from .actions import ActionScheduleCategory

# 严格对齐 data/TurnBasedGameData/Config/GlobalConfig/PriorityConfig.json -> ConfigList.InsertAbilityPriority.PriorityKeys
INSERT_ABILITY_PRIORITY_TABLE: Dict[str, int] = {
    "Highest": 0,
    "LevelPerformAvatarInsert": 14,
    "LevelPerformAvatar": 15,
    "LevelPerformMonster": 25,
    "MonsterForceKill": 34,
    "MonsterChangePhase": 35,
    "UseElationSkill": 44,
    "AvatarReviveSelf": 45,
    "AvatarHealSelf": 48,
    "AvatarReviveOthers": 55,
    "AvatarHealOthers": 58,
    "MonsterBattleCry": 60,
    "MonsterChangeState": 62,
    "DuringElationTime_MonsterReviveSelf": 71,
    "DuringElationTime_MonsterHealSelf": 72,
    "DuringElationTime_MonsterReviveOthers": 73,
    "DuringElationTime_MonsterHealOthers": 74,
    "DuringElationTime_MonsterBuffSelf_Elation": 75,
    "DuringElationTime_MonsterBuffOthers_Elation": 76,
    "DuringElationTime_MonsterDeathRattleByLevel": 77,
    "DuringElationTime_MonsterDeathRattleTogether": 78,
    "DuringElationTime_MonsterDeathRattle": 79,
    "DuringElationTime_MonsterSummon": 80,
    "DuringElationTime_UseElationSkill": 81,
    "AvatarBuffSelf": 85,
    "AvatarInsertAttackSelf": 95,
    "AvatarInsertAttackSelfResolve": 96,
    "AvatarBuffOthers": 125,
    "AvatarInsertAttackOthers": 135,
    "AvatarInsertAttackOthersResolve": 136,
    "PROG_AvatarLowest": 145,
    "MonsterReviveSelf": 165,
    "MonsterHealSelf": 168,
    "MonsterReviveOthers": 175,
    "MonsterHealOthers": 178,
    "MonsterBuffSelf": 185,
    "MonsterBuffSelf_Elation": 186,
    "MonsterInsertAttackSelf": 195,
    "MonsterInsertAttackSelfResolve": 196,
    "MonsterBuffOthers": 225,
    "MonsterBuffOthers_Elation": 226,
    "MonsterInsertAttackOthers": 235,
    "MonsterInsertAttackOthersResolve": 236,
    "MonsterDeathRattleByLevel": 243,
    "MonsterDeathRattleTogether": 244,
    "MonsterDeathRattle": 245,
    "MonsterSummon": 246,
    "PROG_MonsterLowest": 247,
    "PROG_DynamicLowest": 999999,
    "PROG_Default": 999999,
}

# 非 InsertAbilityPriority 内部动作与 InsertActionPriority 枚举映射到同一数值全序轴：
# - StartElationTime(50) / RestartElationTime(51) 使用 PriorityConfig.json 官方 InsertActionPriority 值（< 95 抢占追击）
# - EndElationTime(82) 紧随 DuringElationTime_UseElationSkill(81) 之后、早于 AvatarBuffSelf(85) 与追击(95)
# - AutoUseUltraSkill(250) 与 Character_ChainSkill(300+) 位于所有怪物补怪(246/247) 之后、早于 _reserved_queue
INTERNAL_SCHEDULER_PRIORITY_TABLE: Dict[str, int] = {
    "StartElationTime": 50,
    "RestartElationTime": 51,
    "EndElationTime": 82,
    "AutoUseUltraSkill": 250,
    "Character_ChainSkill": 300,
    "Character_AssistSkill": 301,
    "Summon_Activity": 302,
    "ElationTime": 303,
    "Windfury": 304,
    "SkillInterception": 305,
}

FOLLOW_UP_PRIORITY_BAND_START: int = 95
MONSTER_INSERT_ABILITY_MAX_RANK: int = 247

FOLLOW_UP_PRIORITY_KEYS: FrozenSet[str] = frozenset(
    {
        "AvatarInsertAttackSelf",
        "AvatarInsertAttackSelfResolve",
        "AvatarInsertAttackOthers",
        "AvatarInsertAttackOthersResolve",
    }
)

DEATHRATTLE_PRIORITY_KEYS: FrozenSet[str] = frozenset(
    {
        "MonsterForceKill",
        "MonsterDeathRattleByLevel",
        "MonsterDeathRattleTogether",
        "MonsterDeathRattle",
        "DuringElationTime_MonsterDeathRattleByLevel",
        "DuringElationTime_MonsterDeathRattleTogether",
        "DuringElationTime_MonsterDeathRattle",
    }
)

SUMMON_PRIORITY_KEYS: FrozenSet[str] = frozenset(
    {
        "MonsterSummon",
        "DuringElationTime_MonsterSummon",
    }
)

ELATION_SKILL_PRIORITY_KEYS: FrozenSet[str] = frozenset(
    {
        "UseElationSkill",
        "DuringElationTime_UseElationSkill",
    }
)


def resolve_effective_priority_key(
    key: Optional[str],
    overrides: Mapping[str, str],
) -> Optional[str]:
    """经由 `GlobalModifyInsertAbilityPriority` 动态重映射表解析当前生效的优先级键名。"""
    if not key:
        return None
    cur = str(key)
    if cur in overrides:
        return str(overrides[cur])
    return cur


def resolve_priority_rank(
    key: Optional[str],
    overrides: Mapping[str, str],
    *,
    fallback_preempt: bool = False,
    fallback_immediate_priority: int = 10,
) -> int:
    """将插队意图解析为全局全序数值（越小越先弹出）。"""
    eff_key = resolve_effective_priority_key(key, overrides)
    if eff_key is not None:
        if eff_key in INSERT_ABILITY_PRIORITY_TABLE:
            return INSERT_ABILITY_PRIORITY_TABLE[eff_key]
        if eff_key in INTERNAL_SCHEDULER_PRIORITY_TABLE:
            return INTERNAL_SCHEDULER_PRIORITY_TABLE[eff_key]
        return 310
    clamped = min(max(int(fallback_immediate_priority), 0), 70 if fallback_preempt else 99)
    return (10 + clamped) if fallback_preempt else (300 + clamped)


def is_deathrattle_priority_key(
    key: Optional[str],
    overrides: Optional[Mapping[str, str]] = None,
) -> bool:
    """判断给定优先级键在当前映射下是否属于亡语/强制退场类动作。"""
    if not key:
        return False
    eff = resolve_effective_priority_key(key, overrides or {})
    return str(key) in DEATHRATTLE_PRIORITY_KEYS or (eff is not None and eff in DEATHRATTLE_PRIORITY_KEYS)


def is_summon_priority_key(
    key: Optional[str],
    overrides: Optional[Mapping[str, str]] = None,
) -> bool:
    """判断给定优先级键在当前映射下是否属于怪物补充/召唤类动作。"""
    if not key:
        return False
    eff = resolve_effective_priority_key(key, overrides or {})
    return str(key) in SUMMON_PRIORITY_KEYS or (eff is not None and eff in SUMMON_PRIORITY_KEYS)


def is_elation_skill_priority_key(
    key: Optional[str],
    overrides: Optional[Mapping[str, str]] = None,
) -> bool:
    """判断给定优先级键在当前映射下是否属于欢愉技（`UseElationSkill` / `DuringElationTime_UseElationSkill`）。"""
    if not key:
        return False
    eff = resolve_effective_priority_key(key, overrides or {})
    return str(key) in ELATION_SKILL_PRIORITY_KEYS or (
        eff is not None and eff in ELATION_SKILL_PRIORITY_KEYS
    )


def classify_insert_ability_category(prio_key: str) -> ActionScheduleCategory:
    """将官方 `InsertAbilityPriority` / `InsertActionPriority` 枚举归入调度大类。"""
    if prio_key in FOLLOW_UP_PRIORITY_KEYS or prio_key == "Character_ChainSkill":
        return ActionScheduleCategory.FOLLOW_UP
    return ActionScheduleCategory.IMMEDIATE_EXTRA_TURN
