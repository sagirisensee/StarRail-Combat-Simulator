# 纯 Rust 独立战斗引擎架构与脱 Python 推进指南

> **适用对象**：接手 `feat/rust-kernel` 分支的开发者与 Agent  
> **终态目标**：完全退役 Python 模拟器（`simulator/`）与 PyO3 胶水层（`hsr_py` / `rust_bridge.py`），形成零 Python 依赖的纯 Rust 战斗引擎、数据加载器、实机对账框架与 CLI/WASM 产物。  
> **当前基线（2026-12-15）**：
> - `rust/target/release/hsr reconcile --all`（纯 Rust 原生管线）：**27/27 PASS (`< 0.0001%`)**，**严格零钉齐**（禁用 `replay_pin_next_player_turn`，零 AV 漂移；最大总伤误差 `0.000008%`，最大单回合误差 `0.000072%`），`strict_unknown_tasks = true` 且全量 **`unhandled=0(0)`**，零角色/怪物 ID 硬编码；8 核并行全量耗时 **`7.52s`**（`index=254.8ms`，较初版 `138.46s` 提速 **18.4x**）。
> - 过渡期 PyO3 桥接层（`rust/hsr_py` / `simulator/vm/rust_bridge.py` / `scripts/rust_reconcile.py`）已正式退役移除。
> - `hsr freerun` / `hsr bench`（M4 纯 Rust 自由模拟与并行排轴搜索）：支持 `--from-log` / `--config` / `--dump-config` / `--timeline` / `--json` / `--search`，实测 256 组合并行排轴搜索耗时 **`6.26s`**（`24.44ms/sim`，**`40.9 sims/s`**，8 核），clone 确定性校验 `det=OK`。
> - `cargo test --manifest-path rust/Cargo.toml -p hsr_kernel -p hsr_data -p hsr_reconcile -p hsr_cli`：**48/48 PASS**，零编译告警。

---

## 1. 当前架构债清单

M0 与 M1（27/27 零误差零钉齐对齐）均已完成，后续重心转向 **M2（模块化重构与门禁收口）→ M3（纯 Rust 数据层与 CLI 脱 Python）→ M4（退役 Python 与并行搜索/WASM）**。当前待解架构债如下：

| # | 架构债 | 当前状态 | 影响与目标 |
| :--- | :--- | :--- | :--- |
| 1 | **数据与回放仍依赖 Python 胶水** | `simulator/vm/rust_bridge.py` 读取 `TurnBasedGameData`、解析 V2 JSONL 与抽取 `AutoRng`，经 `hsr_py` 注入 Rust | 在 `hsr_data` + `hsr_reconcile` + `hsr_cli` 中原生实现，彻底删除桥接层 |
| 2 | **超大单文件膨胀** | ✅ 已拆分：`vm/executor.rs`（18,839 → 8,228 行，拆出 `vm/ops/*.rs`、`vm/death.rs`、`vm/replay_oracle.rs`、`vm/world_traits.rs`）、`simulator.rs`（6,936 → 2,276 行，拆出 `stage/*.rs`、`replay.rs`） | 持续按需细化 `executor.rs` 主分发体 |
| 3 | **`BattleWorld` 回放/诊断状态耦合与双轨 `pending_*`** | ✅ 已完成：已消除 `pending_*` 双轨窗口（VM 直写 `scheduler.staging_intents` + `scheduled_payloads`）；诊断字段收拢至 `diag::BattleDiagState`（`world.diag`），回放 Oracle 字段收拢至 `vm::replay_oracle::ReplayOracleState`（`world.oracle`） | 已解耦 |
| 4 | **实体死亡/悬停状态平铺** | 已引入强类型 `DeathState` 枚举与 `Entity::death_state()` / `clear_limbo_flags()`，并移除死字段 `limbo_pending` | 后续逐步将平铺布尔字段替换为单一 `DeathState` 存储 |
| 5 | **未知节点默认静默放行 & 零星遗留特判** | ✅ 已完成：40 类未处理节点全量审计（347 表现层 + 26 审计混淆无操作进 `vm/prunable.rs`，补齐 `HCKGHEOLECJ` 与 `StackCrazyAIBehavior`），开启 `strict_unknown_tasks = true`，Griffin 与选卡特判已清零 | 保持全量 `unhandled=0(0)` 严格门禁 |

