# 崩坏：星穹铁道 纯 Rust 官方 ConfigAbility VM 战斗模拟器 (Star Rail Combat Simulator)

一个以**官方 `TurnBasedGameData` + `ConfigAbility` 纯数据驱动虚拟机 (VM)** 为核心、结合**微内核 AV 调度引擎 (`TurnSimulator`)** 与**黄金日志实机对账框架**的纯 Rust《崩坏：星穹铁道》回合制战斗模拟器。

> **架构主线**：角色、伴生忆灵、光锥、遗器、怪物与关卡波次/AI **100% 由官方 `data/TurnBasedGameData/` 配置与 `ExcelOutput` 数值表驱动**，零手写角色/光锥/遗器/关卡代码，零 Python 运行时依赖。全量 **27/27** 份 Veritas V2 实机日志在严格零钉齐模式下逐动误差 **`< 0.0001%`**、`unhandled=0(0)`。
>
> 📘 **核心文档导航**：
> - **全仓研发与日志对账总纲**：[《开发与实机日志对账规范 (AGENTS.md)》](AGENTS.md)（五大防踩坑红线、纯 Rust CLI 速查、乘区比值定位法与回归门禁）
> - **微内核统一执行管线蓝图**：[《微内核统一执行管线架构蓝图 (docs/KERNEL_EXECUTION_PIPELINE.md)》](docs/KERNEL_EXECUTION_PIPELINE.md)
> - **纯 Rust 独立内核架构与路线图**：[《纯 Rust 独立战斗引擎架构与脱 Python 推进指南 (docs/RUST_STANDALONE_ARCHITECTURE.md)》](docs/RUST_STANDALONE_ARCHITECTURE.md)（M0–M5 全阶段记录）
> - **代码索引与架构速查表**：[《代码索引与架构速查表 (CODEBASE_INDEX.md)》](CODEBASE_INDEX.md)

---

## 🌟 五层解耦纯 Rust Workspace 架构

```mermaid
flowchart TB
    subgraph L1 ["1. 官方数据与内存/分包层 (crates/hsr_data)"]
        D1["data/TurnBasedGameData\n(官方解包: ExcelOutput + ConfigAbility + ConfigCharacter + ConfigAI)"]
        D2["hsr_data\n(DataSource::{FileSystem, Memory} + AbilityIndex 二进制缓存 + 表现层剪枝 + Excel/Stage 编译)"]
    end

    subgraph L2 ["2. 战斗微内核与 ConfigAbility VM (crates/hsr_kernel)"]
        K1["builder.rs & simulator.rs & scheduler.rs & priority_table.rs\n(t=0 构建 + AV 调度 + PriorityConfig 全序轴 + 三条阶段栅栏)"]
        K2["entity.rs & status.rs & damage.rs & sp.rs\n(强类型 DeathState + 单状态账本 + 8 乘区/欢愉/击破/真伤)"]
        K3["vm/{ir,expr,target_alias,modifier_engine,predicates,death,executor,ops/*}.rs\n(严格模式 AST 解释器 + 6 大算子模块 + strict_unknown_tasks=true)"]
        K4["stage/{director,enemy_ai,runner}.rs\n(纯数据驱动波次/锁血/召唤/ConfigAI 状态机)"]
    end

    subgraph L3 ["3. 纯 V2 自动化对账层 (crates/hsr_reconcile)"]
        R1["v2_log.rs & oracle/{mod,enemy,replay,rng}.rs\n(Veritas V2 JSONL 解析 + 机械 RNG 先知提取)"]
        R2["golden_cases.rs & reconciler.rs & triage.rs\n(27 条黄金用例严格零钉齐对账 + 五类自动分流)"]
    end

    subgraph L4 ["4. CLI、搜轴、HTTP 服务与静态分包 (crates/hsr_cli)"]
        C1["reconcile / triage / inspect / query\n(并行对账、新日志分流与官方表/Hash 秒查)"]
        C2["freerun / beam / bench / serve / pack-web-data\n(多核轮转搜索 + 防死锁终结技 Beam Search + 9 端点 Web 后端 + 离线分包)"]
    end

    subgraph L5 ["5. WASM 与纯静态前端 (crates/hsr_wasm + web/)"]
        W1["hsr_wasm (wasm-bindgen)\n(WasmBattleEngine: 自由模拟 + 单步手操 + O(1) 任意步悔棋)"]
        W2["web/ (React + Vite + TypeScript)\n(simWorker.ts Web Worker + staticDataLoader.ts IndexedDB 缓存)"]
    end

    D1 --> D2
    D2 --> K1 & C1 & C2
    K1 <--> K2 & K3 & K4
    K1 --> R1 & R2 & C2 & W1
    R2 --> C1
    C2 -->|HTTP /api/* 或静态分包| W2
    W1 --> W2
```

