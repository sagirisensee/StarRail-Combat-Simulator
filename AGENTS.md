# AGENTS.md — StarRail-Combat-Simulator（纯 Rust 内核）开发与实机日志对账规范

> 本仓库已完成纯 Rust 迁移（`rust/hsr_data` + `rust/hsr_kernel` + `rust/hsr_reconcile` + `rust/hsr_cli` + `web/`）。旧 Python 引擎（`simulator/`）与 FastAPI 后端（`server/`）已正式退役，仅保留独立的 Windows 实机录包脚本 `record_battle.py`。

## 1. 对账效率与执行铁律（五大防踩坑红线 ⚡）

1. **严禁编写 ad-hoc 探索脚本**：**严禁**手写一次性脚本遍历官方 JSON 或手工解析配置表。反查官方配置 / Hash / Excel 统一使用 `hsr query`，日志对账与诊察统一使用 `hsr reconcile` / `hsr triage` / `hsr inspect`。
2. **单关绝对聚焦（严禁多线开工）**：一次**只能聚焦推进 1 个关卡 / 1 份实机日志**。在前一个关卡实现全量 `< 0.0001%` 归零前，严禁在同一次会话中交叉对账其他关卡。
3. **强制 `--av-budget` 截断验证**：调试期**只用 `--av-budget <av + 1.0>` 秒跑验证**，仅在当前分歧点彻底修通或收口交付时，方可跑 `hsr reconcile --all` 与 `cargo test --workspace`。
4. **5 分钟定性与“事不过二”收束**：
   - 遇到分歧点，第一时间通过 `hsr reconcile <case> -v --av <av> --av-budget <av+1> --timeline` 输出最早分歧动作的 SIM 全乘区与 GT 伤害，计算精确比值 $R = \text{GT} / \text{SIM}$。
   - **数学证伪**：提出任何假设前先算理论比值是否与 $R$ 吻合，不吻合直接纸面淘汰。
   - **事不过二**：同一分歧点尝试修复 2 次仍未归零，立即停下向用户汇报定位、比值 $R$ 与两次尝试结论。
5. **严格零钉齐与零硬编码**：
   - `hsr_kernel` 内严禁出现具体角色名、中文怪名、玩家 UID 或单场随机序列；
   - 回放对账永久禁用 `replay_pin_next_player_turn`，任何 AV 漂移（`> 0.015`）直接报错暴露；
   - 默认 `strict_unknown_tasks = true`，未知机械节点直接报错，严禁静默 no-op。

---

## 2. 纯 Rust 官方 CLI 工具速查

先编译 release（或直接用已编译产物 `./rust/target/release/hsr`）：
```bash
cargo build --release --manifest-path rust/Cargo.toml -p hsr_cli
```

### 2.1 日志对账与分流（`hsr reconcile` / `hsr triage` / `hsr inspect`）
```bash
# 1) 全量 27 条 V2 实机日志并行对账（8 核 ~8s，零钉齐，< 0.0001%）
./rust/target/release/hsr reconcile --all

# 2) 单关聚焦调试（截断 AV + 打印乘区与时间线）
./rust/target/release/hsr reconcile <log_substr> -v --av <av> --av-budget <av+1> --timeline

# 3) 新日志首跑分流
./rust/target/release/hsr triage <log_path_or_substr>

# 4) 检查日志基础信息与指定 AV 窗口事件
./rust/target/release/hsr inspect <log_substr> --av <av> --av-window 1.0
```

### 2.2 官方配置 / Hash / Excel 秒查（`hsr query`）
```bash
# 1) 按 Ability / InnerModifier / GlobalModifier / GlobalTemplate 精确或子串查询
./rust/target/release/hsr query <SymbolOrSubstr> [--list] [--limit 20] [--max-chars 4000] [--full]

# 2) 反查一个或多个 .NET Hash 对应的字段名与引用符号位置
./rust/target/release/hsr query --hash <int> [<int> ...]

# 3) 按 MazeBuff / Equipment / Monster / BattleEvent ID 查询官方表
./rust/target/release/hsr query --buff <id>
./rust/target/release/hsr query --equip <id>
./rust/target/release/hsr query --monster <id>
./rust/target/release/hsr query --battle-event <id>
```

