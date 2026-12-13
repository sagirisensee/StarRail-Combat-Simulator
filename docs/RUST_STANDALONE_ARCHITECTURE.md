# 纯 Rust 独立战斗引擎架构与脱 Python 推进指南

> **适用对象**：接手 `feat/rust-kernel` 分支的开发者与 Agent  
> **终态目标**：完全退役 Python 模拟器（`simulator/`）与 PyO3 胶水层（`hsr_py` / `rust_bridge.py`），形成零 Python 依赖的纯 Rust 战斗引擎、数据加载器、实机对账框架与 CLI/WASM 产物。  
> **基线日期**：2026-12-13（`cargo test --manifest-path rust/Cargo.toml --lib` **27/27 PASS**；`python scripts/rust_reconcile.py --all` **8/27 PASS `<0.0001%`**，27/27 零崩溃）

---

## 1. 现状诊断与架构债清单

经过前期 Phase 1–3 迁移，`rust/hsr_kernel` 已具备完整的微内核、VM 执行器、调度器与多波次回合循环，实测单场模拟可达 **0.4–2ms**。但要实现“彻底脱 Python、只留 Rust”，当前代码存在五项必须正视的架构债：

| # | 架构债 | 当前状态 | 脱 Python 风险 |
| :--- | :--- | :--- | :--- |
| 1 | **数据与回放仍依赖 Python 胶水** | `simulator/vm/rust_bridge.py` 负责读取 `TurnBasedGameData`、解析 V2 JSONL 与抽取 `AutoRng` 随机真值，再经 `hsr_py` 注入 Rust | 无法独立运行；桥接字段易漂移，排查成本高 |
| 2 | **单文件严重膨胀** | `vm/executor.rs`（~15,600 行）、`simulator.rs`（~6,100 行）混杂了六大类 Ops、死亡收口、AI、关卡导演与回放逻辑 | 多人/多 Agent 并行改动极易冲突，审查与定位困难 |
| 3 | **`BattleWorld.pending_*` 与 `ActionScheduler` 双轨缓冲** | VM 执行期把 `TurnInsertAbility` / `TurnInsertAction` / `StartElationTime` 先暂存在 `BattleWorld`，帧末再由 `BattleSimulator::flush_pending_inserts()` 刷进 `scheduler` | 凡是在执行期查询调度状态的逻辑若漏扫 `pending_*`，就会在缓冲窗口内产生时序 bug（2026-12-13 已先在 `BattleWorld` 统一查询入口止血） |
| 4 | **实体死亡/悬停状态平铺** | `in_deathrattle_limbo` / `elation_insert_limbo` / `pending_deathrattle_actions` / `deferred_listen_die*` / `deathrattle_stripped` 等字段平铺在 `Entity` 上 | 容易漏清状态或破坏不变量 |
| 5 | **未知节点默认静默放行 & 缺原生诊断** | `strict_unknown_tasks` 默认关闭；缺少对等 Python `diff_log_turn.py` 的 Rust 原生逐动乘区/事件时间线诊断 | 19 份未对齐日志容易陷入盲猜 |

