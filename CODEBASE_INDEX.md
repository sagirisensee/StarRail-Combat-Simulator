# 星穹铁道战斗模拟器代码索引与架构速查表 (CODEBASE INDEX)

> 📘 **核心文档导航**：
> - [项目总览与 VM 执行流水线架构 (README.md)](README.md)
> - [微内核统一执行管线架构蓝图 (docs/KERNEL_EXECUTION_PIPELINE.md)](docs/KERNEL_EXECUTION_PIPELINE.md)
> - [纯 Rust 独立战斗引擎架构与脱 Python 推进指南 (docs/RUST_STANDALONE_ARCHITECTURE.md)](docs/RUST_STANDALONE_ARCHITECTURE.md)
> - [研发工程规范、五大铁律与对账 SOP 总纲 (AGENTS.md)](AGENTS.md)

本文档用于在研发、VM 算子扩展与官方日志对账排障时**秒级定位**核心模块、数据源、适配器、关卡引擎与测试套件。

---

## 📌 当前基线状态

- **纯 Rust 内核 27/27 零钉齐全量归零**：`rust/hsr_kernel` 在严格零钉齐模式（禁用 `replay_pin_next_player_turn`）下通过全量 **27/27** 份 V2 实机黄金日志对账（`< 0.0001%`、零 AV 漂移），`cargo test` **39/39 PASS**，详见 [docs/RUST_STANDALONE_ARCHITECTURE.md](docs/RUST_STANDALONE_ARCHITECTURE.md)。
- **纯数据驱动架构收敛完成**：面板数值直读官方 `ExcelOutput`，战斗逻辑由 `ConfigAbility` + `ConfigAI` 驱动，零角色/光锥/遗器/关卡硬编码。
- **官方 `PriorityConfig.json` 全序轴 + 三条阶段栅栏收口**：`priority_table`、`ActionScheduler` 与 `StageDirector` 联合执行亡语栅栏、无限波切波栅栏与单一排空入口。
- **纯 V2 日志契约（`schema_version == 2`）**：全仓统一采用 Veritas V2 事件流，已彻底退役 V1 兼容分支与旧插件目录。

---

## 一、 核心模块全景索引

### 1. 官方 ConfigAbility VM 引擎 (`simulator/vm/`)

