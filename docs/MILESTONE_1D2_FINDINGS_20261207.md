# Milestone 1D-2 阶段结论：阿哈 Skill41 原生化（2026-12-07）

- **状态**：**未收口**。本分支 (`milestone-1d2-wip`) 保存已验证的原生执行链路；`dev` 保持 26/26 全绿不动。
- **当前实测**：8 份阿哈日志仍失败、其余用例通过（`3 passed / 8 failed`）；`battle_20261114_155925` 的最早分歧已从 `+1.09%` 收敛到 `+0.146%`。

---

## 1. 已验证成立的事实（可直接复用）

1. **官方能力链原生可执行且伤害精确**：`BattleEventAbility_Elation_00_Skill41_Phase1`（→ Phase2：`LoopExecuteTaskListWithInterval(10)` + `RandomConfig`(0.5/0.5) + `Bounce_SelectTarget` + `DamageByAttackProperty` + `ModifySPNew`）经 `runtime.trigger_ability` 跑通。
   - 137.95 回合暗队 7 跳 `22533.88` 与 GT **逐跳完全一致**（`157737.2`）。
2. **弹射真值可机械提取**：暗队 = 敌方 `CurrentHP` 掉落事件序列（保留同目标重复命中，7 跳）；光队 = `OnDamage` 中 BattleEvent 攻击我方的事件（含 `is_servant`/`summoner_uid`，3 跳，可区分忆灵与本体）。二者合成 `LogMetadata.v2_aha_bounces`。
3. **周期阿哈回合笑点**：`BattleEvent 30149` `ParamList[1]=20`；周期回合把 `elation_time_override_points` 置 20 后，150.00 回合 `28889.59` / `26000.63` 与 GT **完全一致**（P=20 → Punchline `1.3846`）。
4. **阿哈实体装配可用**：`CreateBattleEvent(70001)` 建出 level 95 `BattleEvent_70001`，SkillParam（Index 1=3）自动解析。

## 2. 尚存分歧（阻断收口）

| AV | GT | SIM | 结论 |
| :--- | ---: | ---: | :--- |
| 137.95 | 157737.2 | 157737.2 | **已对齐**（7 暗 + 3 光） |
| 144.14 | 197975.86 | 197687.06 | **+0.146%**：Servant/Break 已完全一致，仅 `Ability23042` 附加伤害 base `656.7` vs GT `665.4`（`-1.32%`） |
| 150.00 | 10897.06 / 55964.83 / 26000.63 | 28889.59×n | 阿哈本体已正确，但敌方 HP 轨迹受 144.14 影响，overkill 截断不一致 |
| 151.52+ | — | 无动作 | 时间轴分叉（前序误差放大） |

**已定位到具体乘区**：`Ability23042`（光锥 `MEquip_23042_Sub`）的 `DamageValue` = 复制自 `MEquip_23042_Main._LoseHPTotal`（按技能边界累计的全队掉血）× 比例。SIM 的累计掉血比 GT 少约 1.32%，等价于**少一次小伊卡被动自伤 `171.30`**（GT 在 137.95 有 4 次 `Passive_Mark` 叠层，SIM 仅 1 次生效）。

**已验证并排除的假设**：① `OnHPChange` 的 `ParamEntity`/归属（把目标实体与 `IsHPChangeByDamage` 旗标补全）——无任何数值变化；② 光队目标是否落在忆灵（`is_servant` 已按 `OnDamage` 真值选取）——已修正，贡献了 1.09%→0.146% 的收敛。

**下一步首要验证**：小伊卡 `MServant_HyacineServant_00_LoseHpSet` 光环为何未给长夜月挂上 `MServant_HyacineServant_00_LoseHpFlag`（SIM 回合结束后长夜月只持有 `LoseHpSet`，缺 `LoseHpFlag`）。建议先在 `scripts/diff_log_turn.py --timeline` 增加 SIM 侧 `[MOD+]/[MOD*]` 修饰符事件输出（当前只有 GT 侧有），再对撞该光环的动态值变化。

## 3. 其余 7 份日志现状（同一轮实测）

```
FAILED 30126121 023506 / 30126122 155925 / 30126122 041608
FAILED 30126123 023749 / 30126123 193501
FAILED 30325042 233304 / 30325043 233727
FAILED 420564 085116   (ult_energy_granted=52.87, enemy_hit_mismatches=1)
PASSED 其余 3 项（30326041/42/43）
```

## 4. 下一轮工作清单（按序）

1. 给 `diff_log_turn.py` 补 SIM 侧修饰符事件行（盲区沉淀），对撞 `LoseHpSet` 光环动态值。
2. 修好 155925 的 144.14 → 150 → 全日志 `< 1e-6`。
3. 逐份处理 7 份日志（`420564` 的 `ult_energy_granted=52.87` 提示光队 `ModifySPNew` 回能口径需复核）。
4. 全绿后删除 `aha_replay.py`，跑 `regression_matrix.py` + `pytest -m "slow or not slow"`，合并进 `docs/ENGINE_COMPLETION_PROGRESS_20261206.md`。

## 5. 代码改动清单（本分支）

- 新增 `simulator/vm/reconcile/aha_native.py`：`AhaTurnDriver`（行动时点、弹射真值 provider 包装、周期笑点覆盖）。
- `models.py` / `metadata_trackers.py` / `metadata.py`：`v2_aha_bounces` 真值通道（暗=HP 掉落序列，光=`OnDamage` 我方命中）。
- `auto_rng.py` 注入驱动；`stage_director.py` 中断钩子改名 `_replay_interrupt_driver`。
- 旧 `aha_replay.py` 仍在（未删），供回退对照。
