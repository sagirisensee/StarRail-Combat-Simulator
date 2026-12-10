# Rust 内核重写架构与分阶段路线图 (`feat/rust-kernel`)

## 1. 实测性能基线（2026-12-09 `cProfile`）

对单场 V2 黄金用例（`1052096` / `battle_20261126_060855.jsonl`，37 回合）热启动剖析：

| 指标 | Python 基线 |
| :--- | :--- |
| 单场 `reconcile_log` 热启动耗时 | **3.95s**（纯模拟+VM 约 **~2.0s**） |
| 单场 Python 函数调用总数 | **14,362,006 次** |
| `dict.get` / `getattr` / `isinstance` | 2.70M / 985K / 846K |
| `TaskExecutor.execute_tasks` | 88,431 次（cum 3.16s） |
| `ModifierEngine.dispatch_event` | 29,298 次（cum 2.69s） |
| `eval_predicate` | 79,891 次（cum 0.43s） |
| `StatusManager.calculate_stat` / `eval_compiled_expr` | 28,276 / 22,000 次 |

**核心结论**：瓶颈不在单个数学函数，而在整条战斗循环内的 AST 遍历、事件派发与状态查询。因此必须采用 **整核下沉（`hsr_kernel` 纯 Rust 内核 + `hsr_py` PyO3 薄接口）**，彻底消除单场战斗循环内的 Python↔Rust FFI 跨越，目标将单场模拟压至 **1–5ms** 并支持 `rayon` 多核并行 rollout。

---

## 2. Crate 结构

```
rust/
├── Cargo.toml          # Workspace（opt-level=3, lto="thin", codegen-units=1）
├── hsr_kernel/         # 纯 Rust 微内核与 VM 执行器（零 Python 依赖）
│   └── src/
│       ├── expr.rs             # [Phase 1 ✅] .NET 32-bit 哈希 & PostfixExpr 零分配求值器
│       ├── priority_table.rs   # [Phase 1 ✅] 官方 PriorityConfig.json 全序轴与核心枚举
│       ├── sp.rs               # [Phase 1 ✅] 战技点池管理
│       ├── damage.rs           # [Phase 1 ✅] 8 大乘区纯函数伤害计算管线
│       ├── status.rs           # [Phase 1 下一步] StatusManager 单账本属性管线
│       ├── scheduler.rs        # [Phase 1 下一步] ActionScheduler 四层队列与三条阶段栅栏
│       └── vm/                 # [Phase 2] ModifierEngine + TargetAlias + TaskExecutor + Ops + TurnSimulator
└── hsr_py/             # PyO3 + maturin Python 扩展绑定（产出 `hsr_kernel` 原生模块）
    ├── Cargo.toml
    ├── pyproject.toml
    └── src/lib.rs
```

---

## 3. 分阶段交付与对齐门禁

- **Phase 0（已完成）**：建立 `feat/rust-kernel` 分支、Cargo Workspace、`maturin` 构建管线与 `.gitignore`。
- **Phase 1（已完成 ✅ — 底层确定性算子与调度内核）**：
  - [x] `expr.rs`（`dotnet_hash` + `CompiledPostfixExpr` 现代/早期字节码 + 全部 11 个内置数学函数）
  - [x] `priority_table.rs`（官方全序优先级表 + `GlobalModifyInsertAbilityPriority` 重映射）
  - [x] `sp.rs`（战技点消耗/恢复/溢出）
  - [x] `damage.rs`（8 大乘区 + 欢愉笑点乘区 + 真实伤害 + 屏障/疲劳）
  - [x] `entity.rs` + `status.rs`（`Entity` / `StatusManager` 单账本动态属性与父子级联闭包移除）
  - [x] `scheduler.rs`（`ActionScheduler` 四层队列 + 常规组循环左移 + 三条阶段栅栏）
  - [x] `hsr_py` PyO3 绑定 + Python↔Rust 差分一致性测试 (`simulator/test_rust_kernel_parity.py`)
