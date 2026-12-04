# 新版 V2 Veritas DLL 与模拟器改造进度台账（2026-12-03）

- **Updated**: 2026-12-03 18:55 (Asia/Tokyo)
- **Simulator Branch / Base Commit**: `018ca1e`（`chore(recorder): track V2 veritas.dll binary for cross-device battle logging`）
- **Local Working Tree**: 18 个文件有未提交改动（`+768 / -133`，无新增未跟踪代码文件；仅 `data/TurnBasedGameData` 为 submodule/未跟踪目录提示）
- **Status**: V2 DLL 编译部署、`1052106`（DoT 队）实机对齐与回归已提交并全绿；当前本地未提交改动围绕 `30326042` / `30326043` 虚构叙事与欢愉/无限波次机制推进，**但全仓实测暴露出 12 个慢速对齐用例与 2 个快速单测失败（含 `30326041` / `30326042` 退化）**，待下一轮定位回归并收口 `30326043` 后统一验收。

---

## 1. 已提交成果（截至 `018ca1e`）

- **新版 V2 `veritas.dll` 与录制链路**（`018ca1e`）：仓库已跟踪 V2 `veritas.dll`，[record_battle.py](../record_battle.py) 已适配 `schema_version: 2` 精简事件流（`OnSetBattleLineup`、`OnBattleBegin`、`OnDamage`、`OnUseSkill`、`OnModifierAdd/Stack/Resist`、`OnRngChoice`）。
- **V2 直读接入与 `1052106` 对齐提交**（`cf7748e`）：
  - 移除旧插件目录 `simulator/plugins/` 与暴力试跑模块 `dot_rng.py`；
  - `1052106`（[battle_20261203_014306.jsonl](../battle_logs/battle_20261203_014306.jsonl)）及 `1052096`、`30126121`、`30511012`、`420574`、`420584` 等已稳定通过慢速回归；
  - 已完成历史日志升级并清理 `.agent-tmp/` 与 `.cache/` 中大部分旧临时文件（`.cache/` 现仅保留 `vm_ability_index_v1.pkl`）。

---

## 2. 当前本地未提交改动盘点（18 个文件，未做新修复）

| 模块分组 | 修改文件 | 行数变化 | 主要改动内容 |
| :--- | :--- | ---: | :--- |
| 调度与生命周期 | [simulator/scheduler.py](../simulator/scheduler.py) | `+59 / -3` | 预约追加回合（`RESERVED_EXTRA_TURN`）改按 `enqueue_seq` 排序；新增 `_try_advance_cleared_infinite_wave()` 处理无限波次清空后提前换波并取消挂起的 `SummonMonsterInfinite_Insert` |
| 调度与生命周期 | [simulator/lifecycle.py](../simulator/lifecycle.py) | `+5 / -2` | `_finalize_limbo_entity()` 增加 `immediate_listen_die` 参数支持立即派发死亡监听 |
| VM 执行与算子 | [simulator/vm/ops/combat_ops.py](../simulator/vm/ops/combat_ops.py) | `+180 / -8` | 新增 `RPG.GameCore.HitDamageSplit`（`_op_hit_damage_split`）并扩展标准命中/破韧结算逻辑 |
| VM 执行与算子 | [simulator/vm/ops/turn_ops.py](../simulator/vm/ops/turn_ops.py) | `+57 / -9` | 新增 `_resolve_insert_skill_full_meta()`（含 BattleEvent 技能与 `AttackType` 解析）；调整 `MonsterBuffSelf` 优先级为 `9`、`MonsterSummon` 设为 `preempt_follow_up=True`；欢愉时刻结束前显式 `commit_reserved_wave()` |
| VM 执行与算子 | [simulator/vm/ops/stage_ops.py](../simulator/vm/ops/stage_ops.py) | `+17 / -14` | `_op_damage_stance` 支持 `ReadTargetType` 韧性属性与 `BREAK_EFFICIENCY` 加成；`_op_set_die_immediately` 支持 `MakeDyingEntityDeadImmediately` 并复用 `_finalize_limbo_entity` |
| VM 执行与算子 | [simulator/vm/ops/predicates.py](../simulator/vm/ops/predicates.py) | `+14 / -1` | `ByCompareTargetCount`（`AliveOnly`）排除 `_in_deathrattle_limbo`；支持中立单位阵营判断及 `RPG.GameCore.ByIsSplitDamage` |
| VM 执行与算子 | [simulator/vm/executor.py](../simulator/vm/executor.py) | `+1 / -1` | 注册 `RPG.GameCore.HitDamageSplit`；`_op_switch_case_by_teammate_count` 移除 `_in_deathrattle_limbo` 计入存活队友 |
| 舞台与目标解析 | [simulator/vm/stage_director.py](../simulator/vm/stage_director.py)、[stage_runner.py](../simulator/vm/stage_runner.py)、[target_alias.py](../simulator/vm/target_alias.py) | `+29 / -2` | 避免重复刷新当前回合倒计时；无限波次补怪原地回填首个已死亡非控制器槽位；新增 `TauntOrRandomEnemy` 与 `TauntOrRandomEnemyWithoutServant` 别名 |
| 敌方 AI | [simulator/vm/enemy_kit.py](../simulator/vm/enemy_kit.py) | `+76 / -18` | 调整触发技能遍历与 `_resolve_select_ai_skill_target` 目标解析 |
| 对账与真值流水线 | [simulator/vm/reconcile/runner.py](../simulator/vm/reconcile/runner.py)、[metadata.py](../simulator/vm/reconcile/metadata.py)、[metadata_trackers.py](../simulator/vm/reconcile/metadata_trackers.py)、[metadata_post.py](../simulator/vm/reconcile/metadata_post.py)、[auto_rng.py](../simulator/vm/reconcile/auto_rng.py)、[models.py](../simulator/vm/reconcile/models.py) | `+326 / -75` | 扩展 V2 元数据解析、敌方受击/换目标追踪、暴击/未暴击裁剪逻辑与 `_pre_battle_rng_hook` |
| 回归测试 | [simulator/vm/test_vm_30326041_43_alignment.py](../simulator/vm/test_vm_30326041_43_alignment.py) | `+4 / -0` | 新增 `test_vm_30326042_20261203_030952`（尚未新增 `30326043` 用例） |

