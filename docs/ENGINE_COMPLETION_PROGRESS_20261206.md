# 引擎补全里程碑与全量归零进度台账（2026-12-06）

- **Updated**: 2026-12-07 19:05 (Asia/Tokyo)
- **Branch**: `dev` (Milestone 3 + Milestone 4 搜轴核心 landed on top of `6a7c968`)
- **Status**: **Milestone 1A ~ Milestone 2**、**Milestone 3（面板校准溯源、无日志自由策略仿真、10 大终结技窗口、交互式手操与受击敏感度）** 与 **Milestone 4 阶段一（声明式 `RotationPlan` 与多路搜轴引擎核心）** 已落地；**Milestone 5（Web 排轴工作台 + B站 Toy 静态适配 + 本地/LLM 双模优化）** 架构与落地方案已定稿待开工；全仓 **26/26** 份实机黄金日志保持 **`< 0.0001%` (`1e-6`) 全量归零**（`0 regressions, 0 changed rows`）且 `ult_energy_granted == 0.0`。

---

## 1. 里程碑总览

| 阶段 | 状态 | 核心目标与关键成果 |
| :--- | :--- | :--- |
| **Milestone 1A** | **已完成** | 修复 Deathrattle-limbo `ForceKill` 延迟击杀回能漏派发（`420584` `ult_e`: `32.36 -> 0.00`）；全量 23 份黄金日志强制启用 `check_ult_energy=True` |
| **Milestone 1A+** | **已完成** | 基于原生 Veritas 实机数据验证并内核化击破特攻 `0.1%` 对称吸附规则，最后 3 份击破队日志（`30326042` / `30511012` / `30511021`）全部收敛至 `< 0.0001%`（`1e-6`） |
| **Milestone 1B (Batch 1)** | **已完成** | 转正 14 个机械 VM 算子 + 5 个高频目标选择器 + `ParamEntity` 作用域栈 + 微内核冻结/卸载回退基建 + `--node-type` 诊断工具，`IGNORED_MECHANICAL_TASK_STUBS` 由 `16` 缩减至 `5` |
| **Milestone 1C (Batch 1)** | **已完成** | 五项 `IGNORED_MECHANICAL_TASK_STUBS` 全部清空并定性归位，`StackCrazyAIBehavior` 转正为真实执行器，混淆 `$type` 收敛为 `26` 项显式未定性，审计真覆盖率纠偏、`inspect_ability --include-pruned` |
| **Milestone 1C (Batch 2)** | **已完成** | 转正最后 2 项显式机械缺口（`ChangeCharacterRowData` per-entity 技能行覆盖表 + `ConstructBodyPart` 身体部件实体与 `PartEntity{n}`/`AllPartEntity`/`TargetMapPartEntity`）；`MECHANICAL_GAP_TASK_TYPES` 归零为 `{}` |
| **Milestone 1D** | **已完成** | 摘除 `DataDrivenStageDirector` / `StageOpsMixin` / `replay.py` 历史阿哈旁路方法并将 V2 回放期 `Elation_00_Skill41` 先知隔离进 Layer 4；`StateBridge` 统一切换读取 `VMRuntime` 实况；`AbilityFrameSpec` 新增 `emit_before_action` |
| **Milestone 1D-2** | **已完成** | 8 份非欢愉队阿哈日志（`Skill41`）全面迁移至 `AhaTurnDriver` + 官方 VM 原生执行（`8/8` 与全仓 `26/26` 均 `< 1e-6`），彻底删除退役 `aha_replay.py`（`AhaReplayOracle`） |
| **Milestone 1C 延伸** | **按需推进** | 26 项 `UNRESOLVED_OBFUSCATED_TASK_TYPES` 实机取证及 VersusBar / EvolveBuild 战场模式算子（待对应实机日志） |
| **Milestone 2** | **已完成** | 存护护盾/反击、强控状态（冻结/纠缠/禁锢/控制抗性递推）、离场/领域等空白机制 1–3 回合 Veritas V2 短探测实机对齐 |
| **Milestone 3** | **已完成** | 两阶段面板计算/来源溯源与官方 `MaxLevel` 突破推导、`V2LogRoster` 自由建队、`CritMode`/隔离 `FreeRunRNG`、`StateBridge` 条件策略 DSL、10 大终结技插队窗口、逐步交互手操（`-i`）、受击敏感度分析与 CRN A/B / Monte-Carlo 仿真 |
| **Milestone 4** | **阶段一完成（搜轴引擎落地，IR 热路径待接）** | 已落地声明式 `RotationPlan` / `PlanLock` / `PlanController`、`score_only` + `early_stop_av` 早停热路径、轮次优先字典序评分与多路探索/交错精炼/锚点极简裁剪 `RotationSearcher`；`ir_compiler.py` 接入 `TaskExecutor` 热路径待续 |
| **Milestone 5** | **规划已定档，待开工** | Web 排轴工作台与 B站 Toy 适配（`Vite + React + TS` 纯静态前端 + `Python FastAPI` 引擎后端，支持纯前端离线日志解析/角色卡/导轴 + 后端官方 VM 对账/纯本地搜轴/可选 OpenAI 兼容 & Ollama LLM 混合优化 + JSON/MD/CSV 轴文件导出） |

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

### 2.4 Milestone 1C（Batch 1）：五项占位定性归位与混淆 `$type` 清理