- **Phase 2（核心已完成 ✅ — VM 执行器与战斗主循环）**：
  - [x] `vm/ir.rs`（`ConfigAbility` / `Modifiers` 零分配预编译 IR 加载器：`DynamicFloatSpec` / `PostfixExpr` / `StackingType` / `_CallbackList` / `RangeWatchDef` / `SubModifierSpec`）
  - [x] `vm/modifier_engine.rs`（12 种官方 `StackingType`、`*Convert` 防自循环隔离、单账本 `(flat_sum, pct_sum)` 缓存、敌方 `DefenceAddedRatio -> DEF_SHRED`、父子/依赖级联拆除、同回合 `TurnEnd` 跳过、Priority 升序与 `OnAfterAttack`/`OnEnterBattle` 精确回调排序）
  - [x] `vm/target_alias.rs` + `vm/predicates.rs` + `vm/executor.rs`（`TargetAlias`/`TargetType` 复合集合运算与链式点修饰符、`eval_predicate` 含 `Inverse` 与全套热路径谓词、`BattleWorld` + `TaskExecutor` 端到端技能执行与事件回调闭环；实测 1,000 次完整技能+`OnBeforeHitAll`+8 乘区伤害耗时 **6.89ms** / **6.9μs/cast**）
  - [x] `simulator.rs`（纯 Rust `TurnSimulator` 回合调度主循环：精确 AV 跑道推进与同速/同 AV 排序、`ReadyQueue` 拉条插队、大招抢断与 `ActionScheduler` 排空、敌方破韧恢复、多波次切换与 `Clone` 无锁快照；单核实测 500 场 250 AV 多波次完整战斗仅耗时 **38.43ms**，即 **0.077ms/场**、**13,010 场/秒**）