| 文件 | 核心类 / 函数 | 职责说明 |
| :--- | :--- | :--- |
| [`simulator/vm/loader.py`](simulator/vm/loader.py) | `GameDataLoader`, `CompiledCharacterSpec`, `prune_ability` | 索引 `data/TurnBasedGameData` Excel 与 Config JSON，编译 `ReadInfo` 动态参数表并裁剪纯表现层节点 |
| [`simulator/vm/expr.py`](simulator/vm/expr.py) | `dotnet_hash`, `CompiledPostfixExpr`, `eval_dynamic_float` | `.NET` 32-bit 哈希（LRU 缓存）与 `PostfixExpr` 字节码求值器（现代 `17` / 早期 `10` + 预解码缓存） |
| [`simulator/vm/target_alias.py`](simulator/vm/target_alias.py) | `ExecutionContext`, `resolve_target_alias`, `resolve_target_type` | 官方目标别名解析、集合 `+` / `-` 运算与 `.GetServant` / `.GetSummoner` 链式后缀 |
| [`simulator/vm/modifier_engine.py`](simulator/vm/modifier_engine.py) | `ModifierEngine`, `VMModifierInstance`, `PROPERTY_TO_STAT` | Modifier 叠层/生命周期、面向 `StatusManager` 的只读属性汇总接口、`*Convert` 防自循环、Priority 回调与光环 |
| [`simulator/vm/executor.py`](simulator/vm/executor.py) | `TaskExecutor` | 官方 AST `Task` & `Predicate` 严格模式主调度器（组合 `ops/` 6 大算子 Mixin） |
| [`simulator/vm/ops/`](simulator/vm/ops/) | `PredicateOpsMixin`, `CombatOpsMixin`, `ModifierOpsMixin`, `DynamicOpsMixin`, `TurnOpsMixin`, `StageOpsMixin` | 拆分为断言 (`predicates.py`)、伤害/治疗/护盾 (`combat_ops.py`)、状态/属性 (`modifier_ops.py`)、动态变量 (`dynamic_ops.py`)、拉推条/召唤/插队 (`turn_ops.py`) 与关卡波次 (`stage_ops.py`) |
| [`simulator/vm/runtime.py`](simulator/vm/runtime.py) | `VMRuntime`, `ConfigAbilityKitAdapter`, `ConfigAbilityLightConeAdapter`, `ConfigAbilityRelicAdapter` | `TurnSimulator` 统一 VM 运行时协调器、`EventBus` 桥接与 `protocols.py` 适配器实现 |
| [`simulator/vm/factory.py`](simulator/vm/factory.py) | `build_vm_entity`, `build_vm_team` | VM 队伍/实体构建工厂（零硬编码属性修正） |
| [`simulator/vm/stage_data_loader.py`](simulator/vm/stage_data_loader.py) | `StageDataLoader`, `CompiledStageSpec` | 官方关卡波次、怪物面板曲线、技能倍率与 `BattleEvent` 编译 |
| [`simulator/vm/stage_factory.py`](simulator/vm/stage_factory.py) | `StageFactory` | 数据驱动怪物与关卡事件实体构建 |
| [`simulator/vm/stage_ai.py`](simulator/vm/stage_ai.py) | `StageAILoader`, `MonsterAIExecutor` | 官方 `ConfigAI` 决策树与阶段状态机 |
| [`simulator/vm/stage_runner.py`](simulator/vm/stage_runner.py) | `StageRunner` | 纯数据驱动波次推进、锁血、阶段切换与召唤状态机 |
| [`simulator/vm/enemy_kit.py`](simulator/vm/enemy_kit.py) | `DataDrivenEnemyKit` | 敌方 `ConfigAI` + `ConfigAbility` 技能执行与护盾/锁血拦截 |
| [`simulator/vm/stage_director.py`](simulator/vm/stage_director.py) | `DataDrivenStageDirector`, `build_data_driven_stage` | 波次换波、轮次边界、阿哈回合与 `TurnSimulator` 组装入口 |
| [`simulator/vm/stage_sim_adapter.py`](simulator/vm/stage_sim_adapter.py) | 门面导出 | 重导出 `DataDrivenEnemyKit`, `DataDrivenStageDirector`, `build_data_driven_stage` |
| [`simulator/vm/reconcile/`](simulator/vm/reconcile/) | `extract_log_metadata`, `attach_auto_rng_plugin`, `reconcile_log`, `format_report`, `emit_alignment_test` | 纯 V2 自动对账子包：`models.py` / `metadata.py` / `metadata_trackers.py` / `metadata_post.py` / `auto_rng.py` / `runner.py` / `codegen.py` |
| [`simulator/vm/reconcile_generator.py`](simulator/vm/reconcile_generator.py) | `main()` 门面 | `python -m simulator.vm.reconcile_generator` CLI 入口与符号重导出 |
| [`simulator/vm/ir_compiler.py`](simulator/vm/ir_compiler.py) | `DynamicHashRegistry`, `KNOWN_OBFUSCATED_OPS`, `AbilityIRCompiler` | 全局哈希反查字典、混淆 `$type` 语义注册与指纹缓存扁平 IR 编译器 |
| [`simulator/vm/audit_vm_coverage.py`](simulator/vm/audit_vm_coverage.py) | `VMCoverageAuditor` | 静态扫描 `executor.py` + `ops/*.py` 与全量官方 AST 的算子覆盖率审计（已实现/可裁剪/留痕 no-op 三口径分离） |
| [`simulator/vm/node_classification.py`](simulator/vm/node_classification.py) | `NodeCategory`, `NodeClassification`, `MECHANICAL_GAP_TASK_TYPES`, `UNRESOLVED_OBFUSCATED_TASK_TYPES`, `classify_task_type` | 官方 Task `$type` 语义分类 SSOT：注册执行器 / 目标选择器 / 纯表现 / 机械缺口 / 未定性混淆 |
| [`simulator/vm/state_bridge.py`](simulator/vm/state_bridge.py) & [`causal_tracer.py`](simulator/vm/causal_tracer.py) | `VMStateBridge`, `VMCausalTracer` | VM 运行态变量只读快照与因果追踪 |

