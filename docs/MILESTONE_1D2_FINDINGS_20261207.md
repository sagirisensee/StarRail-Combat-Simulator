# Milestone 1D-2 阶段结论：阿哈 Skill41 原生化（2026-12-07）

- **状态**：**未收口**，但已从 0/8 推进到 **4/8** 份阿哈日志全量归零；`dev` 保持 26/26 全绿不动，成果在本分支。
- **当前实测**：快速套件 `161 passed`（绿）；回归矩阵 22/26，剩余 4 份见 §3。

---

## 1. 已收口（`< 1e-6`，含 `enemy_hit_mismatches == []`）

| 日志 | 结果 |
| :--- | :--- |
| `30126122 / 20261114_155925` | `turn=8/8, ult=3/3, total_err=0.000004%, max_turn_err=0.000005%` |
| `30126121 / 20261122_023506` | PASS |
| `30325042 / 20261122_233304` | PASS |
| `30325043 / 20261122_233727` | PASS |

## 2. 本次定位并修复的两个关键点

1. **光队伴生微伤的落点必须区分忆灵**：阿哈弹射序列（10 跳）由「敌方 `CurrentHP` 掉落（暗队，保留同目标重复命中）+ 我方 `CurrentSP` 变化（亮队，事件同序）」合成；亮队命中是否落在忆灵上，用日志里 `ally_chip_hits` 的实际掉血次数逐目标抵扣后判定（次数用尽 → 打在忆灵上）。这修正了 `155925` `av=137.95` 把忆灵小伊卡的 0.43 微伤错打到风堇身上的问题（`144.14` 由 `+1.09%` 直接归零）。
2. **回合阶段一结束被动必须在技能窗口内结算**：新增 `AbilityFrameSpec.frame_end_callback`（在 `OnAfterSkillUse` 等后置钩子之前执行），把 `OnListenBeforeTurnPhase1End` 放回技能窗口，使小伊卡被动自伤计入光锥 `MEquip_23042_Main._LoseHPTotal`。

## 3. 剩余 4 份日志（同一类残差，已有明确坐标）

| 日志 | 首个分歧 | 误差 | 关键诊断 |
| :--- | :--- | ---: | :--- |
| `30126122 / 041608` | `av=251.55` | `3.83%` | 缇宝/知更鸟复合伤害整体偏低 |
| `30126123 / 023749` | `av=250.82` | `5.57%` | 同源；`ult_e=2.95` |
| `30126123 / 193501` | `av=126.50` | `1.01%` | **知更鸟 `MAvatar_RobinS_00_SkillTree_Point02` 叠层 SIM=11 vs GT=12**（缇宝 `PointB1_DamageUpModifier` 双方均为 3） |
| `420564 / 085116` | `av=219.98` | `4.35%` | `ult_e=45.13`、`hit_mismatches=1` |

- **一致根因假设**：四份日志均含 5 人队（缇宝/知更鸟/风堇/长夜月/…），阿哈回合（`106.38` 等）后知更鸟 Fever 叠层少 1 层 → 全队增伤约 `-1%`；`193501` 在 `106.38` 阿哈回合的 10 跳全为暗队（我方无任何 HP 掉落/治疗事件），而 GT 该回合多出 1 次我方 HP 掉落来源。
- **`ult_energy_granted` 非零（2.95 / 16.31 / 45.13）**：原生 `DamageByAttackProperty` 光队 1.0 基础伤害除了 `ModifySPNew` 外还走了受击回能 `gain_hit_energy`，而旧 oracle 只做 `+2.0` 基础回能；需按 GT 台账核对光队 1.0 伤害是否应产生命中回能。

## 4. 下一轮工作清单（按序）

1. 核对光队 1.0 基础伤害是否应触发 `gain_hit_energy`（`combat_ops` 命中回能分支），先消掉 `ult_energy_granted`。
2. 定位 `193501` 在 `106.38` 缺失的那一次我方 HP 掉落来源（知更鸟 Point02 叠层 11→12），补齐后再看 `041608/023749/085116` 的 1% 残差是否同步归零。
3. 4 份全绿后删除 `aha_replay.py`，跑 `regression_matrix.py` + `pytest -m "slow or not slow"`，并入 `docs/ENGINE_COMPLETION_PROGRESS_20261206.md` 的 Milestone 1D-2 段。

## 5. 代码改动清单（本分支）

- 新增 `simulator/vm/reconcile/aha_native.py`：`AhaTurnDriver`（行动时点、弹射真值 provider 包装、周期笑点覆盖、帧内回合收口）。
- `models.py` / `metadata_trackers.py` / `metadata.py`：`AhaTurnRecord.bounce_seq` + `v2_aha_bounces`（暗=HP 掉落序列，亮=SP 事件序 + `ally_chip_hits` 忆灵判定）。
- `lifecycle.py`：`AbilityFrameSpec.frame_end_callback`（技能后置钩子前的收口回调）。
- `auto_rng.py` 注入驱动；`stage_director.py` 中断钩子改名 `_replay_interrupt_driver`。
- 旧 `aha_replay.py` 仍在（未删），供回退对照。
