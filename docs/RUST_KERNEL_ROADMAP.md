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
- **Phase 3（下一步 — 全量 Ops/V2 实机归零与 FreeRun 并行化）**：
  - [ ] 补全长尾 Ops / `StageRunner` / `MonsterAIExecutor` 并接入 26/26 V2 实机黄金日志差分对齐（每段伤害与总伤偏差 `< 0.0001%`）
  - [ ] 接入 `simulator/freerun/search.py`，启用 `rayon` 多核并行排轴搜索