### 核心子系统职责

1. **官方配置加载与双源存储 ([`crates/hsr_data/`](crates/hsr_data/src/lib.rs))**：
   - 支持 `DataSource::FileSystem`（本地进程级缓存 + `HSRABI01` 二进制索引缓存）与 `DataSource::Memory`（`MemoryDataStore`，零文件系统 IO，面向 `wasm32-unknown-unknown`）；
   - 加载期自动按白名单裁剪纯表现层节点（`prunable.rs`），保留 100% 战斗逻辑；
   - 自动解析 `DynamicValues.Floats`、星魂/行迹/光锥/遗器数值与关卡波次/AI。
2. **纯 Rust 微内核与 ConfigAbility VM ([`crates/hsr_kernel/`](crates/hsr_kernel/src/lib.rs))**：
   - `.NET` 32-bit 哈希与逆波兰 `PostfixExpr` 字节码求值器（`expr.rs`）；
   - `PriorityConfig` 全序轴（`priority_table.rs`）与单一队列事实源（`scheduler.rs`），落实亡语栅栏、无限波切波栅栏与单一排空入口；
   - `ModifierEngine`（12 种叠层语义、光环、`*Convert` 防自循环、Priority 回调升序分发）与严格模式 `TaskExecutor`（默认 `strict_unknown_tasks = true`，全量 `unhandled=0(0)`）；
   - 强类型 `DeathState` 状态机（`entity.rs` / `vm/death.rs`）。
3. **纯 V2 实机对账与分流 ([`crates/hsr_reconcile/`](crates/hsr_reconcile/src/lib.rs))**：
   - 纯 V2 (`schema_version == 2`) Veritas 事件流解析与机械随机先知提取（`oracle/`）；
   - 永久禁用 `replay_pin_next_player_turn`，严格零钉齐校验（AV 漂移 `> 0.015` 直接报错）。
4. **独立 CLI、Beam Search 排轴与 Web 后端 ([`crates/hsr_cli/`](crates/hsr_cli/src/main.rs))**：
   - `hsr reconcile` / `triage` / `inspect` / `query`：8 核并行全量 27 场对账、新日志自动分流与官方表/Hash 秒查；
   - `hsr freerun` / `bench`：基于 `TurnSimulator::clone()` 的多核轮转网格搜索与防死锁终结技时机 Beam Search；
   - `hsr serve`：托管 `web/dist` 与全部 9 个 `/api/*` 端点；
   - `hsr pack-web-data`：离线裁剪分包 `TurnBasedGameData` 为 `manifest.json` + 精简 JSON chunks（含 `--verify` 内存 vs 文件系统逐 bit 对账）。
5. **WASM 浏览器引擎与前端 ([`crates/hsr_wasm/`](crates/hsr_wasm/src/lib.rs), [`web/`](web/))**：
   - `hsr_wasm` 编译至 `wasm32-unknown-unknown`，在浏览器 Web Worker（`web/src/lib/simWorker.ts`）中无后端运行自由模拟与单步手操（支持 O(1) 任意步悔棋）；
   - `staticDataLoader.ts` 通过 `IndexedDB` + FNV-1a 内容哈希缓存按需拉取静态分包，兼容 `./data` 相对路径与外链 CDN。

