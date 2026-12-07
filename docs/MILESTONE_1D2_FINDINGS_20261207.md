# Milestone 1D-2 阶段结论：阿哈 Skill41 原生化（2026-12-07）

- **状态**：**未收口**。本分支 (`milestone-1d2-wip`) 保存已验证的原生执行链路；`dev` 保持 26/26 全绿不动。
- **快速测试**：`158 passed, 31 deselected` + 3 failed（均为 `battle_20261114_155925` 的对账断言，即本里程碑目标日志之一）。

---

## 1. 已验证成立的事实（可直接复用）

1. **官方能力链可在 VM 内原生执行且伤害精确**：`BattleEventAbility_Elation_00_Skill41_Phase1`（TriggerAbility → Phase2：`LoopExecuteTaskListWithInterval(10)` + `RandomConfig`(0.5/0.5) + `Bounce_SelectTarget` + `DamageByAttackProperty` + `ModifySPNew`）通过 `runtime.trigger_ability` 直接跑通。
   - 实测暗队伤害 `22533.88` = base `28195.5` × Punchline `1.2`(P=10) × DEF `0.5` × Vuln `1.48` × BrokenRed `0.9`，与 GT `battle_20261114_155925` 逐跳**完全一致**（7 跳 = `157737.2`）。
2. **弹射真值可从 V2 流提取**：新增 `AhaTurnTracker.cur_none_bounce_seq`（暗队 = 敌方 `CurrentHP` 掉落，光队 = 我方 `CurrentSP` 变化），137.95 回合得到 **7 暗 + 3 光 = 10 跳**，与 10 次循环完全吻合；`AhaTurnRecord.bounce_seq` → `LogMetadata.v2_aha_bounces` 已接通。
3. **周期阿哈回合笑点**：`BattleEvent 30149` `ParamList[1] = 20`（`TryStartElationTime_OverrideElationPoint`）；在周期回合把 `elation_time_override_points` 置 20 后，150.00 回合伤害 `28889.59` / `26000.63` 与 GT **完全一致**（P=20 → Punchline `1.3846`）。
4. **阿哈实体装配可用**：`RPG.GameCore.CreateBattleEvent(EventID=70001)` 经 `TaskExecutor` 建出 `BattleEvent_70001`（level 95、is_battle_event、技能表来自 `ConfigCharacter/BattleEvent/BattleEvent_Elation_Config.json`），能力动态值（SkillParam Index 1=3 → ElationDamagePercentage=3）自动解析。

## 2. 尚存分歧（阻断收口）

| AV | 现象 | 数据 |
| :--- | :--- | :--- |
| 137.95 | 该回合**已对齐**（7 暗 + 3 光） | GT = SIM = `157737.2` + 伴生微伤 |
| 144.14 | 单动 **+1.09%** | 风堇忆灵 `Skill01` +1.36%（161377 vs 159212），Break 归属显示差异（总数相同） |
| 150.00 | 阿哈回合数值正确，但**敌方 HP 轨迹已漂移** | SIM 对流星铁鹰 `28889.59`，GT 为 `897.06` / `17075.24`（overkill 截断） |
| 151.52+ | 时间轴分叉（SIM 无动作） | 由 144.14 / 150 的 HP 漂移放大 |

**当前假设（未证伪，下一轮首要验证）**：GT 中光队伴生微伤（风堇 0.43）应被护盾吸收/不触发小伊卡被动，而原生 `_execute_damage` 额外派发了 `OnAfterBeingAttacked`，使小伊卡 `MAvatar_Hyacine_00_Passive_Effect` 层数多一层 → 144.14 忆灵伤害 +1.36%。验证方式：对比 137.95 处风堇 shield 值与 `MAvatar_Hyacine_00_Passive_Effect` 层数，并在 `_execute_damage` 中核对光队 1.0 基础伤害的受击钩子派发次数。

## 3. 下一轮工作清单（按序）

1. 定位 144.14 的 +1.36%：确认光队伴生微伤是否应被护盾完全吸收、`OnAfterBeingAttacked` 派发次数与 GT 是否一致（对齐后用 `--av-budget` 验证）。
2. 144.14 归零后再看 150 的 overkill 是否自动收敛；若仍偏差，核对 `DamageByAttackProperty` 的 overkill 截断与敌方当前 HP 账本。
3. 8 份日志逐一过（`155925 / 041608 / 023506 / 023749 / 193501 / 233304 / 233727 / 085116`），全部 `< 1e-6` 后删除 `aha_replay.py` 并跑 `scripts/regression_matrix.py` + `pytest -m "slow or not slow"`。
4. 收口后把本文件并入 `docs/ENGINE_COMPLETION_PROGRESS_20261206.md` 的 Milestone 1D-2 段并删除本文件。

## 4. 代码改动清单（本分支）

- 新增 `simulator/vm/reconcile/aha_native.py`：`AhaTurnDriver`（行动时点 + 弹射真值 provider 包装 + 周期笑点覆盖），替换原 `AhaReplayOracle` 的手写 HP/回能数学。
- `metadata_trackers.py` / `models.py` / `metadata.py`：新增 `bounce_seq` → `v2_aha_bounces` 真值通道。
- `auto_rng.py`：注入 `AhaTurnDriver`；`stage_director.py`：中断钩子改名 `_replay_interrupt_driver`（通用协议未变）。
- 旧 `aha_replay.py` 仍在（未删），供回退对照。

## 5. 如何继续

```bash
git checkout milestone-1d2-wip
python3 scripts/diff_log_turn.py battle_logs/battle_20261114_155925.jsonl --av 144.14 --av-budget 146 --summary
```
