# Rust 内核代码审查总结与未改清单进度（2026-12-14）

> **分支**：`feat/rust-kernel`  
> **对账基线**：`python scripts/rust_reconcile.py --all` **19/27 PASS (`< 0.0001%`)**  
> **单测基线**：`cargo test -p hsr_kernel -p hsr_data -p hsr_reconcile --lib` **39/39 PASS**（`hsr_kernel` 35、`hsr_data` 2、`hsr_reconcile` 2）；Python 快测门禁 **48/48 PASS**。

---

## 1. 本轮审查已落盘修复

1. **移除微内核谓词硬编码 Fallback**（[rust/hsr_kernel/src/vm/predicates.rs](rust/hsr_kernel/src/vm/predicates.rs#L411-L440)）
   - `RPG.GameCore.ByIsContainModifier` 解析 `ModifierName.Custom == true` 时，不再兜底硬编码 `"MBattleEvent_Elation_ElationEchoPointBuff"`；`ctx.custom_strings` 与 `ReferenceModifierName` 均为空时直接返回 `Ok(false)`。
   - 新增回归单测 `test_by_is_contain_modifier_custom_no_hardcoded_fallback`。
2. **热路径诊断 `delay_diag` 默认关闭按需开启**（[rust/hsr_kernel/src/vm/executor.rs](rust/hsr_kernel/src/vm/executor.rs#L430-L433)、[rust/hsr_kernel/src/simulator.rs](rust/hsr_kernel/src/simulator.rs#L2573)、[rust/hsr_py/src/lib.rs](rust/hsr_py/src/lib.rs#L2676-L2680)、[scripts/rust_reconcile.py](scripts/rust_reconcile.py#L517-L518)）
   - 新增 `BattleWorld::diag_trace_enabled`（默认 `false`），守卫全仓 15 处 `delay_diag.push(...)`（`executor.rs` 12 处、`simulator.rs` 3 处），仅当 `rust_reconcile.py` 传入 `--av` 时通过 `set_diag_trace_enabled(True)` 打开，避免正常仿真与未来并行搜索（M4）产生无谓 `String`/`Vec` 堆分配。
3. **消除局部重复逻辑**
   - [executor.rs](rust/hsr_kernel/src/vm/executor.rs#L8640-L8815) 抽取 `resolve_targets_or_owner_fallback`，合并 `exec_add_common_skill_pool`、`exec_remap_control_skill_mapping`、`exec_reset_control_skill_mapping`、`exec_auto_use_ultra_skill` 中的 4 处目标解析回退逻辑。
   - [simulator/vm/rust_bridge.py](simulator/vm/rust_bridge.py#L328-L334) 抽取 `_extract_blueprint_phase_fields`，统一召唤蓝图、无限波次与后续波次的 `max_phase` / `phase_max_hps` / `phase_max_toughnesses` 导出。

---

## 2. 未对齐 8/27 实机日志台账（M1 收口目标）

以下按 `scripts/rust_reconcile.py --all` 实测结果记录（其余 19 份均已 `< 0.0001%` 零误差通过）：

| 用例 | 当前状态 | 关键指标 / 首个分歧点 | 建议排查切入点 |
| :--- | :--- | :--- | :--- |
| `battle_20261027_012050` | `ERR` | `Unimplemented Predicate type: RPG.GameCore.ByIsCharacterChangeTarget` | 对照 [simulator/vm/ops/predicates.py:1087](simulator/vm/ops/predicates.py#L1087) 实现 `ByIsCharacterChangeTarget` |
| `battle_20261128_031017` | `DIFF` | `tot_err=4.773026%`, `turns=132/135`, `ults=12/8`, 首分歧 `av=141.24` (`err=7.82%`, `R=1.0848`) | `--av 141.24 --av-budget 143` 并排 `diff_log_turn.py` 对照 |
| `battle_20261122_193501` | `DIFF` | `tot_err=6.065801%`, `turns=17/19`, 首分歧 `av=185.75` (`err=13.48%`, `R=1.1558`) | 同卡池/关卡族前序状态检查 |
| `battle_20261122_023749` | `DIFF` | `tot_err=31.111685%`, `turns=15/17`, 首分歧 `av=147.83` (`err=6.60%`, `R=0.9381`) | 检查 `147.83` 前后韧性/减伤与回合数对齐 |
| `battle_20261128_033442` | `DIFF` | `tot_err=67.566160%`, `turns=49/58`, 首分歧 `av=48.53` (`GT=0 vs RS=108319`) | 最早 `48.53` 时序/行动插入错位 |
| `battle_20261203_030952` | `DIFF` | `tot_err=67.914082%`, `turns=28/44`, 首分歧 `av=34.00` (`err=41.21%`, `R=1.7009`) | `--av 34.00 --av-budget 35` |
| `battle_20261126_060855` | `DIFF` | `tot_err=68.465949%`, `turns=20/23`, 首分歧 `av=60.40`/`60.44` | 检查 `60.40` 处我方/敌方行动顺序差 |
| `battle_20261128_032529` | `DIFF` | `tot_err=69.857660%`, `turns=35/54`, 首分歧 `av=53.38`/`53.56` | 检查 `53.38` 插队/切波/回合时序 |

### 当前高频未处理/待审计官方节点（27 场合计 40 类）
- 疑似机械语义节点（优先用 `scripts/inspect_ability.py` / 对照 `simulator/vm/node_classification.py` 确认）：
  - `LBMLBLLLMGG`（3334 次）
  - `BIEFKHPDHPI`（520 次，Python `node_classification.py` 标注疑似 `SetDynamicValueByProperty`）
  - `GFODFDCBFJF`（239 次）、`CKCOFEAAJII`（133 次）、`BCNMIFBIGIE` / `BFKKNBNIBFB` / `HCBPOFFBEOH`（各 76 次）、`IKAHOOLKHDN`（74 次）
- 纯表现层待进剪枝白名单（`VCameraConfigChange`: 2270、`RadialBlurCurveEffect`: 2240、`DebugLog`: 947、`ShowExpandElationItem`: 779、`TriggerEffect`: 261、`TriggerAnimState`: 145、`NotifyFeverTimeInfoChange`: 128 等）。

---

## 3. 未改清单与后续工程计划

按优先级排列，建议严格遵循“**先 27/27 对齐（M1）→ 再内核拆分（M2）→ 再纯 Rust 数据与 CLI 收口（M3/M4）**”顺序推进：

### P0 — 完成 M1 27/27 对齐
- [ ] **实现 `RPG.GameCore.ByIsCharacterChangeTarget`**：打通 `battle_20261027_012050` 崩溃。
- [ ] **逐一压平剩余 7 份 `DIFF` 日志**（遵守 `AGENTS.md` §5.3：先 `--av-budget` 并排比对 Python `diff_log_turn.py` 与 `rust_reconcile.py`，单关归零后再切下一关）。
- [ ] **审计并清零 40 类未实现节点**：机械节点原生实现，纯表现节点移入 Rust IR 剪枝白名单，为后续开启 `strict_unknown_tasks = true` 做准备。

### P1 — 遗留硬编码与回放 Oracle 通用化
- [ ] **清理 `MMonster_W4_Griffin_00_Debuff_Avatar_Status` 历史特判**（[executor.rs:5879](rust/hsr_kernel/src/vm/executor.rs#L5879)、9957、9971 行）：对照官方 `ConfigAbility` 确定通用状态/事件标记，替代硬编码 Modifier 名。
- [ ] **通用化选卡 Buff Oracle**（[scripts/rust_reconcile.py:494-509](scripts/rust_reconcile.py#L494-L509) 与 [simulator/vm/reconcile/auto_rng.py:162-201](simulator/vm/reconcile/auto_rng.py#L162-L201)）：移除 `"MMonster_W5_AsatPramad_00_Shake"` 及 `700027/700028/700030` 硬编码，改为从 `ShowBattleCardBuffSelection` 各分组的 `MazeBuffID -> InBattleBindingKey` 自动关联日志 Modifier 事件推断选择。

### P2 — M2 内核模块化拆分（必须在 27/27 PASS 保护下执行）
- [ ] **拆分超大单文件**：按 [RUST_STANDALONE_ARCHITECTURE.md](docs/RUST_STANDALONE_ARCHITECTURE.md) §2.1 将 `vm/executor.rs`（~17.9k 行）与 `simulator.rs`（~6.7k 行）拆分为 `vm/ops/{combat,modifier,turn,stage,dynamic}.rs`、`vm/death.rs`、`stage/{director,wave_modes,enemy_ai,runner}.rs`。
- [ ] **解耦 `BattleWorld` 中的回放/诊断状态**：把 `mod_add_retarget_oracle`、`v2_enemy_*`、`card_buff_*`、`enemy_action_delay_deltas`、`*_diag` 从 `BattleWorld` 剥离到独立的 `replay.rs`（Oracle trait）与 `diag.rs`（诊断上下文）；评估并整理剩余 3 个诊断列表（`infinite_spawn_diag`、`defer_kill_diag`、`debuff_stack_diag`）同受 `diag_trace_enabled` 约束。
- [ ] **消除 `BattleWorld` 内遗留 `.lock().unwrap()` 与双轨 `pending_*` 窗口**：收口直接写入 `scheduler.staging_intents` 并清理不必要的 `CloneMutex`。
- [ ] **开启 `strict_unknown_tasks = true` 门禁**，防止新日志静默漏算子。

### P3 — M3/M4 纯 Rust 独立运行（彻底脱 Python）
- [ ] **完善 [rust/hsr_data](rust/hsr_data/src/lib.rs)**：补全角色、光锥、遗器、星魂、行迹面板组装与阶段/怪物/AI 编译 + 二进制索引缓存，替代 `rust_bridge.py`。
- [ ] **完善 [rust/hsr_reconcile](rust/hsr_reconcile/src/lib.rs)**：在已有 `v2_log`（514 行）与 `triage`（213 行）基础上，将 `oracle.rs` 从早期骨架扩展至覆盖 `enemy_target_plan`、非暴击随机真值、阿哈回合与回放主循环，并建立 `hsr_cli` 独立二进制替代 `scripts/rust_reconcile.py`。