---

### 2. 战斗微内核与统一协议 (`simulator/`)

| 文件 | 核心类 / 符号 | 职责说明 |
| :--- | :--- | :--- |
| [`simulator/core.py`](simulator/core.py) | `TurnSimulator` | AV 跑条调度微内核、`_run_kit_action_frame()`、`_run_enemy_turn_frame()`、`_run_char_one_more_chain()`、`InterventionHook` 与 `emit_event()` 事实路由编排 |
| [`simulator/lifecycle.py`](simulator/lifecycle.py) | `ExecutionLifecycle`, `AbilityFrameSpec`, `InterventionHook`, `CallbackInterventionHook`, `DamageHitSnapshot`, `dispatch_combat_fact`, `emit_sim_event` | 统一 Ability/Attack 帧、8 阶段 `SettlementBarrier`、受控伤害目标捕获与确定性内核事实路由（`EventBus` 降格为只读） |
| [`simulator/priority_table.py`](simulator/priority_table.py) | `INSERT_ABILITY_PRIORITY_TABLE`, `INTERNAL_SCHEDULER_PRIORITY_TABLE`, `resolve_priority_rank`, `DEATHRATTLE_PRIORITY_KEYS`, `SUMMON_PRIORITY_KEYS` | 官方 `PriorityConfig.json` 全序优先级表 SSOT、`GlobalModifyInsertAbilityPriority` 重映射与亡语/补怪键分类 |
| [`simulator/scheduler.py`](simulator/scheduler.py) | `ActionScheduler`, `DrainResult` | 全序优先级调度器、亡语/切波栅栏保护与 `drain_window()` / `drain_at_boundary()` 单一受控排空入口 |
| [`simulator/test_scheduler_mechanics.py`](simulator/test_scheduler_mechanics.py) | `TestSchedulerMechanics` | 1 秒级构造单测套件：覆盖 `PriorityConfig` 对齐、亡语 vs 补怪、无限波切波栅栏、清屏 `OnInsertAbort` 与阿哈时刻时序 |
| [`simulator/entity.py`](simulator/entity.py) | `Entity` | 战斗实体模型、静态白字与动态属性只读 `@property` |
| [`simulator/protocols.py`](simulator/protocols.py) | `KitHandler`, `LightConeHandler`, `RelicSetHandler`, `apply_equipped_relics_affixes` | 角色/光锥/遗器行为处理器统一抽象协议层 |
| [`simulator/combat_port.py`](simulator/combat_port.py) | `CombatPort`, `SimulatorCombatPort`, `BuffSpec` | 插件安全窄接口契约、召唤物入场四阶段屏障与事务桥接 |
| [`simulator/status.py`](simulator/status.py) | `StatusManager`, `StatType`, `StatusTag`, `DurationTiming` | 单账本动态属性管线（直读 VM `ModifierEngine` + 原生测试态）、4 类时钟与语义标签隔离 |
| [`simulator/events.py`](simulator/events.py) | `EventBus`, `BattleEvent` 派生类 | 不可变领域事实事件总线 |
| [`simulator/effects.py`](simulator/effects.py) | `EffectResolver` | 效果事务队列与多态伤害拦截/分摊结算 |
| [`simulator/damage.py`](simulator/damage.py) | `DamageCalculator`, `DamageRequest`, `DamageBreakdown` | 8 大乘区纯函数伤害计算器 |
| [`simulator/actions.py`](simulator/actions.py) & [`sp.py`](simulator/sp.py) | `ActionKind`, `DamageType`, `SkillPointManager` | 动作/伤害分类枚举与战技点池管理 |
| [`simulator/inspector.py`](simulator/inspector.py) & [`tracer.py`](simulator/tracer.py) | `BattleInspector`, `ActionCausalTracer` | 只读战场快照查询与动作级因果链路追踪 |
| [`simulator/vm/enemy_kit.py`](simulator/vm/enemy_kit.py) & [`simulator/vm/enemy_port.py`](simulator/vm/enemy_port.py) | `DataDrivenEnemyKit`, `DataDrivenEnemyCombatPort`, `EnemySubActionOutcome` | 纯数据驱动敌方分步子动作/AI 执行与护盾/锁血拦截 |
| [`simulator/test_free_run_invariants.py`](simulator/test_free_run_invariants.py) | `TestFreeRunInvariants` | 脱离 `battle_logs/` 与 `reconcile/` 的无日志自由策略跑图与全量状态不变量套件 |
| [`simulator/vm/stage_director.py`](simulator/vm/stage_director.py) & [`simulator/stage_mechanics.py`](simulator/stage_mechanics.py) | `DataDrivenStageDirector`, `StageMechanicPlugin` | 数据驱动波次换波与通用关卡环境插件 |

