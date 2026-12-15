# 星穹铁道战斗模拟器代码索引与架构速查表 (CODEBASE INDEX)

> 📘 **核心文档导航**：
> - [项目总览与纯 Rust 架构 (README.md)](README.md)
> - [微内核统一执行管线架构蓝图 (docs/KERNEL_EXECUTION_PIPELINE.md)](docs/KERNEL_EXECUTION_PIPELINE.md)
> - [纯 Rust 独立战斗引擎架构与路线图 (docs/RUST_STANDALONE_ARCHITECTURE.md)](docs/RUST_STANDALONE_ARCHITECTURE.md)
> - [研发工程规范、五大铁律与对账 SOP 总纲 (AGENTS.md)](AGENTS.md)

本文档用于在研发、VM 算子扩展、官方日志对账排障与 WASM 静态化构建时**秒级定位**核心模块与测试入口。

---

## 📌 当前基线状态

- **纯 Rust Workspace 全面收敛**：根目录 [Cargo.toml](Cargo.toml) 统一管理 `crates/{hsr_data,hsr_kernel,hsr_reconcile,hsr_cli,hsr_wasm}`，旧 Python `simulator/`、`server/` 与 `hsr_py` 桥接层已彻底退役。
- **27/27 严格零钉齐全量归零**：`hsr reconcile --all` 在严格零钉齐（禁用 `replay_pin_next_player_turn`）且 `strict_unknown_tasks = true` 下通过 **27/27** 份 V2 实机黄金日志对账（`< 0.0001%`、零 AV 漂移、`unhandled=0(0)`）。
- **纯数据驱动 + 官方全序调度**：面板直读官方 `ExcelOutput`，战斗逻辑 100% 由 `ConfigAbility` + `ConfigAI` 驱动；`priority_table`、`ActionScheduler` 与 `StageDirector` 联合执行亡语栅栏、无限波切波栅栏与单一排空入口。
- **M5 纯静态 WASM 就绪**：`hsr_data` 支持 `MemoryDataStore` 零文件系统加载，`hsr pack-web-data` 支持离线裁剪分包与 `--verify` 逐 bit 校验，`hsr_wasm` 通过 `wasm32-unknown-unknown` release 构建并接入 `web/` Web Worker + `IndexedDB` 缓存。

---

## 一、核心模块全景索引

### 1. 官方数据层 (`crates/hsr_data/src/`)

| 文件 | 核心类型 / 函数 | 职责说明 |
| :--- | :--- | :--- |
| [`lib.rs`](crates/hsr_data/src/lib.rs) | `GameDataLoader` | 统一数据入口，支持 `new(root)`、`with_ability_index()`、`new_memory()`、`load_web_chunk_bytes()` |
| [`store.rs`](crates/hsr_data/src/store.rs) | `DataSource`, `MemoryDataStore`, `normalize_rel_path` | 文件系统/内存双数据源抽象，支持增量合并 `excel_rows`、`files`、`servant_names`、`monster_names` |
| [`excel.rs`](crates/hsr_data/src/excel.rs) | `ExcelTables`, `dotnet_hash`, `unwrap_excel_*`, `snap_rational_base` | 直读/缓存官方 `ExcelOutput`、`GameCoreConstValue`、`ConfigCommonSkillPool` 与流式 `TextMapCHS` 名称解析 |
| [`ability_index.rs`](crates/hsr_data/src/ability_index.rs) | `AbilityIndex` | `ConfigAbility` / `GlobalModifier` / `GlobalTemplate` 索引、表现层裁剪、传递闭包收集与 `HSRABI01` 二进制/内存序列化 |
| [`prunable.rs`](crates/hsr_data/src/prunable.rs) | `PRUNABLE_PRESENTATION_TYPES`, `prune_ability_value` | 加载期纯表现层节点裁剪白名单 |
| [`character.rs`](crates/hsr_data/src/character.rs) | `load_character`, `load_servant`, `get_avatar_base_stats`, `get_equipment_ability`, `get_relic_ability` | 角色、忆灵、光锥、遗器与动态参数表编译 |
| [`stage.rs`](crates/hsr_data/src/stage.rs) | `load_stage`, `compile_monster`, `compile_monster_ai_json`, `resolve_maze_buff_abilities`, `resolve_stage_invasion` | 关卡波次、无限波、怪物面板曲线、`BattleEvent` 与 `ConfigAI` 编译 |

### 2. 纯 Rust 战斗微内核与 VM (`crates/hsr_kernel/src/`)

