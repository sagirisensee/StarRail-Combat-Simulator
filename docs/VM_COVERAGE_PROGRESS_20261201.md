# VM 覆盖率扩展与审查交接进度（2026-12-01）

- **Updated**: 2026-12-01 19:22 (Asia/Tokyo)
- **Branch**: `dev`
- **Code Commit**: `9f3df98` (on top of `20cc891`)

---

## 1. 阶段性里程碑

1. **19/19 实机日志对账全绿（Commit `20cc891`）**：
   - 全量 **19 份** 慢速实机对齐测试（含关卡 `30511021` 的 `battle_20261128_032529.jsonl` / `battle_20261128_031017.jsonl` 以及 `30511012` 的 `battle_20261128_033442.jsonl`）全部通过。
   - 详见 [ALIGNMENT_PROGRESS_20261128_032529.md](ALIGNMENT_PROGRESS_20261128_032529.md)。

2. **五星角色 / 光锥 / 遗器 VM 覆盖率扩展与审查闭环（Commit `9f3df98`）**：
   - **覆盖率审计快照**（`python3 -m simulator.vm.audit_vm_coverage`）：
     - 已注册 Task 节点数 `204` | 已注册 Predicate 节点数 `172` | 可裁剪表现节点数 `266`；
     - `5StarLightCone`：`100.0%` (`39/39` Task, `100.0%` Predicate)；
     - `RelicSet`：`100.0%` (`20/20` Task, `100.0%` Predicate)；
     - `5StarAvatar`：`98.9%` (`130/158` Task 唯一类型, `100.0%` Predicate)；
     - 已撤回全部假 `_op_noop` 机械占位，仅将已核实的纯视觉表现混淆节点移入 `loader.py` 裁剪白名单，严格守住 `strict=True` fail-fast 红线。
   - **6 项 P0 + 5 项复核遗留修复落地**：
     1. **`Remodifier` 补齐 `ModifierName` 过滤**（`simulator/vm/executor.py`）：修复遐蝶 `Remodifier(ModifierName=...) -> InfectModifier(UseParamModifierToInfect=True)` 传染范围放大、泄漏其余 Modifier 的问题；
     2. **`RedirectActionDelayChange` 消费端与取消语义**（`simulator/vm/ops/modifier_ops.py`）：在 `_filter_action_delay_unlocked` 接通行动延迟重定向，并在 `_op_redirect_action_delay_change` 支持 `IsCancel`（即使同时传非空 `ToTargetType` 也正确移除映射）；
     3. **`AddRegardAsAttackType` 打通真实攻击者判定**（`simulator/vm/target_alias.py`, `simulator/vm/modifier_engine.py`, `simulator/vm/ops/predicates.py`）：为 `ExecutionContext` 增加 `attack_attacker_id`，由 `ModifierEngine.dispatch_event` 在 `OnBeforeHitAll` / `OnAfterAttack` / `OnListen*` / `*Being*` / `OnHPChange` 事件统一推导真实攻击者，`ByAttackType` 优先查询 `_regard_as_attack_types`；
     4. **插队队列谓词统一对齐 5 条真实队列与首顺位语义**（`simulator/scheduler.py`, `simulator/vm/ops/predicates.py`）：`ByCompareUnusedInsertAbilityCount`、`ByHasInsertAbilityPending`、`ByHaveInsertUltraWait` 遍历 `ActionScheduler` 5 条真实队列；新增 `_drain_executed_count` 使 `ByIsFirstInsertAbilityInQueue` 准确区分第 1 个与第 2+ 个插队回调；
     5. **`StackCustomUnselectable` 分阵营可见性与跨目标回收**（`simulator/vm/ops/modifier_ops.py`, `simulator/vm/modifier_engine.py`, `simulator/vm/target_alias.py`, `simulator/vm/enemy_port.py`）：解析 `TeamTypes`（如 `TeamDark` / `TeamLight` / `TeamNeutral`）写入 `_unselectable_by_teams` 并按观察者阵营过滤，避免我方奶/Buff 误屏蔽；同时在 `destroy_modifier` 中按关联目标精确回退状态；
     6. **`LoopTargetList` / `PerformDelayExecute` / `SetActionDelayNearTarget` / 动态值补齐 & 清理**（`simulator/vm/executor.py`, `simulator/vm/ops/modifier_ops.py`, `simulator/vm/ops/dynamic_ops.py`, `simulator/core.py`）：
        - `LoopTargetList` / `PerformDelayExecute` 同步透传 `param_entity_id` 与 `ability_target_ids`；
        - `SetActionDelayNearTarget` 支持 `NearType: "After" / "Before"` 就绪队列插位及非零 AV 偏移；
        - `SetDynamicValueByShield`（Team 模式）计入 `__LIGHT_TEAM__` 队伍共享护盾；`SetDynamicValueByAttackDamageData` 支持 `SumAlgorithm: "IgnoreConvert"`；
        - `TargetSortByFormation` 补齐我方轻队站位与记忆灵外侧排序（修复 `test_vm_30325041_20261122_232910` `av=72.73` 天谴先锋 `Skill01` 受击回归）；
        - 清理 `core.py` `_end_current_turn` 重复的 `_phase_saved_toughness_dmg_reduction` 恢复块。
   - **新增回归单测**（`simulator/vm/test_vm_opcode_semantics.py`）：
     - `test_relic_and_lc_predicates_and_tasks`
     - `test_five_star_avatar_remaining_predicates`
     - `test_five_star_avatar_remaining_tasks_and_target_selectors`
     - `test_p0_fixes_scheduler_queues_infect_loop_delay_unselectable_and_consumers`
     - `test_review_fixes_remodifier_cancel_regard_insert_first_and_team_unselectable`