---

### 3. 官方数值面板与纯 V2 黄金日志对账 (`simulator/db/`, `simulator/golden/`, `simulator/vm/reconcile/`)

| 路径 | 核心组件 | 职责说明 |
| :--- | :--- | :--- |
| [`simulator/db/tables.py`](simulator/db/tables.py) | `AVATAR_STATS`, `LIGHT_CONE_STATS`, `RELIC_SETS`, `RELIC_MAIN_AFFIX`, `RELIC_SUB_AFFIX` | 启动时直读官方 7 张 `ExcelOutput/*.json` |
| [`simulator/db/calculator.py`](simulator/db/calculator.py) | `StatCalculator` | 按官方成长公式与精炼/强化等级精确计算局外白字与面板 |
| [`simulator/db/character_db.py`](simulator/db/character_db.py) | `CharacterDB` | 玩家存档解析、多维度查询与 `to_combat_entity()` |
| [`simulator/golden/`](simulator/golden/) | `parse_golden_jsonl`, `SequenceRecorder`, `extract_timeline`, `run_trajectory_replay`, `diff_sequences` | 纯 V2 (`schema_version == 2`) Golden Trace 真值拆分模块：`models.py` / `parser.py` / `replay.py` / `diff.py` |
| [`simulator/vm/reconcile/auto_rng.py`](simulator/vm/reconcile/auto_rng.py) | `attach_auto_rng_plugin` | 从单场 V2 实机日志自动提取并注入 RNG 先知（非暴击账本、敌方点名、召唤 ID 与随机弹射/欢愉序列） |

---

### 4. Rust 独立内核 Workspace (`rust/`) & 对账入口

| 路径 | 核心组件 | 职责说明 |
| :--- | :--- | :--- |
| [`rust/hsr_kernel/src/`](rust/hsr_kernel/src/) | `simulator.rs`, `scheduler.rs`, `status.rs`, `damage.rs`, `vm/{ir,modifier_engine,target_alias,predicates,executor}.rs` | 纯 Rust 战斗微内核与 ConfigAbility VM（零 Python 依赖，27/27 零钉齐 PASS） |
| [`rust/hsr_data/src/`](rust/hsr_data/src/) | `lib.rs` | 原生 `TurnBasedGameData` 读取层（M3 推进中） |
| [`rust/hsr_reconcile/src/`](rust/hsr_reconcile/src/) | `v2_log.rs`, `triage.rs`, `oracle.rs` | 原生 V2 JSONL 解析、分流器与先知提取（M3 推进中） |
| [`rust/hsr_py/src/lib.rs`](rust/hsr_py/src/lib.rs) & [`simulator/vm/rust_bridge.py`](simulator/vm/rust_bridge.py) | `TurnSimulator` PyO3 绑定、`export_sim_to_rust` | 过渡期 Python↔Rust 桥接层（M3 完成后退役） |
| [`scripts/rust_reconcile.py`](scripts/rust_reconcile.py) | `reconcile_rust_case` | Rust 直跑 V2 黄金日志严格零钉齐对账与 `--av` 诊断入口 |

