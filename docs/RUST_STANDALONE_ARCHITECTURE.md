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

### M4：并行排轴搜索、WASM/B站 Toy 接入与退役 Python（进行中 🚧）
- [x] **纯 Rust 自由模拟、多核并行排轴搜索与吞吐量基准（`hsr freerun` / `hsr bench`）**：在 `hsr_reconcile` 导出 `build_freerun_spec_from_v2_log`，在 `hsr_cli` 实现单跑/时间线/JSON 导出、基于 `t=0` `TurnSimulator::clone()` 的多核笛卡尔积排轴搜索（`--search --policies --top --policy Name=X` 固定局部角色）以及 `hsr bench` 吞吐量与 clone 确定性基准测试。
- [x] **清理过渡期桥接层**：已移除 `rust/hsr_py`、`simulator/vm/rust_bridge.py`、`simulator/test_rust_kernel_parity.py` 及过渡期 Python 对账脚本（`rust_reconcile.py` / `rust_parity_matrix.py` / `rust_distance_probe.py`），并将 `scripts/rust_check.ps1` 切换为纯 Rust `cargo test` + `hsr reconcile --all`。
- [ ] **Rust `freerun` 排轴与搜索防死锁规范（严禁复刻旧 Python `plan.py` 死锚坑）**：
  - **禁止严格等值死锚**：大招延大锚点不得采用 `wave == anchor.wave && action == anchor.action` 的永久拦截逻辑（旧 Python `plan.py` 中一旦受击回能/行动顺序错开 1 动，首大错过窗口便永久卡死并连带锁死后续全部大招，导致导入轴伤害跌 3 倍）；凡带波次/行动序号约束的锚点必须具备**过期自动放行（`>` 自动解锁）**保底。
  - **状态分支搜索优先**：搜轴与大招时机优化统一基于 `TurnSimulator::clone()` + 多核并行做决策点分支搜索（Beam Search：满能即开 vs 捏到下个关键窗口），导入实机轴仅作基线对照或软窗口参考，严禁死绑脆弱的 `(actor, action_count, wave)` 元组做局部微调。
- [ ] **`hsr_data` 内存加载改造 + `hsr pack-web-data` + `rust/hsr_wasm`（直连 B站 Toy 纯静态前端）**：
  - `hsr_data` 支持从内存字节 / 分块 JSON 加载（解耦 `std::fs`，满足 `wasm32-unknown-unknown` 编译）。
  - 在 `hsr_cli` 新增 `pack-web-data`：离线将 `TurnBasedGameData` 裁剪剪枝并按角色/光锥/关卡拆分为精简静态 chunk + `manifest.json`（整包压在 15MB 以内，同时支持 B站 Toy 内置 `./data` 相对路径与外链 CDN + `IndexedDB` 缓存按需拉取）。
  - 新增 `rust/hsr_wasm`（`wasm-bindgen`），在浏览器 Web Worker 中运行无日志自由模拟与单步手操（支持基于 `TurnSimulator::clone()` 的任意步回退/悔棋），使 `web/` 彻底脱 Python、零后端可打包上线 B站 Toy。
- [ ] **退役 Python 与切换 CI（收尾）**：待 `hsr_wasm` 与 `hsr freerun` 稳定后，统一退役 `rust/hsr_py`、`simulator/vm/rust_bridge.py` 及旧 `simulator/`，CI / `scripts/rust_check.ps1` 全面切至 `cargo test` + `hsr reconcile --all`。

---

## 4. 构建与对账命令速查

### macOS（Apple Silicon / Python 3.13）
```bash
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
export PYO3_PYTHON=/usr/local/bin/python3
export RUSTFLAGS="-C link-arg=-undefined -C link-arg=dynamic_lookup"

# 1) Rust 单元测试
cargo test --manifest-path rust/Cargo.toml -p hsr_kernel -p hsr_data -p hsr_reconcile --lib

# 2) 编译 release 并部署扩展
cargo build --release --manifest-path rust/Cargo.toml -p hsr_py && \
  cp rust/target/release/libhsr_kernel.dylib \
  "$HOME/Library/Python/3.13/lib/python/site-packages/hsr_kernel/hsr_kernel.cpython-313-darwin.so"

# 3) 单关聚焦调试 / 全量 27 条严格零钉齐回归
/usr/local/bin/python3 scripts/rust_reconcile.py <log_substr> --av <av> --av-budget <av+1>
/usr/local/bin/python3 scripts/rust_reconcile.py --all
```

### Windows PowerShell
```powershell
# 1) Rust 单元测试
cargo test --manifest-path rust/Cargo.toml -p hsr_kernel -p hsr_data -p hsr_reconcile --lib

# 2) 编译并安装新版 hsr_py release wheel
maturin build --release --manifest-path rust/hsr_py/Cargo.toml --interpreter python
if ($LASTEXITCODE -eq 0) { pip install --force-reinstall --no-deps rust\target\wheels\hsr_kernel-0.1.0-cp312-cp312-win_amd64.whl }

# 3) 单关聚焦调试 / 全量 27 条严格零钉齐回归
python scripts/rust_reconcile.py <log_substr> --av <av> --av-budget <av+1>
python scripts/rust_reconcile.py --all
```