---

## 2. 终态纯 Rust 架构设计

### 2.1 目标 Workspace 分层（零 Python 依赖）

```text
rust/
├── Cargo.toml
├── hsr_kernel/            # [核心] 纯计算战斗微内核（零文件系统 IO、零 Python，支持 Native + WASM）
│   └── src/
│       ├── lib.rs
│       ├── entity.rs          # Entity + 强类型 DeathState 状态机
│       ├── expr.rs            # .NET 32-bit Hash + PostfixExpr 零分配求值器
│       ├── priority_table.rs  # 官方 PriorityConfig.json 全序轴 + 动态 override
│       ├── sp.rs              # 战技点池
│       ├── damage.rs          # 8 乘区 + 欢愉笑点 + 击破 + 真实伤害
│       ├── status.rs          # 单状态账本动态属性聚合
│       ├── scheduler.rs       # 四层队列 + 三条阶段栅栏（唯一调度真源）
│       ├── vm/
│       │   ├── ir.rs              # 预编译 Ability / Modifier / Template IR
│       │   ├── prunable.rs        # 纯表现层节点裁剪白名单（区分机械算子与表现节点）
│       │   ├── modifier_engine.rs # 12 种 StackingType、*Convert 隔离、生命周期回调
│       │   ├── target_alias.rs    # TargetAlias / TargetType 集合运算与修饰符
│       │   ├── predicates.rs      # By* 谓词求值
│       │   ├── death.rs           # 死亡收口管线（OnBeforeDying -> Limbo -> OnDeathrattle -> ListenDie）
│       │   ├── executor.rs        # TaskExecutor 控制流分发与上下文管理（<= 2000 行）
│       │   └── ops/
│       │       ├── combat.rs      # 伤害、削韧、治疗、护盾、能量
│       │       ├── modifier.rs    # Modifier 增删叠层、ModifyDamageData、欢愉点、战技点
│       │       ├── turn.rs        # 拉推条、TurnInsertAbility/Action、AbortInsertAbility、阿哈时刻
│       │       ├── stage.rs       # 召唤、转阶段、关卡 Ability、波次事件
│       │       └── dynamic.rs     # 动态变量、属性读写、表达式与随机分支
│       ├── stage/
│       │   ├── director.rs        # 关卡导演（波次切换栅栏、轮次边界、BattleEvent 调度）
│       │   ├── wave_modes.rs      # MoC / 异相仲裁等波次模式
│       │   ├── enemy_ai.rs        # 数据驱动 ConfigAI 解析与执行
│       │   └── runner.rs          # 实体/波次/召唤蓝图实例化
│       ├── replay.rs          # 确定性回放计划与随机先知接口（Trait，不绑定 JSONL 格式）
│       ├── diag.rs            # 结构化逐动诊断钩子（乘区分解、事件时间线、未实现节点统计）
│       └── simulator.rs       # TurnSimulator 主循环（<= 1500 行）
│
├── hsr_data/              # [数据层] 直读 data/TurnBasedGameData/ + 二进制索引缓存（rkyv/bincode）
│   └── src/               # 取代 Python GameDataLoader、stage_data_loader 与 rust_bridge.py
│
├── hsr_reconcile/         # [对账层] 原生 V2 JSONL 解析、AutoRngOracle 提取、对账报告与五类分流器
│   └── src/               # 取代 simulator/vm/reconcile/ 与 scripts/rust_reconcile.py
│
├── hsr_cli/               # [工具层] 独立二进制：reconcile / diff / triage / inspect / bench / freerun
│   └── src/main.rs        # 一条命令跑完 27 份日志（目标 < 1 秒），支持 rayon 并行搜索
│
└── hsr_py/                # [过渡期] PyO3 薄壳（M3 完成后整包删除，不再新增业务逻辑）
```

### 2.2 四条核心架构设计原则（不可妥协）