### 2026-12-13 已完成的前置收口（接手基线）
- **已通过 8/27 黄金用例基线（零回退红线）**：`battle_20261203_014306`、`battle_20261114_155925`、`battle_20261207_044913`、`battle_20261207_045350`、`battle_20261207_045951`、`battle_20261124_085116`、`battle_20261124_085908`、`battle_20261124_090259`。
- **追击/插队技能 `SPBase` 回能对齐**：`rust_bridge.py` 补齐初始实体与忆灵蓝图的 ability -> `SPBase` 映射，`simulator.rs` 的 `ScheduledPayload::Ability` 绑定 `active_skill_sp_base` 并在未显式回能时补发 `sb * err`（打通 `battle_20261124_085116`）。
- **同步 Python `e25805a8` 核心语义**：削韧 `<= 1e-6` 归零、`is_indirect` 攻击钩子与回能屏蔽、`OnAfterAttack` 敌方寄生类 Modifier 靠后排序、扩散邻位池保留未离阵 `pending_dead` 敌方、`SetDynamicValueByModifierValue` 的 `ReadTargetType -> TargetType` 回退、`has_pending_dead_insert_abort` 补怪栅栏、欢愉技切波让位栅栏、`blocked_player_owner` 我方大招拦截。
- **`BattleWorld` 统一待执行查询单一事实源**：`count_pending_actions()`、`has_pending_elation_insert()`（覆盖 `scheduler` + `pending_elation_starts` + `pending_inserts`）、`abort_pending_actions()`。
- **死亡与协同亡语栅栏收口**：移除 `drain_dying_entities()` 对 `defer_insert_death_if_needed` 的整体跳过；补齐 `MonsterDeathRattleTogether` 全局协同亡语栅栏（`pending_deathrattle_together`）；补齐 `RPG.GameCore.AbortInsertAbility` 算子、`Entity.elation_insert_limbo` 与 `CanRunOnUnselectableTarget` 入队前预检，`allow_limbo` 收敛为严格按官方 `OwnerAliveState` 判定。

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

1. **单一队列事实源（消除 `pending_*` 窗口）**
   - 终态架构下，`TurnInsertAbility` / `TurnInsertAction` / `StartElationTime` 在 VM 执行期应直接产出带 payload 的 `ScheduledActionIntent` 并写入 `scheduler.staging_intents`（可通过将 `scheduled_payloads` 与 `scheduler` 同置于 `BattleWorld` 实现）。
   - 彻底删除 `BattleWorld.pending_inserts` / `pending_insert_actions` / `pending_elation_starts` 与 `flush_pending_inserts()`，保证“入队即对调度器可见”，从根源消灭缓冲窗口不对称。
2. **强类型 `DeathState` 状态机，拒绝复制 Python 历史兼容壳**
   - 将 `Entity` 上所有死亡/悬停字段收拢为 `pub death: DeathState`，只允许通过受控方法（`enter_limbo`、`inc_action`、`dec_action`、`finalize`、`reset`）变更状态。
   - **严禁移植 Python `effects.py` 的 `deferred_defeat_killer` 与 10 点兜底击杀回能**；纯 Rust 内核只走官方 `ConfigAbility`（`Local_SPAdd` + `OnListenCharacterDie`）单一路径。
3. **严格模式门禁（`strict_unknown_tasks = true`）**
   - 纯表现层节点（动画/音效/镜头/UI）统一登记在 `vm/prunable.rs` 白名单并在 IR 编译期直接剪枝。
   - 对账与测试默认开启 `strict_unknown_tasks = true`（或强制断言 `unhandled_task_counts.is_empty()`），遇到未实现的机械语义节点直接报错暴露，**严禁静默 no-op**。
4. **微内核零硬编码**
   - `hsr_kernel` 内严禁出现具体角色名、中文怪名、玩家 UID 或单场随机序列；所有机制（包括多动、召唤、转阶段、击破、欢愉技）必须完全由官方 JSON 配置驱动。

---

## 3. 分阶段推进路线图（M0 → M4）

### M0：诊断与门禁地基（1–2 天，最高优先级）
目标：让后续每一次单关排障从“盲猜”变成“秒级数学定位”。
- [ ] **打开未实现节点门禁与截断运行**：在 `hsr_py` 导出 `unhandled_task_counts()`，并在 `rust_reconcile.py` 每次运行末尾强制打印本场触发的未实现算子清单，同时支持 `--av-budget <av>` 提前截断，快速区分“缺算子”还是“乘区/时序错”。
- [ ] **补齐 Rust 侧逐动乘区诊断 (`diag.rs`)**：在伤害结算点记录 `av / actor / target / ability / base / dmg_boost / def / res / vuln / dmg_red / broken / crit / final_dmg`，通过 `hsr_py` 导出 `damage_diag_records()`，在 `rust_reconcile.py` 中支持按 `--av <av>` 输出与 GT 的比值 $R = \text{GT} / \text{RS}$，等价替代 Python 的 `diff_log_turn.py --av ... --timeline`。
- [ ] **验收门禁**：`cargo test` 全绿；已通过的 **8/27** 零回退。

