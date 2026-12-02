# 新版 V2 Veritas DLL 与模拟器改造进度台账（2026-12-03）

- **Updated**: 2026-12-03 03:36 (Asia/Tokyo)
- **Simulator Branch**: `dev`（Base Commit: `6ac6277`，含大规模 V2 接入未提交改动）
- **DLL Repo (`D:\Downloads\veritas-srsim`)**: 最新提交 `0e29721`（`b69b504` -> `edbbb61` -> `0e29721`）
- **Status**: V2 DLL 编译、实机侧载链接、V2 日志录制与历史对齐日志升级已落地；当前主线正在攻关实机 V2 周本 `1052106`（DoT 队），随后推进 `30326042` / `30326043` 新录屏；**项目规范与索引文档尚未全面切换至 V2 架构，代码中仍保留 V1 兼容尾巴**。

---

## 1. 已完成成果

### 1.1 新版 V2 `veritas.dll` 与录制链路
- **IL2CPP 版本自适应**（`D:\Downloads\veritas-srsim\src\entry.rs`）：支持自动识别 `4.7.0`（槽位 `116..170`）与 `4.7.51`（槽位 `127..181`）API 表偏移。
- **V2 精简战斗遥测输出**（`src/v2.rs`、`src/subscribers/battle.rs`、`src/models/`）：
  - `OnSetBattleLineup`：记录角色顺序、光锥 ID / 叠影（`light_cone_ids`、`light_cone_ranks`）与 `maze_buff_ids`；
  - `OnBattleBegin`：带出 `schema_version: 2`、全队面板与星魂/初始能量快照（`team`）、`maze_buff_ids` 与 `wave0_enemies`；
  - `OnDamage`：直接携带 `is_crit`、`ability_name`、`formula_type`、`hp_initial / hp_final` 等字段；
  - `OnUseSkill`：直接携带 `selected_target` 与 `targets`；
  - `OnModifierAdd / OnModifierStack / OnModifierResist`：输出精简 Modifier 流与 `behavior_flags`（`0e29721` 修复了同 AV 叠层重复发 `OnModifierAdd` 的去重问题）；
  - `OnRngChoice`：提供直读随机抉择事件通道。
- **编译部署与免注入链接**：
  - 最新产物已输出至仓库根目录 [veritas.dll](../veritas.dll)（`20,347,904` bytes）；
  - 游戏根目录 `D:\cyk\86ae9acccf8443e18fca6950e0181288\games\Star Rail Games\Astrolabe.dll` 已建立指向 [veritas.dll](../veritas.dll) 的 `SymbolicLink`（保留原版 `Astrolabe.dll.bak_0.2.57`）。
- **录制器同步**：[record_battle.py](../record_battle.py) 已适配 V2 事件格式、降噪高频事件输出并稳定落盘 `battle_logs/battle_*.jsonl`。

### 1.2 模拟器 V2 直读接入与老包袱清理
- **已移除的旧模块**：
  - 彻底删除 `simulator/plugins/_helpers.py`（`simulator/plugins/` 目录已清空）；
  - 彻底删除暴力试跑求解器 `simulator/vm/reconcile/dot_rng.py`（1,255 行）；
  - [codegen.py](../simulator/vm/reconcile/codegen.py) 移除插件代码生成，[runner.py](../simulator/vm/reconcile/runner.py) 移除 `use_existing_plugin` 参数。
- **V2 直读链路接入**：
  - [metadata.py](../simulator/vm/reconcile/metadata.py) & [metadata_trackers.py](../simulator/vm/reconcile/metadata_trackers.py)：解析 V2 阵容快照、`maze_buff_ids`、`wave0_enemies`、`OnModifier*` 事件流与 `OnRngChoice`；
  - [auto_rng.py](../simulator/vm/reconcile/auto_rng.py)：新增 `attach_v2_rng_truth_providers`，对接 V2 抵抗/加层/随机抉择真值；
  - [runner.py](../simulator/vm/reconcile/runner.py)：基于 V2 角色快照（星魂/光锥/面板/速度）与 `is_crit` 执行回放对齐；
  - 全部 10 份对齐测试文件（`simulator/vm/test_vm_*_alignment.py`）已同步移除 `use_existing_plugin` 等旧调用参数（其中 [test_vm_30510021_alignment.py](../simulator/vm/test_vm_30510021_alignment.py) 保留 `_OCT_30510021_LOADOUTS` 以兼容 10 月旧版本角色配装）。