| 文件 | 核心类型 / 函数 | 职责说明 |
| :--- | :--- | :--- |
| [`builder.rs`](crates/hsr_kernel/src/builder.rs) | `BattleSetupSpec`, `TeamMemberSetup`, `build_battle` | 纯 Rust `t=0` 战斗构建器与 7 阶段开局引导 |
| [`simulator.rs`](crates/hsr_kernel/src/simulator.rs) | `TurnSimulator`, `TurnEventRecord`, `BattleSummary` | AV 跑条主循环、行动帧结算、`run_until_av()` 与确定性 `Clone` |
| [`scheduler.rs`](crates/hsr_kernel/src/scheduler.rs) | `ActionScheduler` | 四层插队队列、亡语/切波栅栏与单一受控排空入口 |
| [`priority_table.rs`](crates/hsr_kernel/src/priority_table.rs) | `ActionKind`, `resolve_priority_rank` | 官方 `PriorityConfig.json` 全序优先级轴与动态 override |
| [`entity.rs`](crates/hsr_kernel/src/entity.rs) | `Entity`, `DeathState` | 战斗实体模型、静态白字与强类型死亡/悬停状态机 |
| [`status.rs`](crates/hsr_kernel/src/status.rs) | `StatusManager`, `StatType` | 单状态账本动态属性管线与语义标签隔离 |
| [`damage.rs`](crates/hsr_kernel/src/damage.rs) | `CritMode`, 伤害乘区计算 | 8 大乘区、欢愉笑点、击破、超击破与真实伤害计算 |
| [`expr.rs`](crates/hsr_kernel/src/expr.rs) | `dotnet_hash`, `CompiledPostfixExpr` | `.NET` 哈希与逆波兰字节码零分配求值器 |
| [`sp.rs`](crates/hsr_kernel/src/sp.rs) / [`diag.rs`](crates/hsr_kernel/src/diag.rs) / [`replay.rs`](crates/hsr_kernel/src/replay.rs) / [`snapshot.rs`](crates/hsr_kernel/src/snapshot.rs) | `SkillPointManager`, `BattleDiagState`, 回放与快照 | 战技点池、逐动乘区诊断钩子、确定性回放计划与快照导出 |
| [`stage/`](crates/hsr_kernel/src/stage/) | `director.rs`, `enemy_ai.rs`, `runner.rs` | 波次换波/轮次边界导演、官方 `ConfigAI` 决策执行器与实体/召唤实例化 |
| [`vm/`](crates/hsr_kernel/src/vm/) | `ir.rs`, `prunable.rs`, `modifier_engine.rs`, `target_alias.rs`, `predicates.rs`, `death.rs`, `replay_oracle.rs`, `executor.rs`, `ops/{combat,modifier,turn,stage,dynamic}.rs` | 预编译 IR、Modifier 宿主引擎、目标集合代数、谓词求值、死亡收口管线与严格模式 AST 执行器 |

### 3. 纯 V2 实机对账与分流 (`crates/hsr_reconcile/src/`)

| 文件 | 核心职责 |
| :--- | :--- |
| [`v2_log.rs`](crates/hsr_reconcile/src/v2_log.rs) | Veritas V2 (`schema_version == 2`) JSONL 解析与战前面板校验 |
| [`oracle/`](crates/hsr_reconcile/src/oracle/) | `mod.rs` / `enemy.rs` / `replay.rs` / `rng.rs`：从 V2 日志机械提取暴击、敌方点名、召唤与随机序列先知 |
| [`golden_cases.rs`](crates/hsr_reconcile/src/golden_cases.rs) | 27 条 V2 黄金用例注册表 |
| [`reconciler.rs`](crates/hsr_reconcile/src/reconciler.rs) & [`triage.rs`](crates/hsr_reconcile/src/triage.rs) | 逐动零钉齐对账、AV 截断诊断报告与新日志五类自动分流 |

### 4. CLI 工具、搜轴与 Web 服务 (`crates/hsr_cli/src/`)

