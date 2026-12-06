# 引擎补全里程碑与全量归零进度台账（2026-12-06）

- **Updated**: 2026-12-06 20:35 (Asia/Tokyo)
- **Branch**: `dev` (on top of `dd431ef`)
- **Status**: **Milestone 1A**、**3 份击破队残差归零**（`BreakDamageAddedRatio` `0.1%` 网格对称吸附内核化，**Milestone 1A+**）与 **Milestone 1B（Batch 1）** 已全部落地并验收；全仓 **23/23** 份实机黄金日志已实现 **`< 0.0001%` (`1e-6`) 全量归零**且 `ult_energy_granted == 0.0`，全量慢速 + 快速 `pytest` **`180 passed, 43 subtests passed`**。

---

## 1. 里程碑总览

| 阶段 | 状态 | 核心目标与关键成果 |
| :--- | :--- | :--- |
| **Milestone 1A** | **已完成** | 修复 Deathrattle-limbo `ForceKill` 延迟击杀回能漏派发（`420584` `ult_e`: `32.36 -> 0.00`）；全量 23 份黄金日志强制启用 `check_ult_energy=True` |
| **Milestone 1A+** | **已完成** | 基于原生 Veritas 实机数据验证并内核化击破特攻 `0.1%` 对称吸附规则，最后 3 份击破队日志（`30326042` / `30511012` / `30511021`）全部收敛至 `< 0.0001%`（`1e-6`） |
| **Milestone 1B (Batch 1)** | **已完成** | 转正 14 个机械 VM 算子 + 5 个高频目标选择器 + `ParamEntity` 作用域栈 + 微内核冻结/卸载回退基建 + `--node-type` 诊断工具，`IGNORED_MECHANICAL_TASK_STUBS` 由 `16` 缩减至 `5` |
| **Milestone 1C** | **待推进** | 剩余 5 项 `IGNORED_MECHANICAL_TASK_STUBS`（`CharacterChangePhase` / `SummonPartner` / `SetMonsterEnergyBarState` / `ChangeCharacterRowData` / `StackCrazyAIBehavior`）、`ConstructBodyPart` 与 `IGNORED_OBFUSCATED_TASK_STUBS` 混淆节点定性清理 |
| **Milestone 1D** | **待推进** | 解耦历史阿哈 `BattleEvent` 旁路与历史 P2 Backlog（`lifecycle.py` 纯插队帧拆分、预留字段接线） |
| **Milestone 2** | **待推进** | 存护护盾/反击、强控状态（冻结/纠缠/禁锢/控制抗性递推）、离场/领域等空白机制 1–3 回合 Veritas V2 短探测实机对齐 |
| **Milestone 3** | **待推进** | 基于 23 份实机日志 `pre_battle_team` 反向校准无日志面板构建器（[simulator/db/calculator.py](../simulator/db/calculator.py)），搭建条件策略/排轴 DSL 与期望值/可控种子 Monte-Carlo 仿真接口 |
| **Milestone 4** | **待推进** | 将 [simulator/vm/ir_compiler.py](../simulator/vm/ir_compiler.py) 接入 `TaskExecutor` 执行热路径以支撑高频采样与自动搜轴 |

---

## 2. 已完成里程碑明细

### 2.1 Milestone 1A：延迟击杀回能与全量终结技补能零容忍

- **根因定位（`420584` `av=218.22` `ult_e=32.36`）**：
  - 当 `晴空乐手` 击杀 3 个 `「枪尖」`（含 `Deathrattle` 标志）时，[simulator/effects.py](../simulator/effects.py) 通过 `target._deferred_defeat_killer = "晴空乐手"` 延迟击杀结算；随后 `芒寒色正的银骑士` 转阶段执行 `Argenti_KillAllMonsters`，先移除 `MMonster_W2_ArgentiTotem_00_IF_Initiate`（剥离 `Deathrattle` 标志）再调用 `ForceKill(CasterSummonedMinions)`。
  - 原 `_op_force_kill` 在 `prev_hp == 0.0` 时仅清除 limbo 并派发 `OnListenCharacterDie`，丢弃了 `_deferred_defeat_killer`，导致 `EnemyDefeatedEvent` / `OnTriggerDeath` / `Local_SPAdd`（`知更鸟•晴歌` `3 × 10 × ERR`）漏触发。