---

## 2. 当前实测状态与交接验证指南

- **在 `TargetSortByFormation` 最后一笔修改之前**：
  - 快速单测 `/usr/local/bin/python3 -m pytest -p no:cacheprovider -v`：**`102 passed, 24 deselected in 6.67s`**；
  - 覆盖率审计 `/usr/local/bin/python3 -m simulator.vm.audit_vm_coverage`：通过（`204 / 172 / 266`）；
  - 全量慢速回归 `/usr/local/bin/python3 -m pytest -p no:cacheprovider -m "slow or not slow" -v`：**`125 passed, 1 failed in 211.45s`**（唯一失败为 `test_vm_30325041_20261122_232910` 在 `av=72.73` 的天谴先锋 `Skill01` 命中错配）。
- **在 `TargetSortByFormation` 修复之后**（按收工指示未重跑完整慢速套）：
  - 定点验证：
    ```bash
    /usr/local/bin/python3 scripts/diff_log_turn.py battle_logs/battle_20261122_232910.jsonl --extra-maze-buffs 3031359 --av 72.73 --av-budget 74
    ```
    结果：`av=72.73 天谴先锋` 受击错配已归零，`av=72.73` 单动误差 `0.000001%`。
- **交接测试建议运行命令**（拉取 `origin/dev` 后全量复验）：
  ```bash
  /usr/local/bin/python3 -m pytest -p no:cacheprovider -m "slow or not slow" -v
  ```

---

## 3. 已知后续待办 (P2 Backlog)

1. `simulator/lifecycle.py`（`run_ability_frame` 在 `emit_insert_start` 时派发 `OnBeforeAction`）及 `simulator/test_kernel_lifecycle.py` 拆分「纯插队帧」逻辑，待后续对接万敌 / 大丽花 / 白厄等监听角色实机日志时核实语义。
2. 部分预留但尚无实机写入端的状态字段（如 `_avatar_global_buff_states`、`_vtuber_in_field`、`_current_skill_is_dynamic_target`、`_current_skill_target_type`、`modifier_death_source`、`special_avatar_type`、`formation_row_index`、`is_body_part*`）待对应角色或怪物实机日志对账时按真实事件源接通。