### M1：27/27 V2 实机日志全量 `<0.0001%` 归零（核心攻坚）
目标：在切换数据层之前，先把 `hsr_kernel` 的战斗语义打到 27/27 全绿。

**推荐推进顺序（按投资回报率从高到低，严禁多关并行）**：
1. **第一梯队（离过线最近，快速拿正反馈）**：
   - `battle_20261128_031017`（当前首分歧 `av=48.07`，`err=3.35%`，`tot_err=12.37%`）
   - `battle_20261126_060855`（当前首分歧 `av=60.40`，`tot_err=30.95%`）
2. **第二梯队（高频通用机制，修 1 处连带修一片）**：
   - `battle_20261203_031656` 与 `battle_20261211_140857`（两份日志都在 **`av = 0.00` 开局差 `~9.7%`**，说明是开局静态面板/光环/欢愉乘区或首动 Buff 缺失，修完直接解锁两份欢愉/新机制长轴日志）
   - `battle_20261122_023506` / `023749` / `193501` / `232910` / `233304` / `233727`（同关卡族，修通通用机制后成组过线）
   - 重点排查历史已知高危缺口：`DamageStance` 显式削韧节点、`StackShield`/`RemoveShield` 护盾族、`DestroyBattleCharacter`、`GoNextTargetInList`。
3. **第三梯队（长轴与特殊机制收尾）**：
   - `battle_20261025_131019` / `1026_062503` / `1101_171232` / `1027_012050`
   - `battle_20261115_041608`、`1130_060208`、`1203_030952`、`1128_033442`、`1128_032529`

- **验收门禁**：`python scripts/rust_reconcile.py --all` 达成 **27/27 PASS (`total_err < 0.0001%`, `max_turn_err < 0.0001%`)**，且 `unhandled_task_counts == 0`。

### M2：内核模块化拆分与双轨消除
目标：在 27/27 黄金回归保护下安全重构，把代码整理到长期可维护状态。
- [ ] 按 §2.1 目录结构将 `vm/executor.rs` 拆分为 `vm/executor.rs` + `vm/death.rs` + `vm/ops/{combat,modifier,turn,stage,dynamic}.rs`。
- [ ] 将 `simulator.rs` 拆分为 `simulator.rs` + `stage/{director,wave_modes,enemy_ai,runner}.rs` + `replay.rs`。
- [ ] 将 `scheduled_payloads` 并入 `BattleWorld`，让 VM 执行期直接写入 `scheduler.staging_intents`，彻底删除 `pending_inserts` / `pending_insert_actions` / `pending_elation_starts` 与 `flush_pending_inserts()`。
- [ ] 将 `Entity` 死亡/悬停字段收拢为 `pub death: DeathState`。
- **验收门禁**：每完成一个子拆分即跑一次 27/27 回归，保持 **27/27 PASS**、零编译告警。

### M3：原生数据层与对账 CLI（彻底脱 Python）
目标：完全不依赖 Python 即可加载官方数据并跑通全部 27 份 V2 黄金日志。
- [ ] 新建 `rust/hsr_data`：以只读方式直读 `data/TurnBasedGameData/`（严禁修改官方数据目录；覆盖角色、光锥、遗器、怪物、关卡、MazeBuff、BattleEvent、Ability/Modifier/Template JSON），使用 `rkyv` 或 `bincode` 落盘二进制缓存（按目录 mtime 失效），替代 `GameDataLoader` 与 `rust_bridge.py`。
- [ ] 新建 `rust/hsr_reconcile`：以纯声明式清单 `battle_logs/golden_cases.toml` 管理全部 27 份黄金用例元数据，实现 V2 JSONL 流式解析、`AutoRngOracle`（暴击/弹射/点名/召唤真值提取）、`ReconcileReport` 与五类自动分流器（未实现节点 / 时序错配 / 随机真值缺失 / 数值乘区偏差 / 补发泄漏）。
- [ ] 新建 `rust/hsr_cli`：提供以下子命令：
  - `hsr reconcile [--all | <log_substr>] [--av-budget <f64>]`
  - `hsr diff <log> --av <f64> --timeline --summary`
  - `hsr triage <log>`
  - `hsr inspect <symbol | --hash | --buff | --monster | --equip>`