- **新增定性唯一事实源**：[simulator/vm/node_classification.py](../simulator/vm/node_classification.py) 引入 `NodeCategory`（`MECHANICAL_DISPATCH` / `TARGET_SELECTOR` / `PRESENTATION` / `MECHANICAL_GAP` / `UNRESOLVED_OBFUSCATED` / `UNKNOWN`）、`classify_task_type()`、`MECHANICAL_GAP_TASK_TYPES`、`UNRESOLVED_OBFUSCATED_TASK_TYPES`、`KNOWN_NOOP_TASK_TYPES`（仅含运行时允许跳过的 `UNRESOLVED_OBFUSCATED_TASK_TYPES`）与 `DOCUMENTED_UNIMPLEMENTED_TASK_TYPES`（`MECHANICAL_GAP` ∪ `UNRESOLVED_OBFUSCATED`），把匿名占位符替换为「带证据理由」的显式分类。
- **五项 `IGNORED_MECHANICAL_TASK_STUBS` 全部清空**（`executor.IGNORED_MECHANICAL_TASK_STUBS == set()`）：
  1. `CharacterChangePhase` → **纯表现**：仅携带 `PhaseAnimConfig`（`StandBy` / `Hit` / `HitH` / `ModifierBehaviorVisuals`）模型动画集；机械阶段推进由已注册的 `SetMonsterPhase` 承担，两者在官方配置中并存。
  2. `SetMonsterEnergyBarState` → **纯表现**：仅 `IconPath` / `PrefabPath` / 颜色 / 点数样式 / `ClickConfig`；全仓 `ConfigAbility` 中**不存在任何 `By*` 谓词读取能量条状态**，且与已裁剪的 `SetEnergyBarState` / `SetSummonerEnergyBarState` 同族。
  3. `StackCrazyAIBehavior` → **已转正为真实机械执行器**：全仓 3 处调用（`Avatar_Mydeimos_00` / `Avatar_Gilgamesh_00` / `Avatar_SilverWolf999_00`）代表狂乱/失控状态下的技能限制元信息（`CrazyAIBehaviorPriority` / `ValidTypes`）；不可在加载期裁剪删除，已实现 `_op_stack_crazy_ai_behavior` 写入 `VMModifierInstance._attached_crazy_ai_behaviors` 并在 `destroy_modifier` 自动重算回退，保留给 Milestone 2/3（强控与无日志自由排轴）使用。
  4. `SummonPartner` → **非战斗实体**：`ConfigPath` 指向 `CharacterConfig` / `ServantConfig`，其 `AbilityList` / `SkillAbilityList` 均为空且无任何战斗属性与技能逻辑（如 `Avatar_Svarog_00_Config` 仅保留空壳 `SkillList` 槽位）；全仓 `TargetFetchPartner` 消费点仅为 `SetCharacterAnimFollow` / `TriggerAnimState`（纯表现跟随）。
  5. `ChangeCharacterRowData` → **机械缺口（`strict=True` 保持 fail-fast）**：运行时改写目标技能行 `SPNeedSet` / `ParamList[i]`，确属机械语义；因需「per-entity 技能行覆盖表 + 已播撒 `SkillParam` 动态变量同步重播 + 五处 `SkillParam` 读取点改造」而未实现，转入 `MECHANICAL_GAP_TASK_TYPES` 显式留痕，且在 `strict=True` 命中时仍抛出 `NotImplementedError`（仅 `strict=False` 跳过）。
- **`ConstructBodyPart` 显式留痕（`strict=True` 保持 fail-fast）**：官方语义为按 `PartEntity{n}_MonsterID` 构造部件实体（`AddModifier(TargetAlias=PartEntity1)` 紧随其后），并以 `TeamLocationOffset` 排入敌方阵型；配套 `ByIsBodyPart` / `ByIsBodyPartOwner` 谓词已实现，但 `PartEntity{n}` 别名解析与按裸 `MonsterID` 迭代蓝图构造尚未接入，故转入 `MECHANICAL_GAP_TASK_TYPES` 并在 `strict=True` 命中时抛出 `NotImplementedError`。
- **混淆 `$type` 定性与归位**：
  - **去重**：8 个与 `_CORE_PRUNABLE_PRESENTATION_TYPES` 重复的条目移出占位表（`CAJDCGPFPBA` / `MMBPCMGMMIH` / `MFHGBPDJJPE` / `CGHBOOLNOOJ` / `LLFEHBKEFDM` / `MJAPKPPJNLF` / `FCCIDFIMONC` / `PHJFJAOILHD`）。
  - **定性迁入表现层**：`PBEMMHIOJBO`（`ECNKCCNJNPJ` 为动画状态名）、`OFNAKNBLMHH`（`ANKBAKDHDJD` 为血条可见域 `AllExceptBossBar`）、`OHONOHOIOJA`（预览技能标签 `["Attack"]` / `["Buff"]`）、`NGLKHNKNBDC`（`Skill04_UIPos` UI 锚点，旧表内）、`BALFAPGPFGA`（仅出现于 `Avatar_SilverWolf999_00_Ability.json`，`GMDBHJKEAEI` 读取 `#CL_UI_Skill11_ItemIndex` / `hash=-1611899071` 客户端 UI 索引，旧表内）。
  - **收敛**：原 `IGNORED_OBFUSCATED_TASK_STUBS` 共 `36` 项，移出 8 项重复 + 2 项旧表内定性表现节点（`BALFAPGPFGA` / `NGLKHNKNBDC`；另 3 项原不在旧表内）后，现 `UNRESOLVED_OBFUSCATED_TASK_TYPES` 收敛为 `26` 项显式未定性，且与已注册执行器、表现层裁剪表、`MECHANICAL_GAP_TASK_TYPES` 严格互斥。
  - **数学证伪留痕**：`NKLOMENKLHK` 字段结构与 `DFDELJOIGBJ(SetDynamicBoolFlag)` 同构（`TargetType` + `DynamicKey` + 可选布尔位），但按「置 1」执行会使已验证的 [battle_20261027_012050](../battle_logs/battle_20261027_012050.jsonl)（火花 Sparxie 欢愉轴）在 `av=66.21` 产生 `+2.258507%` 偏差；按「事不过二 / 严禁盲猜」原则回退为未定性留痕，并在 `executor.py` 与注册表注释中固化该反例，避免重复试错。