| 文件 | 核心职责 |
| :--- | :--- |
| [`main.rs`](crates/hsr_cli/src/main.rs) | `hsr` 统一入口（`reconcile` / `triage` / `inspect` / `query` / `freerun` / `bench` / `serve` / `pack-web-data`） |
| [`query.rs`](crates/hsr_cli/src/query.rs) | 官方 Ability / Modifier / Template / `.NET` Hash / Excel 秒查 |
| [`freerun.rs`](crates/hsr_cli/src/freerun.rs) & [`beam.rs`](crates/hsr_cli/src/beam.rs) | 无日志自由模拟、多核轮转网格搜索、防死锁终结技时机 Beam Search 与吞吐基准 |
| [`server.rs`](crates/hsr_cli/src/server.rs) | 纯 Rust HTTP 服务（托管 `web/dist` + 全部 9 个 `/api/*` 端点与 SSE 搜轴流） |
| [`pack_web_data.rs`](crates/hsr_cli/src/pack_web_data.rs) | 离线裁剪分包 `TurnBasedGameData`（`manifest.json` + 精简 JSON chunks + `--verify` 零误差自检） |

### 5. WASM 引擎与纯静态前端 (`crates/hsr_wasm/`, `web/`)

| 路径 | 核心职责 |
| :--- | :--- |
| [`crates/hsr_wasm/src/lib.rs`](crates/hsr_wasm/src/lib.rs) | `WasmBattleEngine`：`wasm-bindgen` 封装自由模拟、单步手操与基于 `TurnSimulator::clone()` 的 O(1) 任意步悔棋 |
| [`web/src/lib/staticDataLoader.ts`](web/src/lib/staticDataLoader.ts) | 按需拉取静态数据分包并用 `IndexedDB` + FNV-1a 内容哈希缓存 |
| [`web/src/lib/simWorker.ts`](web/src/lib/simWorker.ts) & [`wasmEngine.ts`](web/src/lib/wasmEngine.ts) | 浏览器独立 Web Worker 与主线程 Promise 客户端 |
| [`scripts/build_wasm.ps1`](scripts/build_wasm.ps1) & [`scripts/rust_check.ps1`](scripts/rust_check.ps1) | Windows WASM 静态打包脚本与全量 Rust 回归验收脚本 |

---

## 二、场景化极速定位矩阵 (Task-to-File Matrix)

| 研发 / 调试目标 | 首选目标文件 / 命令 | 关键注意事项 |
| :--- | :--- | :--- |
| **定位单关对账分歧点** | `./target/release/hsr reconcile <case> -v --av <av> --av-budget <av+1> --timeline` | 强制 `--av-budget` 截断验证，先算比值 $R = \text{GT}/\text{SIM}$ 数学证伪 |
| **反查官方配置 / Hash / 怪物表** | `./target/release/hsr query <sym \| --hash \| --monster \| --equip \| --buff>` | 严禁手写临时脚本扫描官方 JSON |
| **扩展官方 `$type` Task / Predicate** | [`crates/hsr_kernel/src/vm/ops/`](crates/hsr_kernel/src/vm/ops/)<br>[`crates/hsr_kernel/src/vm/predicates.rs`](crates/hsr_kernel/src/vm/predicates.rs)<br>[`crates/hsr_kernel/src/vm/prunable.rs`](crates/hsr_kernel/src/vm/prunable.rs) | 纯表现节点进 `prunable.rs` 白名单，逻辑节点原生实现，保持 `unhandled=0(0)` |
| **调整插队优先级或调度栅栏** | [`crates/hsr_kernel/src/priority_table.rs`](crates/hsr_kernel/src/priority_table.rs)<br>[`crates/hsr_kernel/src/scheduler.rs`](crates/hsr_kernel/src/scheduler.rs)<br>[`crates/hsr_kernel/src/stage/director.rs`](crates/hsr_kernel/src/stage/director.rs) | 严禁新增魔数优先级特判，切波必须遵守三条阶段栅栏 |
| **修改排轴搜索 / Beam Search** | [`crates/hsr_cli/src/freerun.rs`](crates/hsr_cli/src/freerun.rs)<br>[`crates/hsr_cli/src/beam.rs`](crates/hsr_cli/src/beam.rs) | 保持防死锁 `Cast / Hold` 分支不劣于 `auto_ult` 基线 |
| **修改 WASM 引擎或静态分包** | [`crates/hsr_data/src/store.rs`](crates/hsr_data/src/store.rs)<br>[`crates/hsr_cli/src/pack_web_data.rs`](crates/hsr_cli/src/pack_web_data.rs)<br>[`crates/hsr_wasm/src/lib.rs`](crates/hsr_wasm/src/lib.rs) | 改动后需通过 `cargo check --target wasm32-unknown-unknown` 与 `hsr pack-web-data --verify` |
| **提交前全量回归防线** | `.\scripts\rust_check.ps1`（或 `cargo test --workspace` + `hsr reconcile --all`） | 验收标准：单测全绿零告警 + `27/27 PASS (< 0.0001%)` |