> 核查确认：`turn_ops.py` 仅保留当前基线状态（`MonsterSummon` 为 `preempt_follow_up=True, immediate_priority=5`，亡语为 `preempt_follow_up=False, immediate_priority=3/4`），未残留对照组实验修改；`scheduler.py` 尚未写入亡语-补怪栅栏修复。

---

## 3. 当前验证实测结果（2026-12-03 18:50 实跑）

### 3.1 `30326043`（[battle_20261203_031656.jsonl](../battle_logs/battle_20261203_031656.jsonl)）实测基线
- **实测结果**：`matched=110/110`、`total_err=2.729764%`、`max_turn_err=7.912778%`、`sp_granted=1`、`forced_or_failed=0`、`enemy_mismatches=0`。
- **已确认根因（待落盘）**：`MonsterSummon`（`preempt_follow_up=True, priority=5`）越过同波次剩余挂起的 `MonsterDeathRattle / MonsterDeathRattleTogether`（`preempt_follow_up=False, priority=3/4`）提前执行，导致无限波次槽位漏记；需在 `scheduler.py` 的 `_pop_next_intent()` 中对 `priority=5` 增加亡语排空栅栏，并排查剩余 `sp_granted=1`。

### 3.2 快速单元测试（`python3 -m pytest -q`）
- **汇总**：**`107 passed, 2 failed`**（`simulator/test_scheduler_mechanics.py` 6/6 全绿）。
- **失败明细**（均在 [simulator/vm/test_reconcile_generator.py](../simulator/vm/test_reconcile_generator.py)）：
  1. `test_memosprite_deficit_inference_on_184651`：`FileNotFoundError`（引用的 `battle_20261114_184651.jsonl` 已删除）。
  2. `test_reconcile_benchmark_155925_and_emit`：`total_err=0.062716%` 超过 `0.01%` 阈值（与下方 `30126122` 伤害退化同源）。

### 3.3 慢速对齐回归测试（`python3 -m pytest -m slow -v`）
- **汇总**：**`15 passed, 12 failed`**（共 27 项）。
- **通过（15 项）**：`test_audit_vm_coverage`、`test_ir_compiler`（3 项）、`test_ir_pipeline_benchmark`、`1052096`、`1052106`、`30126121`、`30510021`（`131019` / `062503` / `171232`）、`30511012`、`30511021`（超击破队）、`420574`、`420584`。
- **失败（12 项，按退化模式归类）**：

| 退化类型 | 失败用例 | 关键报错摘要 |
| :--- | :--- | :--- |
| 单动伤害偏差 1%–5%（4 例） | `30126122`（`155925`、`041608`）、`30126123`（`023749`、`193501`） | 分别在 AV `192.19`（`4.97%`）、`186.16`（`3.08%`）、`222.65`（`1.75%`）、`229.43`（`1.07%`）偏高 |
| 敌方三方命中审计错配（4 例） | `30325041`（`232910`）、`30325042`（`233304`）、`30326041`（`060208`）、`420564`（`085116`） | 分别出现 `6`、`3`、`9`、`8` 处 `EnemyHitMismatch`（多为 `sim_hits=()` 漏命中或目标错配） |
| 回合匹配中断（3 例） | `30326042`（`20261203_030952`）、`30510021`（`012050` 欢愉）、`30511021`（欢愉队） | 回合匹配数分别退化为 `31/44`、`117/153`、`89/135`；其中 `30326042` 实测 `total_err=52.293001%`、`enemy_mismatches=12`（自 `AV=68.58` 起），从 `#1 AV=34.0` 即出现 `3.73%` 偏差并在 `AV=264.92`（SIM 延后至 `269.25`）处时间轴彻底分叉 |
| 断言非零（1 例） | `30325043`（`233727`） | `AssertionError: 1 != 0` |