### 2.3 自由模拟、并行排轴与 Web 服务（`hsr freerun` / `hsr bench` / `hsr serve`）
```bash
# 1) 单次自由模拟
./rust/target/release/hsr freerun <log_substr> --av 200 --timeline

# 2) 全队轮转网格搜索 + 防死锁终结技时机 Beam Search
./rust/target/release/hsr freerun <log_substr> --search --beam --beam-width 6 --av 200 --top 5

# 3) 吞吐量与 TurnSimulator::clone() 确定性基准
./rust/target/release/hsr bench <log_substr> --iters 16 --av 200

# 4) 启动纯 Rust Web 服务（托管 web/dist + 全量 9 个 API 端点）
./rust/target/release/hsr serve --port 8000
```

---

## 3. 核心架构与四层边界（Rust Workspace）

- **`rust/hsr_data`**：直读 `data/TurnBasedGameData/`，含 `AbilityIndex` 二进制缓存、表现层剪枝白名单（`prunable.rs`）、Excel/角色/关卡/AI/Template/`TextMapCHS` 解析。
- **`rust/hsr_kernel`**：纯数据驱动微内核与 `ConfigAbility` 虚拟机（`builder.rs`、`simulator.rs`、`scheduler.rs`、`priority_table.rs`、`damage.rs`、`entity.rs`、`stage/{director,enemy_ai,runner}.rs`、`vm/{executor,ir,modifier_engine,predicates,target_alias,death,replay_oracle,ops/*}.rs`）。
  - **单一队列事实源**：`TurnInsertAbility` / `TurnInsertAction` / `StartElationTime` 直写 `scheduler.staging_intents` + `world.scheduled_payloads`；
  - **强类型 `DeathState` 状态机**：只走官方 `ConfigAbility`（`Local_SPAdd` + `OnListenCharacterDie`）单一路径；
  - **严格门禁**：新增表现层节点进 `vm/prunable.rs` / `hsr_data/src/prunable.rs` 白名单，机械算子进 `vm/ops/{combat,modifier,turn,stage,dynamic}.rs` 原生实现。
- **`rust/hsr_reconcile`**：纯 V2 JSONL 解析、机械随机真值提取（`oracle/{mod,enemy,replay,rng}.rs`）、27 条黄金用例表（`cases.rs`）与自动对账/分流（`reconciler.rs` / `triage.rs`）。
- **`rust/hsr_cli`**：`reconcile` / `triage` / `inspect` / `query` / `freerun` / `beam` / `bench` / `serve` 统一入口。

---

## 4. 乘区比值数学定位法（对账核心）

常规伤害公式为纯连乘体系：
$$\text{Damage} = \text{Base} \times (1 + \text{DmgBoost}) \times \text{DefMult} \times \text{ResMult} \times \text{VulnMult} \times \text{DamageRedMult} \times \text{BrokenMult} \times \text{CritMult}$$
欢愉伤害（`ByElationDamage` / `ElationDamage`）：
$$\text{ElationDmg} = \text{ElationBase}(Lv) \times \text{Pct} \times (1 + \text{Elation}) \times \text{PunchlineMult}(P) \times (1 + \text{ElationExtra}) \times \text{DefMult} \times \text{ResMult} \times \text{VulnMult} \times \text{DamageRedMult} \times \text{BrokenMult} \times \text{CritMult}$$
计算 $R = \frac{\text{GT Damage}}{\text{SIM Damage}}$：
- **$R \approx 1.1111$ 或 $0.9000$**：韧性减伤（0.9 vs 1.0）不一致。
- **$R \approx 0.8000$ 或 $1.2500$**：抗性（20% 基础）或特定 20% 减伤层数。
- **$R \approx \frac{1 + V + \Delta V}{1 + V}$**：易伤乘区差异。
- **Base 不一致**：Hit 数、倍率、攻击力面板或主副目标判定差异。

---

## 5. 收口验收与回归防线

提交前必须全部通过：
1. **Rust 全工作区单测（零编译告警）**：
   ```bash
   cargo test --manifest-path rust/Cargo.toml --workspace
   ```
2. **全量 27 条 V2 实机日志严格零钉齐对账**：
   ```bash
   ./rust/target/release/hsr reconcile --all
   ```
   （验收标准：`27/27 PASS (< 0.0001%)`、`unhandled=0(0)`、零 AV 漂移）
3. **Windows 一键回归脚本**：`.\scripts\rust_check.ps1`
4. **干净提交并推送远端**：确认 `git status` 无遗留临时文件后 `git commit` 并 `git push` 当前分支。