1. **单一队列事实源（消除 `pending_*` 窗口）**：`TurnInsertAbility` / `TurnInsertAction` / `StartElationTime` 在 VM 执行期直接写入 `scheduler.staging_intents`，彻底删除 `BattleWorld.pending_*` 与 `flush_pending_inserts()`。
2. **强类型 `DeathState` 状态机**：收拢 `Entity` 死亡/悬停字段；纯 Rust 内核只走官方 `ConfigAbility`（`Local_SPAdd` + `OnListenCharacterDie`）单一路径，严禁移植历史兼容壳。
3. **严格模式门禁（`strict_unknown_tasks = true`）**：表现层节点在 `vm/prunable.rs` 编入白名单于编译期剪枝；对账与测试默认拦截未知机械节点，严禁静默 no-op。
4. **微内核零硬编码 & 严格零钉齐**：`hsr_kernel` 内严禁角色名、中文怪名、玩家 UID 或单场随机序列；回放对账永久禁用 `replay_pin_next_player_turn`，任何 AV 漂移（`> 0.015`）直接报错暴露。

---

## 3. 分阶段推进路线图（M0 → M4）

### M0 & M1：诊断地基 + 27/27 零钉齐全量归零（已完成 ✅）
- [x] **M0 诊断与截断能力**：`hsr_kernel` 导出 `unhandled_task_counts`、`damage_diag_records`、`delay_diag`（受 `diag_trace_enabled` 守卫，默认关闭零开销）；`scripts/rust_reconcile.py` 支持 `--av` / `--av-budget` 逐动乘区比值 $R$ 对照。
- [x] **M1 27/27 V2 实机日志全量归零**：完成 `ByIsCharacterChangeTarget`、击破护盾吸收、转阶段韧性减伤恢复、`Retarget` 跨迭代 `SetActionDelay(0)` 排序、`ModifyCurrentSkillDelayCost` 清理 `skip_reset_dist_on_turn_end`、`ReferenceModifierName` 按实际 `ModifierName` 查官方 `StatusConfig`（`StatusType` / `CanDispel`）等修复，并永久禁用 `replay_pin_next_player_turn`，实现 **27/27 PASS (`< 0.0001%`)、零 AV 漂移**。

### M2：遗留特判清理、内核模块化拆分与严格门禁（已完成 ✅）
在 27/27 PASS 回归保护下，按以下顺序小步推进：
- [x] **清理遗留硬编码与通用化选卡 Oracle**：
  - 移除 `executor.rs` 中 `MMonster_W4_Griffin_00_Debuff_Avatar_Status` 特判，改由 `has_enemy_cast_trigger_death_modifier` 配置标记驱动。
  - 通用化 `scripts/rust_reconcile.py` 与 `auto_rng.py` 的选卡 Buff Oracle（从 `ShowBattleCardBuffSelection` 分组的 `MazeBuffID -> InBattleBindingKey` 自动推断）。
- [x] **审计 40 类未处理节点并开启 `strict_unknown_tasks = true`**：
  - 新建 `vm/prunable.rs`（347 表现层白名单 + 26 审计混淆无操作节点），原生补齐 `HCKGHEOLECJ`（`AttachInsertCustomTagWhitelist`）与 `RPG.GameCore.StackCrazyAIBehavior`，默认开启 `strict_unknown_tasks = true`，全量 27 场 **`unhandled=0(0)`**。
- [x] **模块化拆分超大单文件**：
  - `vm/executor.rs`（18,839 → 8,228 行）→ 拆出 `vm/death.rs`、`vm/replay_oracle.rs`、`vm/world_traits.rs` 与 `vm/ops/{combat,modifier,turn,stage,dynamic}.rs`。
  - `simulator.rs`（6,936 → 2,276 行）→ 拆出 `stage/{director,enemy_ai,runner}.rs` 与 `replay.rs`。