### 3.4 VM 静态覆盖率审计（`python3 -m simulator.vm.audit_vm_coverage`）
- **已注册节点**：Task `208` | Predicate `177` | 可裁剪表现节点 `283` | 未支持 OpCode `0` | 缺失 Predicate `0`。
- **各领域 Task 实例覆盖率**：`BattleEvent 98.2%`、`Monster 97.9%`、`5StarAvatar 98.9%`、`5StarLightCone 100.0%`、`RelicSet 100.0%`。

---

## 4. 后续收口与交接状态（2026-12-04 更新）

- **已完成（开发规范、V1 退役与通用机制修复）**：
  1. **开发手册与架构文档完善**：已将 `PriorityConfig.json` 全序表 SSOT（[simulator/priority_table.py](../simulator/priority_table.py)）、`GlobalModifyInsertAbilityPriority` 动态重映射、三条不可逾越的阶段栅栏（亡语栅栏 / 无限波切波栅栏 `is_next_wave_ready_for_transition()` / 单一排空入口 `drain_window()` & `drain_at_boundary()`）、1 秒级构造单测防线（[simulator/test_scheduler_mechanics.py](../simulator/test_scheduler_mechanics.py)）及纯 V2 规范写入 [README.md](../README.md)、[AGENTS.md](../AGENTS.md)、[CODEBASE_INDEX.md](../CODEBASE_INDEX.md) 与 [docs/KERNEL_EXECUTION_PIPELINE.md](../docs/KERNEL_EXECUTION_PIPELINE.md)（并清理过期 `simulator/plugins/` / `gen_reconcile.py` 文档引用）。
  2. **V1 阶段正式退役与全 V2 收敛（Milestone 4）**：已将 [simulator/golden/models.py](../simulator/golden/models.py)、[simulator/golden/parser.py](../simulator/golden/parser.py)、[simulator/vm/reconcile/](../simulator/vm/reconcile/) 与 [scripts/diff_log_turn.py](../scripts/diff_log_turn.py) 统一为 `schema_version == 2`（移除 `schema_version == 1` 兼容分支，保留面向历史升级日志缺失事件字段的字段级兜底），并修正 [simulator/vm/reconcile_generator.py](../simulator/vm/reconcile_generator.py) 的 CLI 示例路径。
  3. **已落地的通用机制修复**：
     - [simulator/vm/reconcile/metadata_trackers.py](../simulator/vm/reconcile/metadata_trackers.py)：`on_player_special_sp_change()` 改为按 UID 独立维护上一时刻 `CurrentSpecialSP` 差值，避免跨角色切换时的虚假差额累计；
     - [simulator/vm/runtime.py](../simulator/vm/runtime.py)：支持非 `HideInUI` 技能中负值 `BPNeed`（如 `-1`）回补战技点；
     - [simulator/vm/stage_data_loader.py](../simulator/vm/stage_data_loader.py) & [simulator/vm/enemy_kit.py](../simulator/vm/enemy_kit.py)：编译 `CharConfig.SkillList[].TargetInfo` 的 `target_type` 与 `target_filter`，并在 `SkillTargetEntityList`/`FriendSelect` 执行时评估 `TargetFilter` 与补全 `[ETARG]` 诊断日志；
     - 快速测试套件 `python3 -m pytest -q` 全绿：**`122 passed, 27 deselected`**（含全部 18 项调度栅栏单测、18 项内核生命周期单测与 9 项对账单测）；`python3 -m simulator.vm.audit_vm_coverage` 通过（已注册 Task `208` / Predicate `177` / 可裁剪表现节点 `283`，未支持 OpCode `0`）。
- **交接给对齐负责人继续推进**：
  - `30326043` 关卡对账暂按要求停止继续调参/对账；后续对齐需继续排查 `Monster_W5_Ripper_00` / `Monster_W5_RipperPart_00_Buff` (`Buff_DamageUpRatio`) 在 `AV 68.60` 的生效链路及 Wave 3 无限波 `FormationRecord` 活体槽位插入与亡语顺序，随后跑全量 `pytest -m "slow or not slow" -v` 验收。
