"""ConfigAbility 节点语义分类登记表（Milestone 1C）。

本模块是官方 ``$type`` 节点「定性归位」的唯一事实源，把原先散落在
``executor.IGNORED_MECHANICAL_TASK_STUBS`` / ``IGNORED_OBFUSCATED_TASK_STUBS``
中的匿名占位符，替换为带证据理由的显式分类：

1. ``MECHANICAL_DISPATCH``：已在 ``TaskExecutor._TASK_DISPATCH`` 注册真实执行器；
2. ``TARGET_SELECTOR`` / ``STRUCTURAL``：目标选择器或纯数据结构，由
   ``target_alias.py`` / ``audit_vm_coverage.STRUCTURAL_DATA_TYPES`` 承载；
3. ``PRESENTATION``：纯表现节点，加载期由
   ``loader.PRUNABLE_PRESENTATION_TYPES`` 裁剪（含 ``MILESTONE_1C_PRESENTATION_TYPES``）；
4. ``MECHANICAL_GAP``：确属机械语义但尚未实现的显式缺口，必须给出原因，且在
   ``strict=True`` 下命中时 **保持 fail-fast（抛出 ``NotImplementedError``）**，
   仅在 ``strict=False`` 下跳过；
5. ``UNRESOLVED_OBFUSCATED``：混淆 ``$type``（当前 26 项），当前无法由结构证据确定语义。

``UNRESOLVED_OBFUSCATED`` 为运行时 ``strict=True`` 下仍允许留痕跳过的 no-op；
``MECHANICAL_GAP`` 与 ``UNRESOLVED_OBFUSCATED`` 合称静态审计中的「已登记未实现」节点
（``DOCUMENTED_UNIMPLEMENTED_TASK_TYPES``），均与「未知节点」严格区分，禁止把未知节点
悄悄塞进这两个集合。
"""

from __future__ import annotations

from dataclasses import dataclass
from enum import Enum
from typing import Dict, FrozenSet, Optional, Set

from simulator.vm.loader import PRUNABLE_PRESENTATION_TYPES


class NodeCategory(str, Enum):
    """ConfigAbility Task 节点的语义归类。"""

    MECHANICAL_DISPATCH = "mechanical_dispatch"
    TARGET_SELECTOR = "target_selector"
    PRESENTATION = "presentation"
    MECHANICAL_GAP = "mechanical_gap"
    UNRESOLVED_OBFUSCATED = "unresolved_obfuscated"
    UNKNOWN = "unknown"


@dataclass(frozen=True)
class NodeClassification:
    """单个节点的分类结果与判定理由。"""

    node_type: str
    category: NodeCategory
    reason: str


# ---------------------------------------------------------------------------
# 机械语义缺口：确属战斗数值语义、但当前尚未实现（不得静默当作表现层裁剪）。
# 每条必须写明「官方语义」与「未实现原因 / 后续接入点」。
# ---------------------------------------------------------------------------
MECHANICAL_GAP_TASK_TYPES: Dict[str, str] = {
    "RPG.GameCore.ChangeCharacterRowData": (
        "官方语义：运行时改写目标角色的技能行数据（Skills[].TriggerKey 对应的 "
        "SPNeedSet / ParamList[i]）。影响战技点消耗与技能参数，属机械语义。"
        "未实现原因：本模拟器在实体创建期一次性把 SkillParam ReadInfo 播撒进 "
        "entity_dynamics，需引入 per-entity 技能行覆盖表并同步重播已播撒的动态变量，"
        "以及改造 turn_ops/stage_runner/modifier_ops 五处 SkillParam 读取点；"
        "当前 23 份黄金日志均未触发该节点，先留痕为显式缺口。"
    ),
    "RPG.GameCore.ConstructBodyPart": (
        "官方语义：按 MonsterID 构造 PartEntity{n} 身体部件实体（靶点别名 "
        "PartEntity1/2/3，见 Monster_AML_Boss_00_Passive01 紧随其后的 "
        "AddModifier(TargetAlias=PartEntity1)），并以 TeamLocationOffset 排入敌方阵型；"
        "配套谓词 ByIsBodyPart / ByIsBodyPartOwner 与选择器 TargetMapPartEntity 已实现，"
        "但 PartEntity{n} 别名解析与按裸 MonsterID 迭代蓝图构造实体尚未接入。"
        "未实现原因：需要复用 stage 波次蓝图构造器并新增 PartEntity 别名注册，"
        "当前无任一黄金日志含部件 Boss，先留痕为显式缺口。"
    ),
}