- **验收门禁**：`cargo run --release -p hsr_cli -- reconcile --all` 在零 Python 环境下 **27/27 PASS (`<0.0001%`)**，全量总耗时 `< 2s`（含并行）。

### M4：退役 Python 与上层接入
目标：清理过渡期代码，释放纯 Rust 性能红利。
- [ ] 删除 `rust/hsr_py`、`simulator/vm/rust_bridge.py` 及退役的 Python 模拟器代码，CI 全面切换至 `cargo test` + `hsr_cli reconcile --all`。
- [ ] 在 `hsr_kernel` + `rayon` 上实现原生 FreeRun 多核并行排轴搜索（`hsr freerun`）。
- [ ] 为 `web/` 前端提供 `hsr_wasm`（浏览器端零延迟模拟）或轻量 Rust HTTP 服务。

---

## 4. 接手人日常排障 SOP 与命令速查

### 4.1 强制排障纪律（防内卷与返工）
1. **单关聚焦**：一次只盯 1 份日志，未把该日志压到 `<0.0001%` 前绝不跨关跳来跳去。
2. **永远先看最早分歧 AV**：后面的 `err=100%` 90% 都是前序血量、韧性、击杀时机滚出来的雪崩；只看第一个 `err >= 0.01%` 的 AV。
3. **先算比值 $R = \text{GT} / \text{RS}$，再动代码**：
   - $R \approx 0.9000$ 或 $1.1111$ → 韧性减伤（未破韧 vs 破韧）不一致；
   - $R \approx 0.8000$ 或 $1.2500$ → 抗性（20%）或特定 20% 减伤层数缺失；
   - $R \approx \frac{1 + V + \Delta V}{1 + V}$ → 易伤 Debuff 漏挂/提前失效；
   - Base 不一致 → Hit 数、倍率、攻击面板或主副目标判定反了。
   - **数学上解释不了 $R$ 的假说直接淘汰，严禁盲改试错**；同一分歧点改 2 次未归零立刻停下复盘。
4. **先查 `unhandled_task_counts`**：遇到差异先看是否触发了未实现算子，优先查 `python scripts/inspect_ability.py <Symbol>` 核对官方 JSON 语义，再按纯 Rust 架构通用实现。
5. **小步提交**：每打通 1 份日志或完成 1 项独立重构，跑完 `cargo test` + `rust_reconcile.py --all` 确认无回退后立即提交。

### 4.2 过渡期常用构建与验证命令（Windows PowerShell）

```powershell
# 1) 快速跑 Rust 内核单元测试（~5-10s，改代码后必先跑）
cargo test --manifest-path rust/Cargo.toml --lib

# 2) 编译并安装新版 hsr_py release wheel（跑 rust_reconcile.py 前必做）
maturin build --release --manifest-path rust/hsr_py/Cargo.toml --interpreter python
if ($LASTEXITCODE -eq 0) { pip install --force-reinstall --no-deps rust\target\wheels\hsr_kernel-0.1.0-cp312-cp312-win_amd64.whl }

# 3) 单关快速验证（调试期只跑当前聚焦的单关）
python scripts/rust_reconcile.py 20261128_031017 -v

# 4) 全量 27 份日志回归（收口/提交前跑）
python scripts/rust_reconcile.py --all

# 5) 对照 Python 侧精确乘区与时间线（M0 原生 diag 落地前的临时参照）
python scripts/diff_log_turn.py battle_logs/battle_20261203_031656.jsonl --av 0.0 --av-budget 1.0 --timeline --summary
python scripts/inspect_ability.py <SymbolName>
```