- **测试日志清理与转换**：
  - 工作区中原 20 份已对齐日志已升级转换至 V2 格式（尚未提交）；
  - 已删除 10 份未入测 `20261114–1116` 历史旧日志，以及被新录屏替代的两份旧 V1 虚构日志（`battle_20261130_060850.jsonl`、`battle_20261130_061628.jsonl`）和对应过时文档 `docs/ALIGNMENT_PROGRESS_30326042_20261202.md`；
  - 已更新 [ALIGNMENT_PROGRESS_30326041_20261202.md](./ALIGNMENT_PROGRESS_30326041_20261202.md) 中指向上述旧日志/旧文档的链接。

---

## 2. 当前实机 V2 录屏与攻坚队列

| 日志文件 | 关卡 | 阵容 / 体系 | 事件数 / AV | 当前状态 |
| :--- | :--- | :--- | :--- | :--- |
| [battle_20261203_005617.jsonl](../battle_logs/battle_20261203_005617.jsonl) | `1052106` | DoT 队（长局初版录屏） | 22,585 条 / 1175.20 AV | 保留参考 |
| [battle_20261203_014306.jsonl](../battle_logs/battle_20261203_014306.jsonl) | `1052106` | DoT 队（卡芙卡 / 加强态黑天鹅 / 海瑟音 / 藿藿） | 3,512 条 | **主线当前聚焦对齐中**（推进至黑天鹅 50% 叠层 V2 先知与 `Monster_W5_Gluttony_00` 机制） |
| [battle_20261203_030952.jsonl](../battle_logs/battle_20261203_030952.jsonl) | `30326042` | 超击破队（忘归人 / 加强态流萤 / 大丽花 / 同谐开拓者） | 14,701 条 / 373.85 AV | **V2 录屏已验收**（替代原 `060850`），待 `1052106` 收口后对账 |
| [battle_20261203_031656.jsonl](../battle_logs/battle_20261203_031656.jsonl) | `30326043` | 欢愉队（火花 / 银狼LV.999 / 星神★阿哈 / 真珠） | 11,080 条 / 83.60 AV | **V2 录屏已验收**（替代原 `061628`），排队待对账 |

> 注：其余 20 份历史日志（`20261025`–`20261130_060208`）仍在工作区待整波重构收口后统一跑全量慢速回归验收。

---

## 3. 遗留老 DLL（V1）时期问题与待清理清单

### 3.1 项目文档尚未按 V2 架构刷新
- **[AGENTS.md](../AGENTS.md)**（`11/26`）：
  - 仍保留已删除接口参数 `use_existing_plugin=False`；
  - 阶段一/命令行规范仍围绕 `--extra-maze-buffs`、手核 `character_db_export.json` 与前 20 行 `ActionDelay` 推测展开，尚未更新为 V2 `OnBattleBegin` 直读链路及新版 `veritas.dll` / [record_battle.py](../record_battle.py) 规范。
- **[CODEBASE_INDEX.md](../CODEBASE_INDEX.md)**（`11/25`）：
  - 第 7 行存在死链 `docs/PROGRESS_ApocalypticShadow_420564-84.md`；
  - 第 72 / 80 / 93 行仍将已清空的 `simulator/plugins/`（`log_<tag>.py`）写成现役单场真值方案；
  - 仍标注“24 份官方实机日志”。
- **[README.md](../README.md)**（`12/01`）：未记录新版 V2 DLL、`schema_version: 2` 与 [record_battle.py](../record_battle.py) 录制工作流，命令行示例仍以 `--extra-maze-buffs` 为主。
- **历史归档文档**（[PROGRESS_DoT_1052096_Hysilens.md](./PROGRESS_DoT_1052096_Hysilens.md)、[VM_COVERAGE_PROGRESS_20261201.md](./VM_COVERAGE_PROGRESS_20261201.md) 等）：保留历史上下文，仍含 `dot_rng.py`、`--init-ep`、`--tech-users` 等旧期用法。