- **Phase 3（进行中 — 全量 Ops/V2 实机归零与 FreeRun 并行化）**：
  - [x] **Part 1 — 长尾 Predicates/Ops/Templates/V2 混淆指令 + Python→Rust 桥接层（已完成 ✅）**：
    - `entity.rs` / `vm/target_alias.rs` / `vm/ir.rs`：扩展实体元数据（`monster_id`/`monster_template_id`/`monster_rank`/`monster_phase`/`max_phase`/`avatar_base_type`/`damage_res`/`locked_hp_thresholds`/`skill_tags`）、`AbilityDef.target_info_type`（`SkillTargetEntityList`）与 `TaskListTemplate` 全局/局部模板加载器。
    - `vm/predicates.rs`：补齐 15 个长尾谓词（含无前缀/有前缀 V2 混淆谓词 `DNILHDGHLGL`、`ByCompareMonsterRank/Phase/ID/TemplateID`、`ByAvatarBaseType`、`ByHasSummonRelation`、`ByHasSkillTag`、`ByTurnOwnerActionPhaseEnd`、`ByCompareStageType` 等）。
    - `vm/executor.rs` / `simulator.rs`：补齐 ~18 个长尾与 V2 混淆 Ops（`FBCGHKLKHJN`/`DIHCJLDIMNA`/`JDOLDFECMPL`/`IJJGPIPMNAE`/`HGHNFLIFOGP`/`LMKKFPJBAFD`、`IncludeTaskListTemplate`/`IncludeGlobalTaskListTemplate`/`TriggerParallelTaskListTemplate`/`TaskTemplateFetchParamSequence`、`DispelStatus`、`LockTargetHP`/`UnlockTargetHP`、`TurnInsertAbility`/`TurnInsertAction`、`ExitBreakState`/`ResetStance`、`SetActionDelay`）；修复 `DamageByAttackProperty` 对 `DamageType` 对象、`ByMaxHP`/`ByDefence`/`BySummonerMaxHP`/`ByElationDamage`、`HitSplitRatio` 与 `Phase01 -> Phase02` 链式 `skill_target_ids` 传递；`BattleWorld.bundle` 改为 `Arc<CompiledAbilityBundle>` 消除 rollout 克隆深拷贝。
    - `simulator/vm/rust_bridge.py`：实现 Python→Rust V2 黄金用例桥接导出器与面板差分验证器；在实机日志 `420564`（`battle_20261124_085116.jsonl`，7 实体 / 83 技能 / 7,599 全局 Modifier / 729 全局模板 / 288 动态变量）上实现 **63/63 基础面板 0 误差对齐**，端到端跑通 `风堇`/`缇宝`/`长夜月`/`长夜`（6 段 `HitSplitRatio`）官方 `ConfigAbility`，单核实测 1,000 场真实 `420564` 150 AV 模拟耗时 **447.76ms**（**0.448ms/场**、**2,233 场/秒**，较 `Arc` 优化前提速 77 倍）。
  - [x] **Part 2 — 进场活体 Modifier 状态同步与实机首击 0 误差对齐（已完成 ✅）**：
    - `vm/modifier_engine.rs` / `hsr_py/src/lib.rs` / `simulator/vm/rust_bridge.py`：新增 `restore_modifier_instance`、`set_entity_runtime_state`、`modifier_count` 与 `verify_live_stat_parity`，支持从 Python 完整同步开局秘技/被动/光锥/遗器/关卡/敌方全部 106 个技能、177 个活体 `VMModifierInstance` 及实体运行态；在 `420564` 上实现 **84/84 实时面板 0 误差对齐**。
    - `vm/executor.rs`：补齐攻击前/命中前/命中后全套生命周期钩子（`OnAttackerPrepareAttackData` / `OnBeforeAttack` / `OnListenBeforeAttack` / `OnAttackerPrepareDamageData` / `OnBeforeHit*` / `OnAfterHit*` / `OnAfterAttack*`）、官方 `ModifyDamageData` 顶层字段协议、受击方 `AllDamageReduce` 与 `AllDamageTypeResistance` 聚合、属性伤按匹配元素条件叠加、`*Convert` 属性读取（`HPConvert` 等）、`SetDynamicValueByProperty` `"Value"` 兼容与作用域写入、`AddModifier` 的 `OnCreate`/`OnStack` 回调与数字哈希键解析、`StackProperty` 的 `"PropertyValue"` 字段解析。
    - 实机验证：`420564` 下 `风堇`（`2588.104090`）、`缇宝`（`6730.487226`）、`长夜月`（`8889.482342`）三名角色普攻首击均与 Python 微内核实现 **IEEE-754 位级一致（相对误差 `0.00000000%`）**。
  - [~] **Part 3 — 链式追击/追加伤害 + `StageRunner`/`MonsterAI` 实机日志全回合归零（进行中）**：
    - [x] **Sub-step 3a（已完成 ✅）**：`GlobalTargetAlias`（`load_global_target_alias_json`）、`TargetShuffle`/`TargetMapTeamFormation`/`TargetMapAllTeamMember`/`TargetMapAttackTargetList`、`Retarget`/`RetargetList`/`LoopTargetList`/`FireProjectile` 系列、`LoopExecuteTaskList.MaxLoopCount` 优先解析、`ByRankActivated` 星魂触发哈希展开（`get_rank_trigger_hashes` + `Rank0N`/`RankN`）、`StageController`/`MuteSpeed` 速度归零与 `SubModifierSpec` 递归挂载；实机 `420564` 下缇宝终结技 `Avatar_Tribbie_00_Skill03_Phase01` 4 段伤害链（大招主段 `16645.2399` + 2×2 魂附加 `5887.1585` + 1 魂真伤 `6820.6937`）与 Python 微内核实现 **4/4 位级一致（相对误差 `0.00000000%`）**。
    - [x] **Sub-step 3b（已完成 ✅）**：修复 `RPG.GameCore.SwitchCaseByDynamicValue` 官方 schema（`Switch`/`CaseTaskList`/`Case`/`CompareType`）并补齐 `SwitchCaseByTeammateCount` 与 `SwitchCaseByAttackDamageType`；实现多段攻击作用域分组（`attack_scope_depth`/`attack_seq`/`prepare_attack_fired`/`pending_after_attack`/`DamagePerformFinish`/`settle_attack_boundary`），彻底防止 `OnAttackerPrepareAttackData`/`OnBeforeAttack`/`OnAfterAttack` 在多段技能中重复触发；实现 `RPG.GameCore.SummonMonster`（含 `MAX_ENEMY_SLOTS = 5`、`KeepOnEdge`/`AroundCaster`/`BeforeCaster`/`AfterCaster`/`First`/`Last` 站位、`DelayRatio`、`LastSummonMonsters` 与召唤物 `OnAdd` 被动初始化）及 `rust_bridge.py` 波次召唤蓝图自动导出。实机 `420564` 下忆灵 `长夜` 6 段技能 `Servant_EvernightServant_00_Skill01_Phase01` 在 1 怪态（长夜月 1 魂 `1.5x`：`1077.136562×5 + 5385.682809`，误差 `0.0`）与 `BattleEventAbility_W5_Pam_SummonMonster_IF` 召唤 `破晓战队•赤焰_1`/`破晓战队•灰烬_1` 后的 3 怪态（长夜月 1 魂切换 `1.25x`：`897.613802×5 + 4488.069008`，误差 `5.07e-16`）下均与 Python 微内核实现 **6/6 IEEE-754 位级一致**（Cargo 21/21、Pytest 14/14 全绿）。
    - [x] **Sub-step 3c（已完成 ✅）**：补齐全回合生命周期（`TurnBegin`/`SkillFrame`/`TurnEnd`、`ready_queue` 同步、`OnHPChange`/`OnListenHPChange`、`equip_dynamics`、`OnAbilityPropertyChange`/`OnDynamicValueChange`、拉条/推条 Ops、`SetControlSkillMapping`、`SummonMonster` 被动与动态值激活、数据驱动敌方 `ConfigAI` 执行含 `one_more_per_turn_owners` 追踪、以及 `OnListenModifierAdd`/`destroy_modifier_with_lifecycle` 完整增删改监听）；在实机黄金日志 `420564` 上实现前 5 回合（`长夜`×2 → `含辛茹苦的列车长` → `破晓战队•灰烬_1` → `知更鸟•晴歌`）行动者、AV、SP、命中段数与伤害总和 **5/5 位级一致（相对误差 `0.000000%`）**（Cargo 21/21、Pytest 15/15 全绿）。
    - [~] **Sub-step 3d（核心归零完成，全量 26 用例推进中）**：
      - 补齐 `CreateBattleEvent` / 动态关卡事件蓝图（`BattleEvent_11512`）、`added_abilities`（`OnAdd` 一次性自动执行）、`Deathrattle` 濒死缓冲与 `drain_dying_entities`、`CreateServant`（含 `sv_white_hp` 缩放、既有光环自动挂载 `attach_halos_to_new_entity`、被动技能过滤与动态值区间初始化）、`TriggerParallelAbility`、`SetDynamicValueByCopying`、`ModifyHealData`（含 `Healer_HealRatio -> HealRatioAdded` 映射）与 `HealHP`、`ForceKill`/`SetDieImmediately`（含当前回合 `BattleEvent`/`Countdown`/`Servant` 自杀时清理 `current_turn_entity` 并推进至下一有效回合）、`ModifyActionDelay`、`SetEntityActionState`、`ControlSkill01/02/03` 快照、`OnListenBeforeTurnPhase1End` 子动作边界派发、`deferred_hp_sync_uids` 叠层期间延迟血量同步、`tick_life_step_with_lifecycle` 到期完整生命周期销毁、`destroy_modifier_with_lifecycle` 子 Modifier 跨实体级联生命周期销毁、`LoseHP` 非致死 `DamageValue` 保底 1 血修复、`ByCompareSkillUsageLimit` 敌方技能冷却记录、`ByCurrentSkillName` 谓词对齐、`AttachEntityDeparted`/`AttachEntityUnselectable`/`StackCustomUnselectable` 与 `is_action_bar_frozen()` 离场/冻结调度、`ByBaseDamage` 伤害快路径、`AbilityTargetAdjoinEntity` 已阵亡主目标处理、`StanceValue` 缺省削韧回退、`StatType::Fatigue` 加法叠加与 `NegativeHP` 只读属性同步、`rust_bridge.py` 官方 `AvatarBaseType` 透传以及长尾谓词。
      - **实机验证成果（2026-12-11）**：`cargo test --manifest-path rust/Cargo.toml` **24 passed / 0 failed**，`pytest simulator/test_rust_kernel_parity.py -v` **18 passed**；V2 实机黄金日志维持 **6/26 全场 0 差异通过**（`30510021` ×3：`25`/`25`/`26` 回合、`30126123` ×2：`45`/`45` 回合、`420564`：`41` 回合），另有 `30126122`（`20` 回合）、`30326041`（`14` 回合）等已固化进回归套件。
      - **击破伤害管线地基（2026-12-11）**：`damage.rs` 新增 `avatar_break_base_damage`（= `elation_basic_level_damage × 0.5`，lv80 = `3767.5535`，即官方 `AvatarBreakDamage.json` lv80 `BreakBaseDamage`）；`vm/executor.rs` 按 `FormulaType == "ByBreakDamage"` 独立结算击破伤害，支持 `IgnoreWeakness`、`ForceStanceDamage`/`ForceStanceBreakRatio`、`OverrideAttacker`/`ReadTargetTypeNew`、削韧前 `OnBeforeBeingStanceDamage` 钩子、量子纠缠（`0.5 + max_tough/120`）与物理裂伤（`min(max_hp × 0.07|0.16, 2 × base_break × tough_mult)`）系数、`BreakDamageExtraAddedRatio` 增伤与 `Attacker_BaseDamageMultiRatio`；`TargetSortByFormation` 补上我方阵营排序（忆灵按主人站位插值），与 Python `executor.py` 的 `_light_form_key` 口径一致；`ByHasBehaviorFlag(Break)` 语义对齐为 `is_broken`。该分支仅在出现 `ByBreakDamage` 伤害事件时生效，本轮 26 例矩阵未新增通过用例（仍为 6/26），待击破队用例接入后验证。
  - [ ] **Part 4 — FreeRun 并行化**：接入 `simulator/freerun/search.py`，启用 `rayon` 多核并行排轴搜索。