---

## 🚀 常用命令速查

### 1. 编译与回归验收

```bash
# 编译纯 Rust release CLI
cargo build --release -p hsr_cli

# 全工作区单元测试（零告警）
cargo test --workspace

# 全量 27 条 V2 实机日志严格零钉齐对账
./target/release/hsr reconcile --all

# Windows 一键全量回归（cargo test + release build + 27/27 reconcile）
.\scripts\rust_check.ps1
```

### 2. 单关对账、新日志分流与官方秒查

```bash
# 单关聚焦调试（AV 截断 + 全乘区与时间线）
./target/release/hsr reconcile <log_substr> -v --av <av> --av-budget <av+1> --timeline

# 新实机日志首跑分流 / 检查基础信息
./target/release/hsr triage <log_path_or_substr>
./target/release/hsr inspect <log_substr> --av <av> --av-window 1.0

# 官方 Ability / Modifier / Template / Hash / Excel 秒查
./target/release/hsr query <SymbolOrSubstr> [--list] [--full]
./target/release/hsr query --hash <HashInt>
./target/release/hsr query --monster <MonsterID>
./target/release/hsr query --equip <EquipID>
./target/release/hsr query --buff <MazeBuffID>
./target/release/hsr query --battle-event <BattleEventID>
```

### 3. 自由模拟、并行排轴、Web 服务与 WASM 静态打包

```bash
# 自由模拟 + 全队轮转搜索 + 终结技时机 Beam Search
./target/release/hsr freerun <log_substr> --search --beam --beam-width 6 --av 200 --top 5

# 吞吐量与 TurnSimulator::clone() 确定性基准
./target/release/hsr bench <log_substr> --iters 16 --av 200

# 启动纯 Rust Web 服务（托管 web/dist + 全量 9 个 API 端点）
./target/release/hsr serve --port 8000

# 离线打包纯静态 Web 数据分包并做内存 vs 文件系统零误差校验
./target/release/hsr pack-web-data --out web/public/data --verify

# 构建 WASM 二进制 + JS 胶水 + 前端静态产物（Windows）
.\scripts\build_wasm.ps1 -PackData -BuildWeb
```

---

## 📁 目录结构

```text
StarRail-Combat-Simulator/
├── Cargo.toml                          # 根 Rust Workspace 配置
├── crates/
│   ├── hsr_data/                       # 官方 TurnBasedGameData 加载器、二进制索引与 MemoryDataStore
│   ├── hsr_kernel/                     # 纯 Rust 战斗微内核、ConfigAbility VM 与 Stage/AI 引擎（支持 WASM）
│   ├── hsr_reconcile/                  # 纯 V2 JSONL 解析、机械 RNG 先知提取、27 用例对账与分流器
│   ├── hsr_cli/                        # 独立 CLI（reconcile/triage/inspect/query/freerun/bench/serve/pack-web-data）
│   └── hsr_wasm/                       # wasm-bindgen 浏览器引擎（自由模拟 + 手操 + O(1) 悔棋）
├── web/                                # React + Vite + TypeScript 前端（含 Web Worker 与 IndexedDB 静态分包加载）
├── data/
│   ├── TurnBasedGameData/              # 【Git Submodule】官方游戏配置与 Excel 数值表（唯一真相源）
│   └── character_db_export.json        # 实机导出的账号角色配置与遗器词条库
├── battle_logs/                        # 官方实机录制 Veritas V2 JSONL 黄金日志（27 份）
├── docs/                               # 架构蓝图（KERNEL_EXECUTION_PIPELINE & RUST_STANDALONE_ARCHITECTURE）
├── scripts/                            # rust_check.ps1（全量回归）、build_wasm.ps1（WASM 打包）
├── record_battle.py                    # 独立的 Windows 实机录包脚本
├── AGENTS.md                           # 研发工程规范、五大防踩坑红线与收口门禁
└── CODEBASE_INDEX.md                   # 全仓代码索引与速查表
```
