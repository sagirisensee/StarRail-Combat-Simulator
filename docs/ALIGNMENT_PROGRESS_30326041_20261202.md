# 关卡 30326041 实机对账与 VM 进展归档（2026-12-02）

- **Updated**: 2026-12-02 13:28 (Asia/Tokyo)
- **Status**: `30326041` 已全量对齐归零（`< 0.0001%`）且完成 V1 / V3 / V4 结构收敛，进入 `30326042` 阶段。
- **Branch**: `dev`
- **Base Commit**: `de51700`
- **Focus Stage**: `30326041`（`battle_logs/battle_20261130_060208.jsonl`，`--extra-maze-buffs 3031366,151104`，配队 `['知更鸟•晴歌', '昔涟', '长夜月', '风堇']`）
- **Pending Queue**: `30326042`（已替换录屏为 V2 [battle_20261203_030952.jsonl](file:///D:/Downloads/StarRail-Combat-Simulator/battle_logs/battle_20261203_030952.jsonl)）、`30326043`（已替换录屏为 V2 [battle_20261203_031656.jsonl](file:///D:/Downloads/StarRail-Combat-Simulator/battle_logs/battle_20261203_031656.jsonl)）——严格遵循 [AGENTS.md](file:///D:/Downloads/StarRail-Combat-Simulator/AGENTS.md) 单关聚焦铁律，待 `30326041` 全量 `< 0.0001%` 收口后再依次推进。

---

## 1. 已落地的 VM 内核、回放与对账修改（24 个文件）

1. **属性抗穿、乘区与攻击/击破防bypass 补齐**：
   - [modifier_engine.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/modifier_engine.py)、[combat_ops.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/ops/combat_ops.py)、[effects.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/effects.py)：补齐元素抗性穿透（`extract_dmg_data_res_pen` / `get_element_res_pen`）与 `BaseDamageMultiRatio`（`get_base_damage_multi_ratio`），并在 `_resolve_standard_target_hits` 与 `_finalize_attack_lifecycle` 统一 `OnAttackerPrepareAttackData` / `OnAfterAttack` 生命周期収口；
   - [damage.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/damage.py)：`_in_deathrattle_bypass` 增加 `getattr(req.target, "_deathrattle_stripped", False)` 判断，防止未剥除保护态的亡语悬停误跳过韧性减伤。

2. **击杀回能与亡语悬停结算时序**：
   - [effects.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/effects.py)、[lifecycle.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/lifecycle.py)、[stage_ops.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/ops/stage_ops.py)：区分击杀判定者 `actual_killer_name` 与忆灵击杀回能归属者 `energy_recipient = master_name`；带 `Deathrattle` 标志且召唤者未破韧的敌怪通过 `_deferred_defeat_killer` 延后至 `_finalize_limbo_entity` 正式退场时结算击杀回能；`_op_force_kill` 限定仅持有 `MMonster_W4_Griffin_00_Debuff_Avatar_Status` 时预派发 `OnTriggerDeath`。

3. **VM Modifier 叠加、算子、谓词与目标解析增强**：
   - [modifier_engine.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/modifier_engine.py)：`add_modifier` 在未传显式 `MaxLayer` 且包含 `LayerAddWhenStack`（`is_layer_add`）时将 `eff_max_layer` 推断为无限叠层上限（`999`），修复 `MServant_CyreneServant_00_Energy` 卡死在 `1` 层、无法 `1 -> 2 -> 3` 触发 `1141501` 的问题；`check_dynamic_value_changes` 补齐 `OnDynamicValueChange` 局部 Modifier 范围监听；
   - [dynamic_ops.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/ops/dynamic_ops.py)、[modifier_ops.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/ops/modifier_ops.py)、[predicates.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/ops/predicates.py)、[executor.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/executor.py)：完善 `SummonMonster` 与动态作用域写回（`_dyn_scope_entity` / `_write_dyn`）、`_op_read_lineup_avatar_property`、`_op_set_dynamic_bool_flag`（`DFDELJOIGBJ`）、`_op_modify_special_sp` 支持 `SetMaxSPRatio`、敌方 `status_probability` 基础效果命中读取、`ByIsHitAllCallBackStack` / `ByIsEnableNegativeHP` / `AGAGMFCPBED` 谓词及动态字符串占位格式化（`_format_dynamic_raw_string`）；
   - [turn_ops.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/ops/turn_ops.py)、[runtime.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/runtime.py)：支持 `SpecialSPNeed` 动态终结技门槛解析、忆灵 `ControlSkill02` / `AutoCast` / `CustomTags` 与 `FriendSelect` 目标选择，并在 `ConfigAbilityKitAdapter.execute` 增加 `[FSEL]` 运行时诊断回调；
   - [target_alias.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/target_alias.py)：实现 `.RemovePartReplaceWithOwner` 部位替换修饰符；
   - [loader.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/loader.py)：将已核实的纯表现节点（`RPG.GameCore.TeamAction`、`SetCustomLocationConfig` 及 `BJILOCGMKOO` / `LMHLABELCDJ` / `LAPKGFCDPCD` / `LDJMFMBBDFK` / `LHOKPKHEBIK`）纳入裁剪白名单。

4. **关卡 Buff 加载与虚构波次行为**：
   - [stage_data_loader.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/stage_data_loader.py)、[stage_director.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/stage_director.py)：`resolve_maze_buff_abilities` 兼容读取 `AvatarMazeBuff.json`；`_collect_avatar_global_buff_abilities` 记录 `appended_global_avatar_ids`；无限波次关卡（`stage_infinite_group_id is not None`，即虚构叙事）刷波时不额外派发 `OnListenTurnBegin`。

5. **Golden 回放与自动对账框架（RNG / 元数据 / 联合求解）**：
   - [simulator/golden/models.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/golden/models.py)、[simulator/golden/replay.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/golden/replay.py)：`_load_spirit_trajectory_skills` 过滤 `UseType == "Passive"` 被动技能入口并移除冗余的 `hidden_servant_sids` 屏蔽；接入 `_required_ult_energy` 与忆灵自动连携/友方点名队列同步；
   - [simulator/golden/parser.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/golden/parser.py)：`_infer_friend_select_target_uid` 新增 `_parse_event_time_ms` 过滤贴近下一技能 `OnBeforeSkillUse` pre-hook 的属性变化（`0.0 <= dt_next <= 50.0` ms 且 `dt_cur >= 200.0` ms），防止友方点名被后续动作前摇误覆盖；
   - [simulator/vm/reconcile/models.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/reconcile/models.py)、[metadata.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/reconcile/metadata.py)、[metadata_trackers.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/reconcile/metadata_trackers.py)、[auto_rng.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/reconcile/auto_rng.py)：抽取 `_has_random_single_retarget` 并新增 `_get_servant_bounce_skill_ids()`，扩展 `PlayerAttackTracker` 处理 `dtype == "Servant"` 的随机弹射抽取（含首波 `150ms` 破韧停顿容差），并在 `auto_rng.py` 接入行动延迟概率提供器（`_action_delay_chance_provider`）；
   - [simulator/vm/reconcile/runner.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/reconcile/runner.py)：重构 `_run_resolve_ambiguous(*, allow_skip_earlier=...)` 与 `_run_resolve_chances()`，首轮按 `Ambiguous(allow_skip_earlier=False) -> DoT -> CHANCE` 求解后增加 4 轮 `_post_round` 联合迭代（`Ambiguous(allow_skip_earlier=True) -> DoT -> CHANCE`）。

---

## 2. 当前实测与回归验证快照

- **快速单测回归**（`python -m pytest -q`）：**`102 passed, 24 deselected in 10.94s`**（调试期未执行全量慢速套）。
- **VM 静态覆盖率审计**（`python -m simulator.vm.audit_vm_coverage`）：
  - 已注册 Task `205` | Predicate `177` | 可裁剪表现节点 `273`；
  - `5StarLightCone`：`100.0%` | `RelicSet`：`100.0%` | `5StarAvatar`：`98.9%` | `BattleEvent`：`98.2%` | `Monster`：`97.9%`（各域缺失 Predicate 均 `0`）。
- **关卡 `30326041` 阶段性截断验证**：
  ```powershell
  python scripts/diff_log_turn.py battle_logs/battle_20261130_060208.jsonl --extra-maze-buffs 3031366,151104 --av 125.27 --av-budget 127.0 --timeline --summary
  ```
  - `av=0.00 ~ 110.32`：全部 8 个前序回合 **`[OK]`**（单动误差 `<= 0.000002%`）；
  - `av=125.27`：`GT = 26589942.78` vs `SIM = 26535850.24`，整体误差由 `6.077428%` 降至 **`0.203432%`**（总差 `-54092.60`）；
  - `德谬歌` `1141501`（`CyreneServant_Skill01_Rank01`）：`Servant = 588798.50`、`Break = 7514.76`、`True = 143115.18` 均为 **`1.000000x`**；`[META_ATK_RT]` (`hits=11 kept=6 skips=['aoe@0:5']`) 与 `[META_RT]` 精准还原全部 6 段随机弹射（总差 `0.00`）；
  - `forced` 由 `33` 降至 **`18`**（均为 `av >= 127.0` 预算外动作）；`[FSEL]` 正常打印 `1141502` 第 1 次选 `长夜月`，第 2 次（真实在 `av=137.90`）因 `--av-budget 127.0` 截断而回退默认值，导致截断预览中 `av=137.90` 显示 `0.894260x`。

---

## 3. 已定位未改根因：av=125.27 剩余 0.203432%（SIM[62:92]）

在 `av=125.27` 窗口中，`SIM[0:62]` 与 `SIM[92:]` 已完全吻合（`[108:112]` 仅为 `Break/True` 结构拆行且合计差 `0.00`），全部偏差集中于 `SIM[62:92]` 两动：

1. **乘区比值数学验证（知更鸟•晴歌 `HyperValue` 差值）**：
   - 官方配置 `AvatarSkillConfig.json`（`SkillID=151204`）与 `AvatarSkillTreeConfig.json`（`PointID=1512101`）定义：`HyperValueMax = 50`，`MAvatar_RobinS_00_Fever_DefIgnore` 无视防御 `0.15 + 0.005 * HyperValue`，`MAvatar_RobinS_00_SkillTree_Point01_CritDmg` 暴伤 `0.40 + 0.015 * HyperValue`。
   - **`小伊卡` #2（`1140901`，`GT/SIM[62:82]`，日志 `L3351`）**：
     - 实测比值：`Servant = 610066.92 / 602626.12 = 1.0123473`，`风堇:Additional = 56796.85 / 56104.12 = 1.0123472`（全队伍共享同一偏差倍率）；
     - 纸面验证 **SIM `HyperValue = 46.5` vs GT `48.5`（少 `2.0`）**：
       - 无视防御乘区比（`0.3825 -> 0.3925`）：`(1000 / 1637.875) / (1000 / 1648.375) = 1.0064107`；
       - 暴伤乘区比（`+0.03` 暴伤）：`5.1158 / 5.0858 = 1.0058988`；
       - 乘积 `1.0064107 * 1.0058988 = 1.0123473`（与实测一致到 7 位小数）。
   - **`长夜` #2（`1141307`，`GT/SIM[82:92]`，日志 `L3415`）**：
     - 实测比值：`1020817.84 / 1017786.70 = 1.0029782`，`1276022.30 / 1272233.37 = 1.0029782`；
     - 纸面验证 **SIM `HyperValue = 49.5` vs GT `50.0` 上限（少 `0.5`）**（GT `L3441-3442` 实录 `1409` `CriticalDamage` 紧接跳至 `1.05176 -> 2.20176`，即 `+1.15 = 0.40 + 0.015 * 50.0`）：
       - 无视防御乘区比（总无视防御 `0.6975 -> 0.7000`）：`1317.625 / 1315.0 = 1.0019962`（后一动 SIM 已跳至 `def=0.7605`）；
       - 暴伤乘区比（`+0.0075` 暴伤）：`7.6604 / 7.6529 = 1.0009800`；
       - 乘积 `1.0019962 * 1.0009800 = 1.0029782`（与实测一致到 7 位小数）。

2. **时序错位根因**：
   - 在实机日志中，`L3070`（`1141502` 施放于 `长夜月` 拉条 `长夜`）后，首先触发 `L3079 OnTurnBegin(turn_owner=null)` —— 对应模拟器派发 `OnListenTurnBegin` 并清除 `MAvatar_RobinS_00_Passive_HyperCharge_TurnFlag`；随后 `L3089`（`141303` #2，标注为 `"环境/插队"`）在 **新回合内** 执行，因此其中的治疗钩子可正常触发 `TplHyperCharge_AddValue`。
   - 在当前 [replay.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/golden/replay.py) 中，`_fire_due_ults()` 于 `sim.advance_to_next_turn()` 之前运行且未阻断将跨过 `OnTurnBegin(turn_owner=null)` 边界的 `"环境/插队"` 终结技，致使 `141303` #2 先于 `长夜` `OnTurnBegin` 触发，`风堇` / `小伊卡` 身上仍保留前一动 `1141301` 的 `TurnFlag` 而漏加 `HyperValue`。

---

## 4. 下次会话续接清单

1. **修复 `av=125.27` 终结技边界顺序并归零**：
   - 检查并修复 [replay.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/golden/replay.py) 中 `"环境/插队"` 终结技（如 `141303` #2）与后续 `OnTurnBegin(turn_owner=null)` / 忆灵进回合的先后顺序，同步追踪 `L3079` 至 `L3442` 间每次 `HyperValue` 变动来源；
   - 使用 `--av 125.27 --av-budget 127.0 --timeline --summary` 复验 `av=125.27` 误差 `< 0.0001%`。
2. **放宽 `--av-budget` 推进整场 `30326041` 收口与回归**：
   - 逐步扩大 `--av-budget` 至 `142.0` 及整场结束，清理剩余分歧，直到全指标达成（`total_err < 1e-6`, `max_turn_err < 1e-6`, `forced_or_failed == 0`, `enemy_hit_mismatches == []`）；
   - 新增 `simulator/vm/test_vm_30326041_alignment.py` 与对应单元回归，之后统一运行全量 `python -m pytest -m "slow or not slow" -v` 与 `python -m simulator.vm.audit_vm_coverage`。
3. **顺序推进剩余两份虚构日志**：
   - `30326041` 彻底归零且回归通过后，再依次对账 `30326042`（[battle_20261203_030952.jsonl](file:///D:/Downloads/StarRail-Combat-Simulator/battle_logs/battle_20261203_030952.jsonl)）与 `30326043`（[battle_20261203_031656.jsonl](file:///D:/Downloads/StarRail-Combat-Simulator/battle_logs/battle_20261203_031656.jsonl)）。

---

## 5. `30326041` 全量收口与回归验证（2026-12-02 10:05）

- **整场对账结果**（`battle_logs/battle_20261130_060208.jsonl`, `--extra-maze-buffs 3031366,151104`）：
  - `turn=21/21`, `ult=21/21`, `sp=0`, `ult_e=0.00`, `mem=0.0`, `pres=0`, `forced=0`, `enemy_hit_mismatches=[]`；
  - `gt_total=108071122.64`, `sim_total=108071123.42`, `total_err=0.000001%`, `max_turn_err=0.000002%`（24/24 AV 窗口全部 `[OK]`）。
- **收口阶段关键修复**：
  1. [replay.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/golden/replay.py) & [core.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/core.py)：完善波次/忆灵 `OnTurnBegin` 边界的 `"环境/插队"` 终结技阻塞，并订阅 `on_sub_action_execute` 消除忆灵子动作 `forced` 误报（`forced=3 -> 0`）。
  2. [modifier_engine.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/modifier_engine.py)：修复 `Unique/EntityUnique` 重建 `SubModifierList` 父节点时重复派发 `OnModifierAdd`（`replaced_existing` 标记）；修复 `Replace/ReplaceByCaster` 且无 `LifeTime` 配置时清除旧 `mod.life_time`。
  3. [runner.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/reconcile/runner.py) & [auto_rng.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/reconcile/auto_rng.py) & [metadata_trackers.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/reconcile/metadata_trackers.py)：`_run_resolve_ambiguous` 改按 `(-round(slot.av, 2), idx)` 排序并仅在 `best_err < threshold` 时锁定 `committed_keys`；增加 `servant_retarget_indices` 过滤与 4 人队列边缘扩散主目标确定性推导。
  4. [stage_director.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/stage_director.py)：恢复 `StageAbility_Elation` 的欢愉命途门控，并同时检查 `allies_pre` 与 `appended_global_avatar_ids`（通过 `get_avatar_config` 读取 `AvatarBaseType == "Elation"`），避免非欢愉队伍在月度忘却（`30126122`/`30126123`）中额外生成 `BattleEvent_70001`。
- **新增单测与全量回归**：
  - 新增 [test_vm_30326041_43_alignment.py](file:///D:/Downloads/StarRail-Combat-Simulator/simulator/vm/test_vm_30326041_43_alignment.py)（`test_vm_30326041_20261130_060208`）；
  - 全量 20/20 慢速实机对齐用例（`30326041`、`30325041-43`、`30126121-23`、`30510021`、`30511012`、`30511021`、`420564-84`、`1052096`）全部 **PASSED**；
  - `python -m simulator.vm.audit_vm_coverage`：`205` Task / `177` Predicate / `273` 可裁剪节点，缺失 Predicate 与未支持 OpCode 均为 `0`。

---

## 6. 2026-12-02 下午：V1 / V3 / V4 结构收敛与并行 WIP 回归标注

- **回归基准**：V1 / V3 / V4 改动前全量回归基线为 `129 passed, 0 failed`（含 `30326041` 全场对齐）。
- **本次已落地结构收敛（V1 / V3 / V4）**：
  - **V1（统一声明式 7 阶段生命周期）**：[stage_director.py](file:///Users/yunkaichen/Downloads/starrail/simulator/vm/stage_director.py) 引入 `StageBootstrapState`、`run_pre_tech_bootstrap`（Phase 1–4）、`run_post_enter_bootstrap`（Phase 5–7）与 `_sync_entity_full_hp`（彻底去除 `ent.max_hp = new_max` 写回与零散 `sim._pre_*` 标志位）。
  - **V3（`__LEVEL__` 按 Ability 作用域隔离动态值）**：[runtime.py](file:///Users/yunkaichen/Downloads/starrail/simulator/vm/runtime.py) 新增 `set_ability_dynamic_value(..., mirror_entity=False)` 与 `set_dynamic_value(..., scope="")`（`ContextAbility` + `__LEVEL__` 隔离），[dynamic_ops.py](file:///Users/yunkaichen/Downloads/starrail/simulator/vm/ops/dynamic_ops.py)、[stage_ops.py](file:///Users/yunkaichen/Downloads/starrail/simulator/vm/ops/stage_ops.py)、[predicates.py](file:///Users/yunkaichen/Downloads/starrail/simulator/vm/ops/predicates.py) 同步收敛。
  - **V4（诊断能力增强）**：[turn_ops.py](file:///Users/yunkaichen/Downloads/starrail/simulator/vm/ops/turn_ops.py)（`BE_NEW`）、[combat_ops.py](file:///Users/yunkaichen/Downloads/starrail/simulator/vm/ops/combat_ops.py)（`_diag_last_dmg_ability`）、[diff_log_turn.py](file:///Users/yunkaichen/Downloads/starrail/scripts/diff_log_turn.py)（`--init-diag`、`atk=...`、`ab=...`）。
  - **契约单测**：[test_stage_runner.py](file:///Users/yunkaichen/Downloads/starrail/simulator/vm/test_stage_runner.py) 新增 3 个 V1 / V3 / V4 契约测试（快测总数 `107`）。
- **重要标注 — 未回退并行改动及 4 个慢测失败根因**：
  - 当前快照完整保留同工作区并行任务（任务 2）的在研改动（含 `simulator/vm/target_alias.py:441-443`、`simulator/vm/ops/combat_ops.py:1216-1230`、`simulator/vm/modifier_engine.py:2212-2226`、`simulator/vm/executor.py`、`simulator/core.py`、`simulator/effects.py`、`simulator/vm/reconcile/*`）。
  - `python3 -m pytest -p no:cacheprovider -m "slow or not slow" -v` 结果为 **`128 passed, 4 failed (449.31s)`**；4 个失败全部由 `simulator/vm/target_alias.py:441-443` 对 `AttackTargetList` / `ParamEntityAttackTargetList` 按 `sim.entities` 索引重排导致（本次按要求**不回退**，待并行任务收口后统一修复，例如保留原攻击顺序或改按站位顺序）：
    1. `test_vm_30325042_20261122_233304`：`av=45.26`（`err=0.080015%`），`Ability23042` `AttackTargetList` 重排致 `惊梦` 落在 `幼蛰虫_5` 后（`133760.62` vs GT `115925.87`）；
    2. `test_vm_30326041_20261130_060208`：`av=278.41`（`total_err=0.003002%`，其余 23/24 动全部 `[OK]`），`风堇:Additional`（`Ability23042` `AttackTargetList`）`329451.11` vs GT `332068.34`；
    3. `test_vm_30511021_20261128_031017`：`av=33.76`（`total_err=0.107949%`），`真珠` `SkillMazeInLevel` / `Skill04_Phase02` `AttackTargetList` 重排为 `[1, 3, 0, 4, 2]`，致 `(2,15)` / `(2,17)` 漏判非暴击；
    4. `test_vm_30510021_20261027_012050`：`av=67.00`（`total_err=1.012382%`），`Pearl Skill04_Phase02` / `YaoGuang PassiveSkill` `AttackTargetList` 重排致 `千星戍卫_1` 提前 3 段弹射死亡（`[RTSKIP] idx=145,146,148`）。
- **后续更新标注**：上述 `simulator/vm/target_alias.py` 对 `AttackTargetList` 的重排改动已在后续 `30326042` WIP 提交（`6ac6277`）中回退；旧版 V1 录屏及对应 WIP 进度档已移除，后续 `30326042` / `30326043` 将直接基于新版 V2 录屏推进。