---

## 4. 已知欠账与下一步优先级（2026-12-11 审计）

> 口径：`RPG.GameCore.*` 语义节点按**字面名**做 Python↔Rust diff，Rust 侧大量以混淆名（`FBCGHKLKHJN`/`MDCEMPKNOKN` 等）分支的等价实现未计入，因此缺口数是**上界**。已完成项只保留一行结论，细节见 §3。

| # | 项 | 现状（已做部分从简） | 待办 |
| :--- | :--- | :--- | :--- |
| 1 | 语义算子缺口 | Python `362` / Rust 字面 `235` / 缺口 `153`（上界）。高频零命中：`DamageStance`、`StackShield`/`RemoveShield`、`DestroyBattleCharacter`、`GoNextTargetInList`（`SetModifierValue` 已于 `executor.rs:4003` 实现，不在缺口内） | **`DamageStance` 最危险**：削韧当前内联在伤害路径（`can_reduce_stance` 分支），走显式削韧节点的技能会**静默少削韧**；先补该节点，再补护盾族与 `GoNextTargetInList` |
| 2 | 未知节点静默 no-op | 已有 `strict_unknown_tasks`（默认 `false`）+ `unhandled_task_counts`；`hsr_py` 暴露 `set_strict_unknown_tasks` / `unhandled_task_counts` / `clear_unhandled_task_counts`；`scripts/rust_parity_matrix.py` 逐案打印 `unhandled=N` 并汇总类型表 | 把非零 `unhandled` 升级为**门禁**：矩阵与单测遇到未知语义节点即告警/失败，默认输出「本场触发了 N 个未实现节点」清单 |
| 3 | 桥接层字段漂移 | `simulator/vm/rust_bridge.py`（1654 行纯胶水）；turn 6–7 已修 4 例漏字段（`OverrideElationPoint`、`entity_skill_tags`、`named_targets`、`set_entity_runtime_state` 无 HP 同步），均属桥漏而非内核算错 | 导出字段转**声明式 schema** + **双向字段不变量测试**，让漏字段在测试期暴露，而不是靠数值对账反查 |
| 4 | 单文件膨胀 | `vm/executor.rs` 7983 行、`simulator.rs` 3445 行（回合循环 + 敌方 AI + 关卡导演混在一处，边界已糊） | `executor.rs` 按 Python `ops/` 六模块（`combat`/`modifier`/`turn`/`stage`/`dynamic`/`predicates`）拆分；`simulator.rs` 恢复 `stage_director`/`enemy_kit`/`stage_runner` 三层边界 |
| 5 | 基线锚点 | 差分基线是 Python 微内核，而非 GT 日志，Python 自身偏差会被 Rust「精确复制」 | 定期用 `battle_logs/` 真值锚一次 Python 侧，防止「精确地对齐到错误」 |
| 6 | 提交卫生 | 已闭：本轮改动以 `4abb905` 提交并推送 `origin/feat/rust-kernel`，工作区干净 | 保持小步提交，避免长时段未提交 |

**建议顺序**：先做 unhandled 门禁（第 2 项）与桥 schema（第 3 项）——两者做完后每个用例的排查成本都会降一个量级；再补 `DamageStance`/护盾族（第 1 项）止血；`executor.rs` 拆分（第 4 项）与 GT 锚定（第 5 项）作为长期并行项。

**完成度主观评估（评估口径，非实测）**：内核骨架迁移 ~75%、行为覆盖 ~55–60%（6/26 PASS 的样本偏难，存在抽样偏差；`DamageStance`/护盾族属「随便一个角色就会踩到」级别）、工程化 ~50%（测试与诊断工具是强项，桥字段漂移、单文件膨胀、静默 no-op 是明确欠账）。