- [x] **解耦 `BattleWorld` 与收拢状态机（已完成 ✅）**：
  - [x] 全量诊断向量（`infinite_spawn_diag`、`defer_kill_diag`、`debuff_stack_diag`、`delay_diag`）均受 `diag.trace_enabled` 守卫零开销。
  - [x] 在 `entity.rs` 引入强类型 `DeathState` 枚举与 `death_state()` / `clear_limbo_flags()`，并移除死字段 `limbo_pending`。
  - [x] 消除 `pending_*` 双轨窗口（直写 `scheduler.staging_intents` + `world.scheduled_payloads`），并剥离 `BattleDiagState`（`diag.rs`）与 `ReplayOracleState`（`vm/replay_oracle.rs`）。
- **验收门禁**：每完成一项独立重构即跑 `cargo test` + `rust_reconcile.py --all`，保持 **27/27 PASS**、零编译告警。

### M3：原生数据层与对账 CLI（已完成 ✅）
- [x] **搭建 `rust/hsr_data` 与原生 `builder.rs`**：直读 `TurnBasedGameData`（Excel/Character/Stage/AI/Template/`TextMapCHS` 忆灵名流式解析）与二进制索引缓存、进程级共享 JSON 缓存，零角色/怪物 ID 硬编码。
- [x] **搭建 `rust/hsr_reconcile` 与 `rust/hsr_cli`**：原生 V2 JSONL 解析、`oracle/{mod,enemy,replay,rng}.rs` 模块化拆分与 `hsr reconcile --all` 27 场并行对账。
- [x] **纯 Rust 27/27 零误差对齐与热路径提速**：零 Python 环境下 `hsr reconcile --all` 达成 **27/27 PASS (`< 0.0001%`)**、`unhandled=0(0)`、严格零钉齐；引入 O(1) `modifier_index`/`template_index`、零监听事件 fast-path、`Arc<[Value]>` 任务列表共享与进程级 Excel JSON 缓存，8 核全量耗时由 `138.46s` 降至 **`8.09s`**（提速 **17.1x**），Rust 单元测试 **45/45 PASS**（零告警）。

### M4：并行排轴搜索、纯 Rust Web 后端、WASM/B站 Toy 与退役 Python（进行中 🚧）
- [x] **纯 Rust 自由模拟、多核并行排轴搜索与吞吐量基准（`hsr freerun` / `hsr bench`）**：在 `hsr_reconcile` 导出 `build_freerun_spec_from_v2_log`，在 `hsr_cli` 实现单跑/时间线/JSON 导出、基于 `t=0` `TurnSimulator::clone()` 的多核笛卡尔积排轴搜索（`--search --policies --top --policy Name=X` 固定局部角色）以及 `hsr bench` 吞吐量与 clone 确定性基准测试。
- [x] **清理过渡期桥接层**：已移除 `rust/hsr_py`、`simulator/vm/rust_bridge.py`、`simulator/test_rust_kernel_parity.py` 及过渡期 Python 对账脚本（`rust_reconcile.py` / `rust_parity_matrix.py` / `rust_distance_probe.py`），并将 `scripts/rust_check.ps1` 切换为纯 Rust `cargo test` + `hsr reconcile --all`。
- [x] **纯 Rust HTTP Web 服务（`hsr serve`）**：在 `rust/hsr_cli/src/server.rs` 完整实现前端所需的全部 9 个 API 端点（`/api/health`、`/api/samples`、`/api/logs/analyze`、`/api/logs/reconcile`、`/api/simulate`、`/api/export`、`/api/optimize` SSE、`/api/sensitivity`、`/api/manual/step`）以及 `web/dist` 静态托管，全面替代 Python FastAPI 后端。
- [x] **Rust `freerun` 防死锁终结技时机 Beam Search（`rust/hsr_cli/src/beam.rs`）**：
  - 彻底摒弃旧 Python `plan.py` 的严格等值 `(wave, action_index)` 死锚，基于 `TurnSimulator::clone()` 在每个终结技就绪窗口直接分支（`Cast` 立即施放 vs `Hold` 延后至下一回合自动重评，数学上零死锁），并以多核并行 `auto_ult = true` 完整 rollout 前瞻打分剪枝，严格保证结果 `>= auto_ult` 基线（实测 `battle_20261026_062503` 总伤 `+31.2%` / `+797万`、`battle_20261114_155925` `+4.1%` / `+21万`）。
  - 已同时接入 `hsr freerun --beam [--beam-width W] [--max-windows M]`（支持与 `--search` 串行组合）以及 `POST /api/optimize` SSE 第二阶段（`phase: "beam"`）。