- **审计口径纠偏与诊断工具增强**（[simulator/vm/audit_vm_coverage.py](../simulator/vm/audit_vm_coverage.py)、[scripts/inspect_ability.py](../scripts/inspect_ability.py)）：
  - 不再把 `STAGE_MECHANICAL_TASK_TYPES` 与 `KNOWN_OBFUSCATED_OPS` 直接计为「已支持」——只有**真正注册执行器**、或属于**目标选择器/数据结构**的节点才计入覆盖率；混淆 `$type` 的完整名仅在裸名已注册执行器时视为覆盖（`GFODFDCBFJF` 因此被如实暴露）。
  - Markdown 主表恢复以**真实覆盖率** `task_occurrence_coverage`（`已实现 + 已裁剪`，不含未实现缺口/未定性混淆）与「唯一类型」列保持同口径，同时单列 `已登记缺口/未定性 (次/类)` 并标注 `[机械缺口]` / `[未定性混淆]`，禁止再把未知节点塞进忽略表。
  - `STRUCTURAL_DATA_TYPES` 补齐 `TaskConfig` / `ParabolaProjectileData` / `TurnInsertAbilityConditionBase` / `AudienceGroupMemberInfo` / `DawnsEye*UIConfig` / `Battle*QTEConfig`。
  - 加载期裁剪表新增 [MILESTONE_1C_PRESENTATION_TYPES](../simulator/vm/loader.py)（逐条附定性依据，含修正 `MuteMonsterLastKill` 为屏蔽终结一击慢动作演出），`SetMonsterEnergyBarState` 同步移出 `STAGE_MECHANICAL_TASK_TYPES`。
  - `scripts/inspect_ability.py --node-type` 新增 `--include-pruned` 开关，可绕过加载期裁剪缓存直接扫描原始 `ConfigAbility` JSON（便于复审已裁剪节点）。
- **实测对比**：

| 指标 | 1C 前 | 1C 后 | 说明 |
| :--- | :---: | :---: | :--- |
| 已注册 Task 节点 | `220` | `213` | 剔除 4 项 Versus/EvolveBuild 虚记 + `SetMonsterEnergyBarState` + `GFODFDCBFJF` 等，并转正 `StackCrazyAIBehavior` |
| 可裁剪表现节点 | `284` | `345` | 新增 1C 表现层批次（不含 `StackCrazyAIBehavior`） |
| `BattleEvent` 真覆盖率 | `98.6%` | `94.5%` | **口径纠偏**：暴露此前被虚记的 `SetDynamicValueByVersusBar`(818) / `ModifyVersusBarProperty`(532) 等；另登记未定性 `7/3`（次/类） |
| `Monster` 真覆盖率 | `98.5%` | `99.6%` | `CharacterChangePhase`(556) 等纯表现归位；另单列已登记缺口/未定性 `97/8`（含 `ConstructBodyPart` 45 次） |
| `5StarAvatar` 真覆盖率 | `99.0%` | `99.3%` | `SummonPartner`(11) / `CharacterChangePhase`(12) 归位 + `StackCrazyAIBehavior`(3) 转正；另单列缺口/未定性 `21/6` |
| 23 份黄金日志 | `23/23 PASS` | `23/23 PASS` | **零行为变更**（`0 regressions`） |

- **测试**：[simulator/vm/test_vm_opcode_semantics.py](../simulator/vm/test_vm_opcode_semantics.py)、[test_stage_runner.py](../simulator/vm/test_stage_runner.py) 与 [test_audit_vm_coverage.py](../simulator/vm/test_audit_vm_coverage.py) 覆盖全集合严格互斥、`StackCrazyAIBehavior` 执行与销毁回退、`MECHANICAL_GAP` 在 `strict=True` 下 fail-fast（`strict=False` 跳过）、审计双口径表头与关系约束。

### 2.5 Milestone 1C（Batch 2）：显式机械缺口清零（`ChangeCharacterRowData` & `ConstructBodyPart`）