- **核心改动**：
  - [simulator/lifecycle.py](../simulator/lifecycle.py)：修复 `sim._find_entity` -> `sim.get_entity`。
  - [simulator/vm/ops/stage_ops.py](../simulator/vm/ops/stage_ops.py)：`_op_force_kill` 在清理 Deathrattle-limbo 实体时捕获并派发 `_deferred_defeat_killer` 的延迟击杀回能与 `EnemyDefeatedEvent`（同时严格遵守 `MuteAllTriggerDeath=True` 静音规则）。
  - [simulator/vm/reconcile/golden_cases.py](../simulator/vm/reconcile/golden_cases.py)：将 `GoldenCase.check_ult_energy` 默认值收紧为 `True`，全仓 23 份黄金日志统一强制 `ult_energy_granted == 0.0`。
  - [simulator/test_kill_energy.py](../simulator/test_kill_energy.py)：新增 `test_deferred_deathrattle_kill_grants_energy_to_avatar_and_memosprite_master` 与 `test_force_kill_on_limbo_enemy_preserves_deferred_kill_energy_and_event`。
- **结果**：`420584`（[battle_20261124_090259.jsonl](../battle_logs/battle_20261124_090259.jsonl)）`ult_energy_granted` 由 **`32.36`** 归零为 **`0.00`**，全仓 23 份日志 `grants=ok`。

### 2.2 Milestone 1A+：击破特攻 `0.1%` 网格对称吸附内核化与 3 份击破日志归零

- **官方实证规律**（基于原生 Veritas V2 日志 [battle_20261206_024926.jsonl](../battle_logs/battle_20261206_024926.jsonl) 对撞验证）：
  - 官方引擎中 `BreakDamageAddedRatioBase` 保持未吸附原始值（供 `MAvatar_Constance_00_Tree01_Property`、`MAvatar_PlayerGirl_20_Rank04_Buff` 等 `*Convert` 属性转化链读取）；
  - 而最终 `BreakDamageAddedRatio` 在距离最近的 `0.001`（`0.1%`）刻度 `< 1e-4` 时执行对称吸附至 `round(val, 3)`（实证边界：`+6.60e-5` 向上吸附、`-6.44e-5` 向下吸附、`+1.20e-4` 不吸附），非击破特攻属性不执行该吸附。
