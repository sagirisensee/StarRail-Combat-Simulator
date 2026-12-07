# Milestone 1D-2 阶段结论：阿哈 Skill41 原生化（2026-12-07）

- **状态**：**已完成**。8/8 份阿哈日志与全仓 **26/26** 份 V2 实机黄金日志全量 `< 1e-6`（`0.0001%`）归零，零 `enemy_hit_mismatches`，零 `ult_energy_granted`；旧隔离先知 [aha_replay.py](../simulator/vm/reconcile/aha_replay.py)（`AhaReplayOracle`）已退役删除。
- **当前实测**：快速套件 `164 passed`（绿）；全量回归矩阵 `26/26 logs PASS`（`0 regressions, 0 changed rows`）。

---

## 1. 全量 8 份阿哈日志收敛结果（`< 1e-6`，含 `enemy_hit_mismatches == []`、`ult_e == 0.00`）

| 日志 | `total_err` | `max_turn_err` | `turn` | `ult` | `hits` | 结果 |
| :--- | ---: | ---: | ---: | ---: | ---: | :--- |
| `30126121 / 20261122_023506` | `0.000002%` | `0.000004%` | `7/7` | `9/9` | `0` | PASS |
| `30126122 / 20261114_155925` | `0.000004%` | `0.000005%` | `8/8` | `3/3` | `0` | PASS |
| `30126122 / 20261115_041608` | `0.000002%` | `0.000004%` | `14/14` | `17/17` | `0` | PASS |
| `30126123 / 20261122_023749` | `0.000001%` | `0.000004%` | `17/17` | `14/14` | `0` | PASS |
| `30126123 / 20261122_193501` | `0.000001%` | `0.000004%` | `19/19` | `17/17` | `0` | PASS |
| `30325042 / 20261122_233304` | `0.000001%` | `0.000001%` | `9/9` | `12/12` | `0` | PASS |
| `30325043 / 20261122_233727` | `0.000001%` | `0.000001%` | `11/11` | `12/12` | `0` | PASS |
| `420564 / 20261124_085116` | `0.000000%` | `0.000003%` | `29/29` | `30/30` | `0` | PASS |

## 2. 关键根因与修复要点

1. **光队伴生微伤的落点必须区分忆灵与事件顺位**：阿哈弹射序列（至多 10 跳）在流式提取阶段按事件时间序直接合成：`on_player_hp_change` 掉血记录 `("light", (cname, uid, False))`（本体），无前置微伤掉血且符合 `+2.0 * ERR`（含满能量封顶区间 `0 <= sp_delta <= 2.95`）的 `on_player_sp_change` 记录 `("light", (cname, uid, True))`（忆灵或护盾目标），敌方掉血及护盾吸收记录 `("dark", uid)`，支持 `Skill41` 零我方微伤回合识别与单轮 10 跳封顶截断（隔离回合后置 `+3.0` 被动回能），结果直存 `AhaTurnRecord.resolved_bounces`。
2. **回合阶段一结束被动必须在技能窗口内结算**：[lifecycle.py](../simulator/lifecycle.py) 新增 `AbilityFrameSpec.frame_end_callback`（在 `OnAfterSkillUse` 等后置钩子之前执行），把 `OnListenBeforeTurnPhase1End` 放回技能窗口，使小伊卡被动自伤计入光锥 `MEquip_23042_Main._LoseHPTotal`。
3. **单敌时弹射游标推进不得依赖 Retarget 回调**：`executor.py` 仅在候选目标数 `> 1` 时调用 `enemy_retarget_provider` / `ally_retarget_provider`。将游标推进与 `_current_bounce` 绑定改到 `AhaTurnDriver._rc_provider`（限定 `BattleEvent_70001` + `BattleEventAbility_Elation_00_Skill41*`），彻底解决单 Boss 场次游标卡死导致 10 跳全走暗队（从而引发知更鸟 `Point02` 少叠层与 `ult_energy_granted` 能量缺口）的问题。
4. **严格区分 `cycle >= 1` 周期额外回合与普通阿哈回合**：`AhaTurnDriver._consume_cycle_fixed_points` 过滤 `cycle=0` 的波次初记录，仅消费 `cycle >= 1` 的周期 20 笑点覆盖，并在该回合对 `BattleEvent_70001` 注入 `ElationTime_IsNoConsume=1.0`，避免消耗紧随其后的常规阿哈笑点。
5. **非欢愉队补建 `BattleEvent_70001` 移出自然行动条**：对驱动通过 `CreateBattleEvent(70001)` 创建的实体设置 `have_action_delay=False`、`distance_remaining=1e12` 及 `_action_state_false_keys` 锚定标记并移出就绪队列，避免其介入正常角色行动条顺位。

## 3. 代码改动清单

- [simulator/vm/reconcile/aha_native.py](../simulator/vm/reconcile/aha_native.py)（新增）：`AhaTurnDriver`（行动时点、`_rc_provider` 游标推进与弹射真值 provider、`cycle >= 1` 周期笑点与 `ElationTime_IsNoConsume` 注入、帧内回合收口、驱动补建载体行动条隔离）。
- [simulator/vm/reconcile/models.py](../simulator/vm/reconcile/models.py) / [metadata_trackers.py](../simulator/vm/reconcile/metadata_trackers.py) / [metadata.py](../simulator/vm/reconcile/metadata.py)：`AhaTurnRecord.bounce_seq` / `resolved_bounces` 与 `v2_aha_bounces` 序列提取强化（含护盾暗跳、满 SP 封顶、`Skill41` 零微伤识别与 10 跳上限）。
- [simulator/lifecycle.py](../simulator/lifecycle.py)：`AbilityFrameSpec.frame_end_callback`。
- [simulator/vm/reconcile/auto_rng.py](../simulator/vm/reconcile/auto_rng.py) & [simulator/vm/stage_director.py](../simulator/vm/stage_director.py)：接入 `_replay_interrupt_driver`。
- [simulator/vm/test_reconcile_generator.py](../simulator/vm/test_reconcile_generator.py)：新增单怪游标推进、周期 `cycle >= 1` + `ElationTime_IsNoConsume` 与 `AhaTurnTracker` 边界 3 项单测。
- 删除 `simulator/vm/reconcile/aha_replay.py`（`AhaReplayOracle` 正式退役）。