---

## 二、 场景化极速定位矩阵 (Task-to-File Matrix)

| 研发 / 调试目标 | 首选目标文件 | 关键注意事项 |
| :--- | :--- | :--- |
| **一键对账新实机日志** | [`simulator/vm/reconcile_generator.py`](simulator/vm/reconcile_generator.py)<br>[`simulator/vm/reconcile/`](simulator/vm/reconcile/) | 运行 `python -m simulator.vm.reconcile_generator battle_logs/<log>.jsonl --data-driven` |
| **调整插队优先级或调度栅栏** | [`simulator/priority_table.py`](simulator/priority_table.py)<br>[`simulator/scheduler.py`](simulator/scheduler.py)<br>[`simulator/vm/stage_director.py`](simulator/vm/stage_director.py)<br>[`simulator/test_scheduler_mechanics.py`](simulator/test_scheduler_mechanics.py) | 严禁新增 `imm_prio` 魔数或零散 `preempt_follow_up` 特判；改动后先 1 秒跑通 `pytest simulator/test_scheduler_mechanics.py` |
| **扩展官方 `$type` Task / Predicate** | [`simulator/vm/ops/predicates.py`](simulator/vm/ops/predicates.py)<br>[`simulator/vm/ops/combat_ops.py`](simulator/vm/ops/combat_ops.py)<br>[`simulator/vm/ops/turn_ops.py`](simulator/vm/ops/turn_ops.py)<br>[`simulator/vm/executor.py`](simulator/vm/executor.py) | 纯表现节点加入 `loader.py` 的 `PRUNABLE_PRESENTATION_TYPES`，逻辑节点须严格实现 |
| **扩展 TargetAlias / Property 映射** | [`simulator/vm/target_alias.py`](simulator/vm/target_alias.py)<br>[`simulator/vm/modifier_engine.py`](simulator/vm/modifier_engine.py) | `*Convert` 属性务必同步登记 `CONVERT_PROPERTY_PAIR` 防二次转化死循环 |
| **调试 `PostfixExpr` 或数值加载** | [`simulator/vm/expr.py`](simulator/vm/expr.py)<br>[`simulator/vm/loader.py`](simulator/vm/loader.py) | 注意现代（`17`）与早期（`10`）字节码差异，用 `dotnet_hash` 核对 Key |
| **调试敌方 AI / 换波 / 锁血 / 护盾** | [`simulator/vm/enemy_kit.py`](simulator/vm/enemy_kit.py)<br>[`simulator/vm/stage_director.py`](simulator/vm/stage_director.py)<br>[`simulator/vm/stage_runner.py`](simulator/vm/stage_runner.py) | 严禁写死中文怪物名，按 `monster_template_id` 或官方配置字段判定；切波必须尊重三条阶段栅栏 |
| **调试轨迹回放或时序对齐** | [`simulator/golden/parser.py`](simulator/golden/parser.py)<br>[`simulator/golden/replay.py`](simulator/golden/replay.py) | 严禁在通用回放中硬编码单场日志分支，所有 RNG 真值由 `auto_rng.py` 从 V2 日志机械提取 |
| **运行全套回归测试** | `python -m pytest -m "slow or not slow" -v` | 先用 `pytest simulator/test_scheduler_mechanics.py -v` 秒跑验证调度时序，再跑全量回归 |