- **核心改动**：
  - [simulator/status.py](../simulator/status.py#L77-L86)：新增 `BREAK_EFFECT_SNAP_STEP = 1e-3`、`BREAK_EFFECT_SNAP_TOL = 1e-4` 与 `snap_break_effect(val)`；在 [StatusManager.calculate_stat(..., snap: bool = True)](../simulator/status.py#L513-L601) 中对 `StatType.BREAK_EFFECT`（非 `StatusTag.EXCLUDE_FROM_STAT_TRANSFERS` 查询）执行对称吸附。
  - [simulator/effects.py](../simulator/effects.py#L537-L558)：`ReduceToughnessEffect` 改用 `snap=False` 读取原始 BE，扣除 `_active_before_hit_order_span` 临时增益并取 `max(be, effect.break_effect)` 后，再调用 `snap_break_effect(be)`。
  - [simulator/vm/factory.py](../simulator/vm/factory.py#L151-L158)：`apply_pre_battle_panel` 当 `BreakDamageAddedRatioBase` 存在且与显示值差值在 `1e-3` 网格内时，优先采信原始 `BreakDamageAddedRatioBase`。
  - [battle_logs/battle_20261203_030952.jsonl](../battle_logs/battle_20261203_030952.jsonl)：修复 L1 与 L183 中因早期回填受 `extra_stats` 被吸附值（`3.18100000009872`）反推导致的忘归人（`uid=1225`）战前 BE 偏差（`1.3462555976387205 -> 1.3463200151454657`）。
  - [simulator/vm/reconcile/golden_cases.py](../simulator/vm/reconcile/golden_cases.py#L116-L142)：将 `30326042`、`30511012`、`30511021/20261128_032529` 容差全部收紧至 `1e-6`（`0.0001%`）。
  - [simulator/vm/test_vm_opcode_semantics.py](../simulator/vm/test_vm_opcode_semantics.py)：新增 `test_break_effect_symmetric_snap`、`test_calculate_stat_break_effect_snap_and_transfer_isolation`、`test_apply_pre_battle_panel_prefers_raw_break_effect_base`、`test_reduce_toughness_subtracts_before_hit_before_snapping`。
- **对账实测改进**：

| 用例 | 日志 | 回合 / 大招 | `total_err`（改前 -> 改后） | `max_turn_err`（改前 -> 改后） | 备注 |
| :--- | :--- | :---: | :---: | :---: | :--- |
| `30511012` | [battle_20261128_033442.jsonl](../battle_logs/battle_20261128_033442.jsonl) | `58/58`, `16/16` | `0.000401% -> 0.000002%` | `0.001387% -> 0.000016%` | `dot_diff=+0.00` |
| `30511021` | [battle_20261128_032529.jsonl](../battle_logs/battle_20261128_032529.jsonl) | `54/54`, `20/20` | `0.000477% -> 0.000005%` | `0.001390% -> 0.000021%` | `dot_diff=+0.00` |
| `30326042` | [battle_20261203_030952.jsonl](../battle_logs/battle_20261203_030952.jsonl) | `44/44`, `20/20` | `0.000921% -> 0.000004%` | `0.001474% -> 0.000004%` | 含回填偏差修复 |

### 2.3 Milestone 1B（Batch 1）：机械占位转正、14 个高频机械算子、5 个目标选择器与诊断工具

1. **诊断与覆盖率审计工具增强**
   - [scripts/inspect_ability.py](../scripts/inspect_ability.py)：新增 `--node-type <TypeName>`，复用缓存索引秒查任意 `$type` 出现次数、字段键并集与样本节点。
   - [simulator/vm/audit_vm_coverage.py](../simulator/vm/audit_vm_coverage.py)：将 11 个已/新实现的非 Task 目标选择器纳入 `STRUCTURAL_DATA_TYPES`，支持 `--domain` / `--top` 过滤。
2. **5 个高频目标选择器与 `ParamEntity` 作用域栈**
   - [simulator/vm/target_alias.py](../simulator/vm/target_alias.py) & [simulator/vm/executor.py](../simulator/vm/executor.py)：新增 `param_entity_stack`（嵌套筛选保持外层 `ParamEntity`）、`_is_unselectable_for_ctx` 识别 `is_departed`，新增 `TargetFetchMonsterByID`、`TargetFetchParamEntityByIndex`、`TargetMapAllTeamMember`、`TargetMapDynamicEntityParam`、`TargetMapActionBarAdjoinEntityList`，泛化 `TargetFetchRelationGroupMember`，修复 `TargetFilterAliveState` 的 `Mask_DiedButNotDispose` 判定，并将 `TargetFetchUniqueNameEntity` 移出 `IGNORED_MECHANICAL_TASK_STUBS`。
3. **微内核冻结与 ModifierEngine 卸载回退基建**
   - [simulator/core.py](../simulator/core.py)：新增 `_is_action_bar_frozen`（覆盖 `_target_action_delay_locked` 与 `is_departed`），在 `_scan_due_turns`、`advance_clock`、`peek_landing_av`、`peek_next_actor`、`advance_to_next_turn` 中统一冻结并保护全冻结空候选边界。
   - [simulator/vm/runtime.py](../simulator/vm/runtime.py)：新增 `relation_groups`（含 `HPShare` 共享映射）、`triggered_custom_strings`、`action_delay_links`。
   - [simulator/vm/modifier_engine.py](../simulator/vm/modifier_engine.py)：新增 `stacked_status_resistance`、`_attached_departed*`、`_attached_blocked_commands`，实现 `recompute_entity_debuff_resist` 与 `recompute_entity_blocked_commands`，并在 `destroy_modifier` / `destroy_all_for_entity` 中精确回退及清理链接。
4. **14 个机械 Task 算子转正与占位表收敛**
   - [simulator/vm/ops/modifier_ops.py](../simulator/vm/ops/modifier_ops.py)：实现 `StackStatusResistance`（在 `_op_add_modifier` 按 `BehaviorFlagList` 接入 `debuff_resist` 命中/免疫）、`AttachEntityDeparted`、`LockTargetActionDelay`、`SetEntityRelationGroup`、`RemoveEntityFromRelationGroup`、`SwitchByCommandType`、`SetupActionDelayLink`（公共 `_place_entity_near_target` 与 `_sync_action_delay_links`）。
   - [simulator/vm/ops/combat_ops.py](../simulator/vm/ops/combat_ops.py)：`_execute_modify_sp` / `_execute_modify_sp_new` 校验 `_blocked_command_types`（`ModifySP`）并尊重 `IgnoreBlock=True`。
   - [simulator/vm/ops/stage_ops.py](../simulator/vm/ops/stage_ops.py) & [dynamic_ops.py](../simulator/vm/ops/dynamic_ops.py) & [predicates.py](../simulator/vm/ops/predicates.py)：实现 `SetStanceCount`、`TriggerBreak`、`AddWeakness`（含 `ResistanceDeltaValue`）、`RemoveStageAbilityByName`、`TriggerCustomString`、`SetDynamicValueByTotalHPFromMonsterID`；泛化 `ByTargetRelationGroupMemberType` 与 `ByRelationGroupType`。
   - [simulator/vm/loader.py](../simulator/vm/loader.py)、[stage_prunable_types.py](../simulator/vm/stage_prunable_types.py)、[executor.py](../simulator/vm/executor.py)：`ToggleSpecialSkillMark` 归入 `STAGE_PRUNABLE_META_SCORING_TYPES`；新增 `TriggerAnimStateWithMove` 运行时执行并向 `TaskExecutor._TASK_DISPATCH` 注册全部 14 个新算子；`IGNORED_MECHANICAL_TASK_STUBS` 由 `16` 项缩减至 `5` 项（`SetMonsterEnergyBarState`、`ChangeCharacterRowData`、`CharacterChangePhase`、`SummonPartner`、`StackCrazyAIBehavior`）。
   - [simulator/vm/test_vm_opcode_semantics.py](../simulator/vm/test_vm_opcode_semantics.py)：新增 `test_milestone_1b_target_selectors_and_param_stack` 与 `test_milestone_1b_mechanical_opcodes_and_unwinds`。

---

## 3. 全仓实测验证快照（2026-12-06）

- **VM 静态覆盖率审计**（`python -m simulator.vm.audit_vm_coverage`）：
  - 已注册 Task 节点数：**`220`**（由 `208` 提升） | 已注册 Predicate 节点数：**`177`** | 可裁剪表现节点数：**`284`** | 未支持 OpCode：**`0`** | 缺失 Predicate：**`0`**
  - 各领域 Task 实例覆盖率：`BattleEvent 98.6% (266/357)`、`Monster 98.5% (328/462)`、`5StarAvatar 99.0% (130/155)`、`5StarLightCone 100.0% (39/39)`、`RelicSet 100.0% (20/20)`
- **全量 23 份实机日志回归矩阵**（`python scripts/regression_matrix.py --serial`）：
  - **`23/23 logs PASS`**（11 个测试套件，**`0 regressions`**，`wall=63.24s`）
  - 全部 23 份日志统一满足：`total_err <= 0.000008%`、`max_turn_err <= 0.000072%`、`hit_mismatches == 0`、`sp_granted == 0`、`ult_energy_granted == 0.0`，全量用例容差 `<= 1e-6`（`0.0001%`）。
- **全量快速 + 慢速 Pytest 回归**（`python -m pytest -m "slow or not slow" -v`）：
  - **`180 passed, 43 subtests passed in 87.64s`**（退出码 `0`）。

---

## 4. 下一步待推进清单

1. **Milestone 1C（收尾剩余机械占位与混淆 `$type`）**：
   - 转正/梳理剩余 5 项 `IGNORED_MECHANICAL_TASK_STUBS`（`CharacterChangePhase`、`SummonPartner`、`SetMonsterEnergyBarState`、`ChangeCharacterRowData`、`StackCrazyAIBehavior`）以及高频怪物节点 `ConstructBodyPart`（45 次）；
   - 对 `IGNORED_OBFUSCATED_TASK_STUBS` 及高频混淆 `$type`（如 `PBEMMHIOJBO`、`NKLOMENKLHK` 等）完成定性与归位。
2. **Milestone 1D（架构解耦与 P2 Backlog）**：
   - 解耦阿哈 / 欢愉 `BattleEvent` 历史旁路逻辑；
   - 核实并清理 `simulator/lifecycle.py` 纯插队帧拆分及历史预留未使用状态字段。
3. **Milestone 2（空白机制短探测实机对齐）**：
   - 使用 1–3 回合 Veritas V2 短探测日志对账存护护盾/反击、强控状态（冻结/纠缠/禁锢与递增抗性）及离场/领域机制。
4. **Milestone 3 & 4（无日志自由仿真与 IR 热路径加速）**：
   - **Milestone 3**：利用 23 份日志 `pre_battle_team` 反向校准无日志面板构建器（[simulator/db/calculator.py](../simulator/db/calculator.py)），构建条件策略/排轴 DSL 与期望值/可控种子 Monte-Carlo 接口；
   - **Milestone 4**：将 [simulator/vm/ir_compiler.py](../simulator/vm/ir_compiler.py) 接入 `TaskExecutor` 热路径以支持高通量采样与自动搜轴。