1. **`ChangeCharacterRowData` 技能行动态覆盖转正**
   - [simulator/vm/runtime.py](../simulator/vm/runtime.py)：新增 `character_row_sp_need_overrides`、`skill_row_sp_need_overrides`、`skill_row_param_overrides`、`get_skill_param_override()`、`get_skill_sp_need_override()`、`_sync_skill_param_dynamics()` 与 `apply_character_row_data_override()`，在 `register_character` 阶段自动叠加技能行覆盖；同步更新实体（含 `max_special_sp`）`max_energy`、`SkillParam` 动态值及已召唤忆灵/怪物动态哈希。
   - [simulator/vm/ops/modifier_ops.py](../simulator/vm/ops/modifier_ops.py)：实现 `_op_change_character_row_data`（按官方 1-based `Skills[].ParamList` 键 `"1"->0`, `"5"->4` 映射索引与 `SPNeedSet`），并在 `_op_add_battle_extra_property_addition` 重算技能等级时保留/叠加 `get_skill_param_override`。
   - [simulator/vm/ops/dynamic_ops.py](../simulator/vm/ops/dynamic_ops.py) & [simulator/vm/ops/turn_ops.py](../simulator/vm/ops/turn_ops.py)：在 `_op_set_dynamic_value_by_skill_property`（`SPNeed`）与 `turn_ops.py` 全部 3 处 `BattleEvent` / `AttachAvatarChange` `SkillParam` 读取点统一叠加行覆盖。
2. **`ConstructBodyPart` 身体部件实体构造与全链路目标映射转正**
   - [simulator/vm/runtime.py](../simulator/vm/runtime.py) & [simulator/vm/target_alias.py](../simulator/vm/target_alias.py)：新增 `body_parts_by_owner` / `body_part_names_by_owner` / `register_body_part()` / `get_body_part()`；在 `resolve_target_alias` 实现 `AllPartEntity`、`CasterPartEntityList` 与 `PartEntity<n>`（支持 `PartEntity0` 映射至宿主，及部件自身作为施法者时解包宿主）。
   - [simulator/vm/stage_runner.py](../simulator/vm/stage_runner.py)、[stage_director.py](../simulator/vm/stage_director.py) & [ops/stage_ops.py](../simulator/vm/ops/stage_ops.py)：新增 `StageRunner.insert_relative_to_owner`（按 `TeamLocationOffset` 维持 `-3, -2, -1 < owner <= +1` 单调阵型顺序）、`execute_construct_body_part()`、导演公共激活路径 `_activate_spawned_enemies` / `construct_body_part()`（确保部件入场被动执行前完成 `register_body_part` 注册）及通用算子 `_op_construct_body_part`。
   - [simulator/vm/executor.py](../simulator/vm/executor.py)、[audit_vm_coverage.py](../simulator/vm/audit_vm_coverage.py) & [node_classification.py](../simulator/vm/node_classification.py)：在 `TargetSequence` 接入 `RPG.GameCore.TargetMapPartEntity`，向 `_TASK_DISPATCH` 注册 `ChangeCharacterRowData` 与 `ConstructBodyPart`，`TargetMapPartEntity` 纳入 `STRUCTURAL_DATA_TYPES`，`MECHANICAL_GAP_TASK_TYPES` 清空为 **`{}`**（保留空表与 `strict=True` fail-fast 门禁）。
- **测试**：[simulator/vm/test_vm_opcode_semantics.py](../simulator/vm/test_vm_opcode_semantics.py) 新增 `test_milestone_1c_batch2_change_character_row_data_and_construct_body_part`，验证 `SPNeedSet`、`ParamList["5"]`、`AddBattleExtraPropertyAddition` 重算保真、`ConstructBodyPart`、`PartEntity0/1/2/3`、`AllPartEntity`、`TargetMapPartEntity`、`AllPartEntity.RemovePartReplaceWithOwner` 与敌方阵型顺序。

### 2.6 Milestone 1D：Layer 2 阿哈旁路隔离解耦、`StateBridge` 实况读取与纯插队帧边界

1. **Layer 2 (`DataDrivenStageDirector`) 摘除历史阿哈旁路，回放先知下沉 Layer 4**：
   - [simulator/vm/reconcile/aha_replay.py](../simulator/vm/reconcile/aha_replay.py)（新增）& [auto_rng.py](../simulator/vm/reconcile/auto_rng.py)：将非欢愉队 V2 日志中的 `BattleEventAbility_Elation_00_Skill41` 回放先知（敌方扣血、Lv.95 DEF 伴生微伤回能与 `OnListenBeforeTurnPhase1End`/`OnListenTurnEnd` 冲刷）完整收敛进 Layer 4 `AhaReplayOracle(sim, meta)`，通过 `sim._replay_interrupt_oracle` 通用中断点接口驱动（8 份相关黄金日志零误差复现）。
   - [simulator/vm/stage_director.py](../simulator/vm/stage_director.py)、[ops/stage_ops.py](../simulator/vm/ops/stage_ops.py) & [golden/replay.py](../simulator/golden/replay.py)：彻底删除 `apply_aha_hp_damage`、`apply_aha_ally_chip_hit`、`flush_ally_talent_heals`、`aha_special_damage`、`_pending_aha_turn`、`_published_aha_turn_avs`、`laugh_points`、`_check_aha_special_damage_events`、`mark_interrupt_av_checked` 等遗留旁路状态与调用；`_check_cycle_aha_extra_turn` 改读 live `vm_runtime.elation_points`。
