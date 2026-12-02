# 关卡 30326042 实机对账与 VM 进展归档（2026-12-02）

- **Updated**: 2026-12-02 18:56 (Asia/Tokyo)
- **Branch**: `dev`
- **Base Commit**: `a07241d`
- **Focus Stage**: `30326042`（[battle_20261130_060850.jsonl](file:///Users/yunkaichen/Downloads/starrail/battle_logs/battle_20261130_060850.jsonl)，`--extra-maze-buffs 3031354,151104`，配队 `['大丽花', '流萤', '忘归人', '开拓者']`，整场至 `381.65 AV`）
- **Pending Queue**: `30326043`（[battle_20261130_061628.jsonl](file:///Users/yunkaichen/Downloads/starrail/battle_logs/battle_20261130_061628.jsonl)）——严格遵循 [AGENTS.md](file:///Users/yunkaichen/Downloads/starrail/AGENTS.md) 单关聚焦铁律，待 `30326042` 全量 `< 0.0001%` 收口后再推进。

---

## 1. 本轮已落地的 VM 内核、调度与对账修改（15 个文件）

1. **恢复 `AttackTargetList` 顺序，修复 `av=56.98` 空槽站位错位并解除 `a07241d` 遗留回归**：
   - [simulator/vm/target_alias.py](file:///Users/yunkaichen/Downloads/starrail/simulator/vm/target_alias.py)：移除 `AttackTargetList` / `ParamEntityAttackTargetList` 按 `sim.entities` 索引重排的 3 行在研改动，保留 `ctx.attack_target_ids or ctx.ability_target_ids` 原攻击顺序（修复 `av=56.98` 溅射误伤，同时消除 `a07241d` 中标注的 4 个慢测回归根因）。

2. **追击与亡语/补怪队列优先级及无存活敌方守卫**：
   - [simulator/vm/ops/turn_ops.py](file:///Users/yunkaichen/Downloads/starrail/simulator/vm/ops/turn_ops.py)：从 `preempt_follow_up` 移除 `"MonsterDeathRattle"`、`"MonsterDeathRattleTogether"`、`"MonsterSummon"`，交由 `scheduler.py` 在清场（`not has_living_enemy`）时按 `immediate_priority < 10` 抢占，而场上仍有存活敌方时（如 `av=71.24` boss `月夜天马` 存活）由我方追击（`大丽花` `Avatar_Constance_00_Insert_SelectTarget`）先结算再执行亡语与无限波次补怪；同步补齐 `SkillIndex` 插入动作分类映射（`ELATION_SKILL` / `FOLLOW_UP` / `IMMEDIATE_EXTRA_TURN`）及我方标签插入动作在无存活敌方时的提前退出与 `_on_abort` 回调。

3. **击破与同 Hit 冗余韧性（Exo-Break）隔离开关与同帧 Modifier 延迟隔离**：
   - [simulator/effects.py](file:///Users/yunkaichen/Downloads/starrail/simulator/effects.py)、[simulator/vm/ops/combat_ops.py](file:///Users/yunkaichen/Downloads/starrail/simulator/vm/ops/combat_ops.py)：
     - `ReduceToughnessEffect` 补充 `is_broken_pre` 弱点命中判定，使已破韧状态触发冗余韧性时可正常削韧；
     - 接入 `_active_before_hit_order_span` 排除 `OnBeforeHit` 阶段临时挂载在攻击者身上的 `BreakDamageAddedRatioBase` / `BreakDamageAddedRatio`；
     - 在 `for _brk_iter in range(8):` 循环前记录 `break_loop_start_order` 并跟踪 `did_normal_break_this_hit`，当同一击内先常规击破再紧接触发虚韧性击破（`did_normal_break_this_hit and is_red_stance_break`）时，扣除或跳过本次击破循环内 `OnBeingBreak` 才挂载到受击方身上的 Modifier（如 `MCommon_SuperArmorBreak` 的 `+50%` 易伤及 `AllDamageReduce` / `AllDamageTypeResistance` / `BreakDamageTakenRatio`），同时保留跨 Hit 击破（如 `忘归人:Ultimate` 第 2 Hit 破主韧性、第 5 Hit 破虚韧性）的正常易伤加成，将 `av=71.24` `流萤:Break` 对 `忆域迷因` 虚韧性击破从 `80499.17` 收敛至 `62530.61`（GT `62531.22`）。

4. **亡语批处理与波次/回合边界时序收敛**：
   - [simulator/lifecycle.py](file:///Users/yunkaichen/Downloads/starrail/simulator/lifecycle.py)：`defer_or_dispatch_listen_die` 在 `in_dying_batch` 期间延后 `OnListenCharacterDie`，`drain_dying_batch` 按死亡批次顺序重排 `pending_listen_die`，`_finalize_limbo_entity` 统一经 `defer_or_dispatch_listen_die` 派发。
   - [simulator/vm/stage_director.py](file:///Users/yunkaichen/Downloads/starrail/simulator/vm/stage_director.py)：波次切换后在 `sched.action_frame()` 原子帧内依次派发 `OnWaveMonster` 与 `OnEnterBattle` 再统一 `drain_at_boundary()`，避免 `OnWaveMonster` 中途提前 drain 导致进波事件顺序颠倒。
   - [simulator/vm/modifier_engine.py](file:///Users/yunkaichen/Downloads/starrail/simulator/vm/modifier_engine.py)：同优先级回调按 `"SkillMaze"` 后置排序 tiebreaker。
   - [simulator/vm/executor.py](file:///Users/yunkaichen/Downloads/starrail/simulator/vm/executor.py)：`ByRandom` 全目标 Retarget 支持挂载 `sim.retarget_shuffle_provider`。
   - [simulator/golden/replay.py](file:///Users/yunkaichen/Downloads/starrail/simulator/golden/replay.py)：`pre_turn_end` 终结技插队检查增加无非控制器存活敌方守卫。

5. **自动对账 RNG 抽取与对称目标联合求解升级**：
   - [simulator/vm/reconcile/metadata.py](file:///Users/yunkaichen/Downloads/starrail/simulator/vm/reconcile/metadata.py)、[models.py](file:///Users/yunkaichen/Downloads/starrail/simulator/vm/reconcile/models.py)、[auto_rng.py](file:///Users/yunkaichen/Downloads/starrail/simulator/vm/reconcile/auto_rng.py)：提取实机 `enemy_death_order`，挂载 `attach_retarget_shuffle_provider`（同 AV 按死亡序、开局 `av=0.00` 登记 `retarget_shuffle` 歧义槽）。
   - [simulator/vm/reconcile/metadata_trackers.py](file:///Users/yunkaichen/Downloads/starrail/simulator/vm/reconcile/metadata_trackers.py)、[metadata_post.py](file:///Users/yunkaichen/Downloads/starrail/simulator/vm/reconcile/metadata_post.py)：扩展 `Bounce` 技能（`is_active_bounce` 与 `EnemySelect` 主目标）跟踪，修正 `_pending_neutral_enemy_hps` 列表缓冲。
   - [simulator/vm/reconcile/runner.py](file:///Users/yunkaichen/Downloads/starrail/simulator/vm/reconcile/runner.py)：升级 `_calc_crit_adjusted_focus_err` 按分类 L1 非对称损失评分；限制 2-目标抵抗子集补充至当前焦点 AV 且 `len(by_tgt) == 3`；在 `_run_resolve_chances` 中加入按 `(av, caster_id, ability_name, target_id)` 聚合的对称目标 `swap_groups` 互换试探。

---

## 2. 当前实测与回归验证快照

- **快速单测回归**（`python3 -m pytest -p no:cacheprovider -v`）：**`107 passed, 25 deselected in 9.85s`**（调试收尾阶段按 `AGENTS.md` 未运行完整慢测套件）。
- **`av=71.24` 截断验证**（`python3 scripts/diff_log_turn.py battle_logs/battle_20261130_060850.jsonl --extra-maze-buffs 3031354,151104 --av 71.24 --av-budget 72.5 --timeline --summary`）：
  - `av=0.00`：`[OK] 0.000004%`（`大丽花`）
  - `av=44.53`：`0.000628%`（`忘归人` `1.000000x` / `流萤:Skill` `1.000000x` / `流萤:Break` `0.999992x`，见下文第 2 项）
  - `av=48.38`：`[OK] 0.000004%`（`大丽花`）
  - `av=48.93`：`[OK] 0.000003%`（`开拓者`）
  - `av=56.98`：`[OK] 0.000011%`（`忘归人`）
  - `av=71.24`：总误差由 `0.443558%` 降至 **`0.169143%`**：
    - `大丽花:Follow-Up` `5792.27` vs `5792.27`（`1.000000x`）
    - `忘归人:Break` `608898.20` vs `608898.22`（`1.000000x`）
    - `忘归人:Ultimate` `17544.24` vs `17544.27`（`1.000002x`）
    - `流萤:Skill` `22884.42` vs `22884.42`（`1.000000x`）
    - `流萤:Technique` `24332.26` vs `24332.26`（`1.000000x`，`DefenceDown ov=False` 已自动收敛至 `忆域迷因_1`）
    - `流萤:Break` `3969376.96` vs `3969415.63`（`0.999990x`）
    - `大丽花:Break` `204613.55` vs `212798.09`（`0.961538x`，见下文第 1 项）
  - **受击错配**：在 `--av-budget 72.5` 预算范围内（`av <= 72.5`）**0** 个 `enemy_hit_mismatches`（截断外 `av >= 105.28` 的 `sim=()` 项待后续预算放开后逐个验证）。

---

## 3. 下次会话继续入口

1. **`av=71.24` 剩余 `0.169143%`（`大丽花:Break` `204613.55` vs `212798.09`，`sim/gt = 0.961538x = 25/26`）**：
   - 根因已定位：`大丽花:Follow-Up` 结算同谐主 A2 行迹（`Avatar_PlayerGirl_20_Skill03_Phase02` 伴舞增伤）时，实机场上仅 Boss `月夜天马` 存活（1 个敌人，`+60%` 增伤，`pct=3.6000`，超击破 `65476.33`），而模拟因刚被 `流萤:Technique` 击杀的 2 只 `幼蛰虫` 仍处于亡语悬停态（`_in_deathrattle_limbo=True` 且 `hp=0.0`），导致数量统计为 3 个敌人（`+40%` 增伤，`pct=3.1500`，超击破 `57291.80`），差值恰为 `65476.33 - 57291.80 = 8184.53`。
   - 排查并修正 VM 目标/敌方数量统计对 `hp <= 0` 或亡语悬停实体的过滤，使 `av=71.24` 归零后复验。
2. **`av=44.53` `0.000628%` 与 `av=71.24` `流萤:Break` `0.999990x` 微小击破特攻差**：
   - 实机 `1310` 开大进入 `RedMode` 前（`av=44.53 #1`）`OnStatChange` 与反推击破特攻一致（`6.56936440`）；但进入 `RedMode` 后（`av=44.53 #2/#3` `5.993934 -> 5.994000`、`av=71.24` `5.753934 -> 5.754000`），实机 `OnDamage` 均比自身 `OnStatChange` 多出精确 `+0.000066`。需对比 `Avatar_Advanced_Sam_00_SkillTree03` 与后续离开/再进 `RedMode` 回合确认来源。
3. **继续往后推进 `30326042` 至 `381.65 AV` 收口**：
   - 完成第 1 项后执行 `--av-budget 170.0 --summary`，顺次排查 `av=83.16`（当前截断表显示 `0.807226%`）、`av=97.94` 及后续 `enemy_hit_mismatches`，整场 `< 0.0001%` 归零后新增 `simulator/vm/test_vm_30326042_alignment.py` 并运行全量慢测回归（`python3 -m pytest -m "slow or not slow" -v`）。