# ---------------------------------------------------------------------------
# 混淆 $type：当前无法仅凭字段结构确定语义，保持显式 no-op（不得当作表现层裁剪）。
# 已由结构证据定性的混淆节点不在此表：纯表现者迁入
# loader.MILESTONE_1C_PRESENTATION_TYPES；已实现者注册进 _TASK_DISPATCH。
# ---------------------------------------------------------------------------
UNRESOLVED_OBFUSCATED_TASK_TYPES: FrozenSet[str] = frozenset(
    {
        "LMKKFPJBAFD",
        "BIEFKHPDHPI",  # 结构疑似 SetDynamicValueByProperty（FHLJGDGMMHK/OLPAJJAEEHH/IMOPHAJMIFO=HPRatio）
        "MJHAGGNNBIK",
        "FOIBLOANLCJ",
        "CKCOFEAAJII",  # 结构疑似按 ActionPhaseEnd/TurnEnd 注册监听
        "KADCLBEPFPL",
        "NDFKINKPKHF",
        "EOPFECKEAIK",
        "GFODFDCBFJF",  # KNOWN_OBFUSCATED_OPS 标注为 ChangeActionDelayBit，尚无执行器
        "IKAHOOLKHDN",
        "HGHNFLIFOGP",
        "PGFAJJBCMDK",
        "MBFDBNPKBBM",  # 结构疑似 AddModifier 变体（HODEGKDKNIM=ModifierName Hash + PBLPLDJKPEI=ParamList）
        "NIDNKHHNCDD",  # GMPGDEINODK 标签，疑似 KKGGBIEDPKJ 谓词的写入端
        "NKLOMENKLHK",  # 字段同构 SetDynamicBoolFlag，但按置 1 执行会让 20261027_012050 在 av=66.21 偏 +2.258507%，语义待定
        "CANBAEOKAJD",
        "AFGOLNPFJIF",
        "AOMNGKKKCOI",
        "BCNMIFBIGIE",
        "BFKKNBNIBFB",
        "CPFPIKGBLFK",
        "EGKMFINAFHB",
        "HCBPOFFBEOH",
        "LBMLBLLLMGG",
        "OLCFDLCNOHH",
        "PCKCEGKJFAO",
    }
)

# 运行时在 strict=True 下允许留痕跳过的 no-op 集合（仅限尚未定性但现有日志会命中的混淆节点）。
KNOWN_NOOP_TASK_TYPES: FrozenSet[str] = UNRESOLVED_OBFUSCATED_TASK_TYPES

# 静态审计口径下的全部「已登记未实现」节点 = 显式机械缺口（strict 报错） ∪ 未定性混淆（no-op）。
DOCUMENTED_UNIMPLEMENTED_TASK_TYPES: FrozenSet[str] = (
    frozenset(MECHANICAL_GAP_TASK_TYPES.keys()) | UNRESOLVED_OBFUSCATED_TASK_TYPES
)


def classify_task_type(
    node_type: str,
    *,
    dispatch_keys: Optional[Set[str]] = None,
    structural_types: Optional[Set[str]] = None,
) -> NodeClassification:
    """把单个 Task ``$type`` 归类到 :class:`NodeCategory`。

    ``dispatch_keys`` / ``structural_types`` 由调用方注入，避免本模块反向依赖
    ``executor.py``（会形成循环导入）。
    """
    if not node_type:
        return NodeClassification(node_type, NodeCategory.PRESENTATION, "空 $type 视为无操作")
    if dispatch_keys is not None and node_type in dispatch_keys:
        return NodeClassification(node_type, NodeCategory.MECHANICAL_DISPATCH, "已注册执行器")
    if structural_types is not None and node_type in structural_types:
        return NodeClassification(node_type, NodeCategory.TARGET_SELECTOR, "目标选择器/数据结构")
    if node_type in PRUNABLE_PRESENTATION_TYPES or node_type.endswith("ClientOnly"):
        return NodeClassification(node_type, NodeCategory.PRESENTATION, "纯表现节点，加载期裁剪")
    if node_type in MECHANICAL_GAP_TASK_TYPES:
        return NodeClassification(
            node_type, NodeCategory.MECHANICAL_GAP, MECHANICAL_GAP_TASK_TYPES[node_type]
        )
    if node_type in UNRESOLVED_OBFUSCATED_TASK_TYPES:
        return NodeClassification(
            node_type, NodeCategory.UNRESOLVED_OBFUSCATED, "混淆 $type，语义尚未定性"
        )
    return NodeClassification(node_type, NodeCategory.UNKNOWN, "未登记节点")


__all__ = [
    "NodeCategory",
    "NodeClassification",
    "MECHANICAL_GAP_TASK_TYPES",
    "UNRESOLVED_OBFUSCATED_TASK_TYPES",
    "KNOWN_NOOP_TASK_TYPES",
    "DOCUMENTED_UNIMPLEMENTED_TASK_TYPES",
    "classify_task_type",
]