2. **`StateBridge` 实时可读性统一**：
   - [simulator/vm/state_bridge.py](../simulator/vm/state_bridge.py)：修复 `get_stage_snapshot()`（含 `runner is not None` 与 `director is not None` 双分支）及 `get_resource(..., "elation_points" / "laugh_points")`，统一从 `vm_runtime.elation_points` / `in_elation_time` 读取真实运行时状态。
3. **统一动作帧纯插队控制**：
   - [simulator/lifecycle.py](../simulator/lifecycle.py#L72-L1095)：`AbilityFrameSpec` 新增 `emit_before_action: Optional[bool] = None`，允许 `emit_insert_start=True` 的纯插队帧按需跳过 `OnBeforeAction` 派发。
- **测试**：[simulator/vm/test_stage_runner.py](../simulator/vm/test_stage_runner.py) 新增 `test_stage_director_decoupled_from_legacy_aha_bypass_and_state_bridge_reads_vm`，[simulator/test_kernel_lifecycle.py](../simulator/test_kernel_lifecycle.py) 新增 `test_pure_insert_frame_can_skip_on_before_action`。

### 2.7 Milestone 2：空白机制短探测实机对齐（3 组探测日志全量归零）

在关卡 `30511012` 新增 3 组定向 Veritas V2 短探测实机对账日志，全部达成 `< 0.0001%`（`1e-6`）零误差：

| 探测日志 | 配队 | 验证空白机制 | `total_err` | `max_turn_err` | `turn` | `ult` | `hits` |
|---|---|---|---:|---:|---:|---:|---:|
| `20261207_044913` | `符玄 + 云璃 + 杰帕德` | 存护承伤/穷观阵、受击反击、冻结与效果抵抗、多目标受击对齐 | `0.000004%` | `0.000005%` | `8/8` | `1/1` | `0` |
| `20261207_045350` | `银狼(增强) + 瓦尔特(增强) + 丹恒•腾荒` | 角色增强版档案（`enhanced_id=1`）、禁锢推条、护盾与秘技触发光锥 | `0.000000%` | `0.000004%` | `31/31` | `13/13` | `0` |
| `20261207_045951` | `貊泽 + 遐蝶 + 风堇 + 星期日` | 离场状态/追击、忆灵别名与领域光环、`HealBase` 回血池与低速暴击面板 | `0.000005%` | `0.000005%` | `9/9` | `4/4` | `0` |

核心通用基础设施与边界修复：
- **增强角色与战前秘技规则**：完整打通 `enhanced_id` 档案解析、秘技 `NoWeakness` / `IgnoreWeakness` 入场规则及全队秘技光锥/遗器触发时序（[simulator/vm/runtime.py](../simulator/vm/runtime.py)、[simulator/vm/stage_director.py](../simulator/vm/stage_director.py)）。
- **Pre-tech 引导与跨组回归隔离**：
  - [simulator/vm/modifier_engine.py](../simulator/vm/modifier_engine.py)：`OnListenCharacterCreate` 在 `dispatch_event` / `dispatch_event_to_modifiers` 中过滤 `mod.owner_id == param_entity_id`，消除 `MRelic_312_Main` 等对装备者自身的误触发，同时保留跨角色及忆灵召唤创建监听（`MAvatar_Castorice_00_Passive`、`MRelic_124_Sub`）。
  - [simulator/vm/stage_director.py](../simulator/vm/stage_director.py)：`sync_spawned_entities` 与 `_activate_spawned_enemies` 在战前召唤/部件构造阶段同步补发 `attach_halos_to_new_entity()` 与满血同步。
  - [simulator/vm/ops/modifier_ops.py](../simulator/vm/ops/modifier_ops.py)：`ModifyActionDelay` 群体部分拉条 `_sort_newly_ready_batch()` 按 `pre_rq_rank` 保留既有队首就绪顺位，同时维持 `100%` 满拉条 LIFO 规则。
- **测试**：[simulator/vm/test_vm_30511012_alignment.py](../simulator/vm/test_vm_30511012_alignment.py) 覆盖全部 3 组探测日志；[simulator/vm/test_vm_opcode_semantics.py](../simulator/vm/test_vm_opcode_semantics.py) 补充上述算子、预热隔离与拉条排序单测。

### 2.8 Milestone 1D-2：阿哈 Skill41 原生 VM 化与 AhaReplayOracle 退役

1. **原生 `BattleEventAbility_Elation_00_Skill41` 驱动替代手写结算**：
   - [simulator/vm/reconcile/aha_native.py](../simulator/vm/reconcile/aha_native.py)（新增）：`AhaTurnDriver` 接管回放期阿哈行动时点与 10 跳弹射真值（仅通过 `RandomConfig` / `ally_retarget_provider` / `enemy_retarget_provider` 提供分支与目标），所有伤害、护盾吸收、受击回能、`ElationTime_IsNoConsume` 与回合收口均在官方 VM 内原生结算；单敌不进 Retarget 回调时由 `_rc_provider` 直接推进游标，仅对 `cycle >= 1` 周期额外回合覆盖 `20` 笑点并注入 `ElationTime_IsNoConsume=1.0`，驱动补建的 `BattleEvent_70001` 移出自然行动条。
   - [simulator/lifecycle.py](../simulator/lifecycle.py)：`AbilityFrameSpec` 新增 `frame_end_callback`，将 `OnListenBeforeTurnPhase1End` 放入动作帧结束钩子前结算。
   - [simulator/vm/reconcile/models.py](../simulator/vm/reconcile/models.py)、[metadata_trackers.py](../simulator/vm/reconcile/metadata_trackers.py) & [metadata.py](../simulator/vm/reconcile/metadata.py)：`AhaTurnRecord` 新增 `bounce_seq` / `resolved_bounces`，按事件时间顺序区分我方本体掉血、忆灵/护盾目标、`Skill41` 零微伤回合、满能量封顶增量与 10 跳上限，消除 `round(av, 2)` 冲突。
   - 删除 `simulator/vm/reconcile/aha_replay.py`（`AhaReplayOracle` 正式退役），详细复盘见 [MILESTONE_1D2_FINDINGS_20261207.md](./MILESTONE_1D2_FINDINGS_20261207.md)。
- **验证与测试**：[simulator/vm/test_reconcile_generator.py](../simulator/vm/test_reconcile_generator.py) 新增 3 项单测；8 份阿哈日志与全量 26 份实机日志回归矩阵 **`26/26 PASS`**（`0 regressions, 0 changed rows`），快速回归 `164 passed`（全量慢速 `pytest -m "slow or not slow"` 本轮按要求跳过）。

### 2.9 Milestone 3：无日志自由仿真、两阶段面板溯源、10 大终结技窗口与交互手操

1. **面板构建器校准、两阶段公式与来源溯源**（[simulator/db/](../simulator/db/calculator.py)）：
   - [simulator/db/tables.py](../simulator/db/tables.py)：新增 `infer_min_promotion()` 与 `_resolve_promo_row()`，按官方 `MaxLevel >= level` 精确推导非 80 级角色与光锥的突破档位，透传官方 `BaseAggro` 至 `get_avatar_base_stats()` 与 `DEFAULT_5STAR_STATS`/`DEFAULT_4STAR_STATS`。
   - [simulator/db/models.py](../simulator/db/models.py) & [simulator/db/calculator.py](../simulator/db/calculator.py)：`compute_panel_core()` 改为两阶段聚合（Pass 1 先汇总基础白值增量 `base_hp` / `base_atk` / `base_def` / `base_spd`，Pass 2 再以更新后白值为基数叠加百分比与固定值）；`StatSource` 与 `CharacterPanel.sources` / `view`（`"card"` / `"battle"`）/ `format_sources()` 记录角色白值、基础暴击/暴伤/充能、光锥、行迹、遗器主副词条、套装及仅局内条件增益；将 `conditional_lc_passive` 严格限制在 `lc_path_matched` 命途门禁内且不污染 `EquippedLightCone.passive_stats`（并在 docstring 明确注明带条件的 `view="battle"` 仅用于离线静态预览，严禁传入 VM 战斗实体）。
   - [simulator/db/character_db.py](../simulator/db/character_db.py)、[simulator/protocols.py](../simulator/protocols.py) & [simulator/test_db_calculator.py](../simulator/test_db_calculator.py)：移除硬编码 `promotion=6`，对齐 `elation` 与 `outgoing_healing` 表驱动口径，补全 `14` 项计算器单测（`23 subtests`）。
2. **微内核 / VM 自由运行底座扩展**（零角色硬编码）：
   - [simulator/entity.py](../simulator/entity.py) & [simulator/vm/factory.py](../simulator/vm/factory.py)：透传 `base_aggro` 属性。
   - [simulator/damage.py](../simulator/damage.py)、[simulator/combat_port.py](../simulator/combat_port.py)、[simulator/vm/ops/combat_ops.py](../simulator/vm/ops/combat_ops.py)、[dynamic_ops.py](../simulator/vm/ops/dynamic_ops.py) & [modifier_ops.py](../simulator/vm/ops/modifier_ops.py)：支持 `CritMode`（`expected` / `sample` / `always` / `never`）及 `Attacker_CriticalChance` / `AttackData_ForceCritical` 单次命中覆盖，全面接入隔离 `sim.rng`。
   - [simulator/lifecycle.py](../simulator/lifecycle.py)、[simulator/core.py](../simulator/core.py) & [simulator/scheduler.py](../simulator/scheduler.py)：扩展 `InterventionHook` / `CallbackInterventionHook`（`decide_turn_action`、`decide_ultimates`、`on_turn_begin` / `has_turn_begin`）；`enqueue_ready_ultimates` / `check_and_cast_ultimates` 与 `scheduler.drain_with_status` 传递并 `try/finally` 保护 `_ult_window` / `_ult_window_actor`，区分 `after_ultimate` / `after_followup` / `after_insert` 插大窗口。
3. **纯无日志自由仿真套件与 CLI**（[simulator/freerun/](../simulator/freerun/__init__.py) + [scripts/simulate_battle.py](../scripts/simulate_battle.py)）：
   - **严格物理隔离**：严禁导入 `simulator.golden`、`simulator.plugins` 或 `simulator.vm.reconcile`（由 `TestFreeRunIsolation.test_zero_log_or_reconcile_imports` 持续守护）。
   - [rng.py](../simulator/freerun/rng.py)：`FreeRunRNG` 挂载独立 `random.Random(seed)`、官方 Aggro 加权选靶、`EnemyTargetEvent` 记录及不破坏 CRN 随机流对齐的 `enemy_retarget_overrides`。
   - [roster.py](../simulator/freerun/roster.py)：`V2LogRoster` 直接消费 V2 `team_pre_battle` 面板，支持不改面板误差下的光锥替换/叠影调整（`apply_light_cone_swap_to_panel`）与词条增量（`stat_deltas`）。
   - [policy.py](../simulator/freerun/policy.py)：基于只读 `StateBridge` 的条件策略与排轴 DSL，完整支持 **`10` 个终结技窗口**（`battle_start` / `wave_start` / `turn_begin` / `after_action` / `after_ultimate` / `after_followup` / `after_insert` / `sub_action_end` / `pre_turn_end` / `turn_end`）及 `in_window` / `turn_actor_is*` / `trigger_actor_is` 谓词。
   - [interactive.py](../simulator/freerun/interactive.py) & [scripts/simulate_battle.py](../scripts/simulate_battle.py)：实现逐步交互式手操控制器 `InteractiveController` 与 `run_interactive_battle`（`-i` / `--interactive`），支持实况 HUD、任意单位 Buff 查看（`m`）、战技/普攻及目标手选（含 SP 检查）、同窗口连大与指纹去重跳过憋大、`auto` 策略接管与 `q` 安全退出。
   - [sensitivity.py](../simulator/freerun/sensitivity.py) & [runner.py](../simulator/freerun/runner.py)：实现 CRN A/B 配装对比（`compare_variants`）、1 词条边际收益（`marginal_substat_analysis`）、Monte-Carlo 分布统计（`run_monte_carlo`）、敌方单次受击改判敏感度与可控种子 MC 出分率（`analyze_hit_sensitivity`，含 `mc_crit_mode` 标注）、`score_only` 跳过时间轴与 `early_stop_av` 早停、`(action_id, target)` 受击去重、耗点战技统计及无限波剩余血量占比计算。

### 2.10 Milestone 4（阶段一）：声明式排轴 Schema 与多路自动搜轴引擎

1. **声明式 Plan Schema 与无相位漂移执行器**（[simulator/freerun/plan.py](../simulator/freerun/plan.py)）：
   - 定义 `ROTATION_PRESETS`、`UltAnchor`（窗口、锚定角色、次序、波次、`hold_never`）、`MemberPlan`（基础循环 + 稀疏 `actions` / `targets` / `ult_targets` / `ult_delays`）、`PlanLock`（前缀锁死前 N 动与前 M 大）与 `RotationPlan`（确定性 `canonical_key()` JSON 哈希键）。
   - `PlanController(PolicyController)`：通过监听 `ActionExecuteEvent` 统计真实终结技施放次数，跳过 `has_pending_ultimate` 避免排队重复累加；回合决策按 1-based 动次取模 `cycle[(t_cnt - 1) % len(cycle)]`（含受控忆灵安全检查），彻底消除稀疏覆写导致的循环相位漂移。
2. **多目标字典序搜轴、交错精炼与极简裁剪**（[simulator/freerun/search.py](../simulator/freerun/search.py)）：
   - `SearchOutcome` / `compare_outcomes()`：按 `通关 > 减员少 > 轮次少（final_cycle）> AV 低（未通看 remaining_hp_share 低）> 总伤高 > 受击少 > 耗点战技少 > 覆写简洁` 严格字典序比较。
   - `RotationSearcher`：支持 `(outcome, early_stop_bound)` 精确边界记忆化缓存、动态 `early_stop_av` 剪枝、`seed + lane * 7919` 多路探索（含 `ult_order` 与带 `actor` 锚点 `UltAnchor` 变异）、跨成员与类别（`actions` / `rotation` / `ult_delays`）双重交错 `refine_plan` 防紧预算饥饿，以及锁定初始锚点 `anchor_out` 的极简裁剪 `simplify_plan` + 因果解释 `BasicReason`。
- **测试**：[simulator/freerun/test_freerun.py](../simulator/freerun/test_freerun.py) 新增 25 项单测（覆盖零日志隔离、V2 配装替换、期望/采样双暴、条件 DSL、10 大终结技窗口、交互手操、两阶段面板溯源、受击敏感度、早停缓存/防漂移裁剪以及 `test_rotation_searcher_real_battle_smoke` 真实关卡端到端搜轴冒烟）。

---

## 3. 全仓实测验证快照（2026-12-07）

- **全量 26 份实机日志回归矩阵**（`python scripts/regression_matrix.py --serial`）：
  - **`26/26 logs PASS`**（11 个测试套件，**`0 regressions, 0 changed rows`**, `wall=45.23s`）
  - 全部 26 份日志统一满足：`total_err <= 0.000008%`、`max_turn_err <= 0.000072%`、`hit_mismatches == 0`、`sp_granted == 0`、`ult_energy_granted == 0.0`，全量用例容差 `<= 1e-6`（`0.0001%`）。
- **Milestone 3 / 4 定向回归集**（`python -m pytest simulator/freerun/test_freerun.py simulator/test_db_calculator.py simulator/test_scheduler_mechanics.py -v`）：
  - **`60 passed, 25 subtests passed in 12.13s`**（退出码 `0`）。
- **全量快速 Pytest 回归**（`python -m pytest -v`）：
  - **`202 passed, 31 deselected, 71 subtests passed in 19.76s`**（含 `TestFreeRunIsolation.test_zero_log_or_reconcile_imports`，退出码 `0`；`31 deselected` 为 `pytest.ini` 默认排除的慢速用例）。
- **VM 静态覆盖率审计基准**（M1D-2 收口基线，`python -m simulator.vm.audit_vm_coverage`）：
  - 已注册 Task 节点数：**`218`** | 已注册 Predicate 节点数：**`178`** | 可裁剪表现节点数：**`347`** | 已登记机械缺口：**`0`** | 未支持 OpCode：**`0`** | 缺失 Predicate：**`0`**。
  - 全量快速 + 慢速 Pytest 回归基线（M1D-2 收口时实测 `python -m pytest -m "slow or not slow" -v`）：`192 passed, 46 subtests passed in 97.60s`。

---

## 4. 下一步待推进清单

1. **Milestone 5：Web 排轴工作台 + B站 Toy 静态适配 + 本地/LLM 双模优化（已定型待开工）**：
   - **技术选型与 B站 Toy 平台约束**：
     - 仓库 `simulator/`（`11 MB`）+ 官方 `data/TurnBasedGameData/`（`2.3 GB`，含 `ExcelOutput` `275 MB` + `Config` `1.1 GB`）无法打包进 B站 Toy 纯静态容器（无后端容器、`index.html <= 1 MB`、总包 `<= 50 MB`、`/toy/<slug>/` 子路径相对引用 + Hash 路由）。
     - 确定采用 **`Vite + React + TypeScript`（`base: './'` + 相对路径 + Hash 路由）纯静态前端** + **`Python FastAPI`（本地已具备 `fastapi` / `uvicorn` / `httpx` / `sse-starlette`）计算后端**。
   - **两级可用架构（兼顾 B站 Toy 零服务器过审与完整 VM 优化体验）**：
     1. **纯前端离线层（上传 B站 Toy 后无服务器直接可用）**：打包从官方表提取的约 `1~2 MB` 轻量中文名索引字典；浏览器端直接解析玩家上传的 V2 `.jsonl` 日志（并可选叠加 `character_db_export.json` 融合补全副词条/行迹），即时渲染 **4 张角色卡**（三分解面板、星魂、光锥、遗器套装与词条、行迹）、**完整还原实机行动轴**，并支持**直接导出原日志轴文件（JSON / Markdown / CSV）**。
     2. **Python FastAPI 引擎层（支持连接自建 HTTPS 后端或玩家本机 `127.0.0.1:8765` 一键引擎）**：解锁官方 VM `< 0.0001%` 精确对账复核、实时交互手操/前缀锁重算预览、以及 **双模式“AI/本地优化”**——
        - **模式 A（纯本地搜轴优化）**：`RotationSearcher` + 多进程并行 `ProcessPoolExecutor` + 瓶颈诊断定向变异（能量溢出/SP 断档/跨波残血），免费离线、100% 官方 VM 实跑零幻觉；
        - **模式 B（本地 VM + LLM 顾问混合优化）**：支持任意 OpenAI 兼容接口（本地 Ollama / DeepSeek / OpenAI），由大模型根据时间线与诊断提出 `RotationPlan` 战略假设，再交由本地 VM 与 `RotationSearcher` 精确验算、局部精炼与极简裁剪；
        - 通过 SSE 实时推送搜轴进度，并排对比 **原轴 vs 优化轴**（高亮改动与 `BasicReason` 因果说明 + [sensitivity.py](../simulator/freerun/sensitivity.py) 受击风险评级），最终**一键导出优化后轴文件（JSON / Markdown / CSV）**。
   - **分步实施计划**：
     - **Step 5A（后端胶水 + 导出器 + 双模接口）**：新增 `simulator/freerun/exporter.py`（JSON/MD/CSV 轴导出）、`server/textmap.py`（官方中文名与前端轻量字典生成）、`server/log_analyzer.py`（V2 日志还原轴 + 角色卡 + 反推基线 `RotationPlan`）、`server/llm_advisor.py` 与 `server/app.py`（`/api/logs/analyze`、`/api/simulate`、`/api/optimize` SSE、`/api/export`），并增强 `RotationSearcher` 支持多进程与进度回调。
     - **Step 5B（前端工作台）**：搭建 `web/`（Vite + React + TS + `base: './'`），实现日志/档案上传、4 张角色卡面板、带 `PlanLock` 前缀锁的可视化行动轴、本地/LLM 双模优化面板、双轴对比视图及轴文件导出。
     - **Step 5C（端到端验证与 B站 Toy 实测）**：完成 `FastAPI TestClient` 全接口测试与 `vite build` 静态子路径运行验证；上传最小 Demo 到 B站 Toy 验证容器下自建 HTTPS 后端的 CSP/CORS 连通性。
2. **Milestone 4（阶段二）：IR 编译执行热路径加速**（性能优化向）：
   - 将 [simulator/vm/ir_compiler.py](../simulator/vm/ir_compiler.py) 接入 `TaskExecutor` 热路径以进一步压低高频采样与大规模搜轴耗时，同时保持 26 份黄金日志零行为漂移。
3. **Milestone 1C 延伸项（待实机证据按需推进）**：
   - 26 项 `UNRESOLVED_OBFUSCATED_TASK_TYPES`：优先从实机日志取证（如 `MBFDBNPKBBM`、`NIDNKHHNCDD`/`OLCFDLCNOHH`），**严禁以字段猜测定性**；
   - VersusBar / EvolveBuild 战场模式算子需先取得对应模式的实机日志再实现。