- [x] **纯 Rust 官方查表 CLI（`hsr query`）**：在 `rust/hsr_cli/src/query.rs` 替代原 `scripts/inspect_ability.py`，支持 Ability/Modifier/Template 符号检索、`--hash` 反查 `.NET` Hash 以及 `--buff`/`--equip`/`--monster`/`--battle-event` 官方表秒查。
- [x] **正式退役旧 Python 引擎与后端**：已移除 `simulator/`、`server/`、`sync_from_hoyolab.py`、`pytest.ini`、`requirements.txt` 及全部旧 Python 对账/分析脚本（仅保留独立的 Windows 实机录包脚本 `record_battle.py` 与 `scripts/rust_check.ps1`），实现本地开发、对账、搜轴与 Web 服务 **100% 脱 Python**。
- [x] **M5 第一阶段：`hsr_data` 内存加载解耦、`wasm32` 编译打通与 `hsr pack-web-data` 离线分包**：
  - 在 `crates/hsr_data/src/store.rs` 引入 `DataSource::{FileSystem, Memory}` 与 `MemoryDataStore`（支持增量合并 `excel_rows` / `files` / `servant_names` / `monster_names`），`ExcelTables` / `AbilityIndex` / `GameDataLoader` 全链路支持零文件系统内存加载（`GameDataLoader::new_memory()` + `load_web_chunk_bytes()`），`hsr_data` 与 `hsr_kernel` 通过 `cargo check --target wasm32-unknown-unknown` 零告警编译。
  - 在 `crates/hsr_cli/src/pack_web_data.rs` 实现 `hsr pack-web-data [--out <dir>] [--avatars ...] [--stages ...] [--verify]`，离线将 `TurnBasedGameData` 裁剪剪枝并拆分为 `manifest.json` + `core.json` + `equipment.json` + `relics.json` + `avatars/<id>.json` + `stages/<id>.json`（支持动态 `CreateBattleEvent` 发现与 `--verify` 内存 vs 文件系统逐 bit 对账校验）。
- [x] **M5 第二阶段：新增 `crates/hsr_wasm`（`wasm-bindgen`）与 `web/` Web Worker 纯静态零后端集成**：
  - 在 `crates/hsr_wasm/src/lib.rs` 实现 `WasmBattleEngine`（`load_chunk` / `has_chunk` / `stats_json` / `simulate_json` / `manual_start_json` / `manual_step_json` / `manual_undo_json`），基于 `TurnSimulator::clone()` 提供 O(1) 任意步悔棋。
  - 在 `web/src/lib/` 新增 `staticDataLoader.ts`（`IndexedDB` + FNV-1a 内容哈希缓存，支持 `./data` 相对路径与外链 CDN）、`simWorker.ts`（独立 Web Worker）与 `wasmEngine.ts`（Promise 客户端），并提供一键构建脚本 `scripts/build_wasm.ps1`。

---

## 4. 构建与对账命令速查（纯 Rust）

### macOS / Linux
```bash
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"

# 1) Rust 全工作区单元测试
cargo test --workspace

# 2) 编译纯 Rust release CLI
cargo build --release -p hsr_cli

# 3) 全量 27 条 V2 实机日志严格零钉齐对账（8 核 ~8s）
./target/release/hsr reconcile --all

# 4) 自由模拟 / 并行排轴搜索 / 吞吐基准 / 启动 Web 服务
./target/release/hsr freerun battle_logs/<log>.jsonl --search --beam --top 5
./target/release/hsr bench battle_logs/<log>.jsonl --iters 16
./target/release/hsr serve --port 8000
```

### Windows PowerShell
```powershell
# 一键全量回归（cargo test + release build + 27/27 reconcile）
.\scripts\rust_check.ps1

# 启动纯 Rust Web 服务（托管 web/dist + 全量 API）
.\target\release\hsr.exe serve --port 8000
```