### 3.2 代码与测试中的 V1 兼容尾巴
- **双轨 V1 启发式反推逻辑（暂留兼容，待去壳）**：
  - [metadata.py](../simulator/vm/reconcile/metadata.py) & [metadata_trackers.py](../simulator/vm/reconcile/metadata_trackers.py)：`schema_version` 默认仍为 `1`，保留 `resolve_team_roster`、`infer_entry_technique_stance`、靠 `OnStatChange` 猜初始敌方及靠 HP 扣减猜目标等 V1 逻辑；
  - [auto_rng.py](../simulator/vm/reconcile/auto_rng.py)：保留 V1 阿哈回合扣血回退（`elif meta.aha_turns`）、敌方受击差额反推与记忆灵歧义槽逻辑；
  - [runner.py](../simulator/vm/reconcile/runner.py)：保留 V1 暴伤比值反推未暴击试跑循环；
  - [parser.py](../simulator/golden/parser.py)：保留 `schema_version == 1` 解析分支；
  - [simulator/vm/reconcile/\_\_init\_\_.py](../simulator/vm/reconcile/__init__.py) 与 [codegen.py](../simulator/vm/reconcile/codegen.py) docstring 仍留有“插件自动生成器 / 插件脚本”描述；
  - [scripts/diff_log_turn.py](../scripts/diff_log_turn.py)、[reconcile_generator.py](../simulator/vm/reconcile_generator.py)、[gen_reconcile.py](../gen_reconcile.py) 仍保留老日志示例路径与 `--extra-maze-buffs` / `--init-ep` / `--tech-users` 覆盖开关。
- **失效单测**：
  - [test_reconcile_generator.py](../simulator/vm/test_reconcile_generator.py) 中的 `test_memosprite_deficit_inference_on_184651` 仍引用已在工作区删除（`D`）的 `battle_logs/battle_20261114_184651.jsonl`。

### 3.3 本地临时构建/迁移残留（未入 git）
- `.cache/` 目录存在 `v2_migration_staging/`、`veritas_locked_20261202_215341.dll`、`veritas_locked_20261202_223642.dll`、`pytest-cache-files-*`、`tmp*`；
- 根目录存在 `.agent-tmp/`。

---

## 4. 下一步收口路线

1. **完成 DoT 新实机 V2 对齐**：待主线在 [battle_20261203_014306.jsonl](../battle_logs/battle_20261203_014306.jsonl)（`1052106`）通过 V2 直读先知完成 `< 0.0001%` 归零并补充测试。
2. **推进虚构两关 V2 对齐**：按单关聚焦原则依次对齐 [battle_20261203_030952.jsonl](../battle_logs/battle_20261203_030952.jsonl)（`30326042`）与 [battle_20261203_031656.jsonl](../battle_logs/battle_20261203_031656.jsonl)（`30326043`）并在 [test_vm_30326041_43_alignment.py](../simulator/vm/test_vm_30326041_43_alignment.py) 落地回归用例。
3. **V1 彻底退场与全仓文档刷新**：
   - 修复或移除 [test_reconcile_generator.py](../simulator/vm/test_reconcile_generator.py) 中依赖 `184651` 的失效单测；
   - 按实际需要收口或移除剩余 V1 反推兼容代码及 `.cache/` / `.agent-tmp/` 临时残留；
   - 按 V2 架构全面更新 [AGENTS.md](../AGENTS.md)、[CODEBASE_INDEX.md](../CODEBASE_INDEX.md) 与 [README.md](../README.md)。
4. **全量回归并提交**：运行 `python -m pytest -m "slow or not slow" -v` 与 `python -m simulator.vm.audit_vm_coverage`，确认全绿后干净提交 `StarRail-Combat-Simulator` 与 `veritas-srsim` 两个仓库。
