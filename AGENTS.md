# AGENTS.md — StarRail-Combat-Simulator 开发与实机日志对账规范

## 1. 对账效率与执行铁律（五大防踩坑红线 ⚡）

复盘表明，对账耗时 80% 均浪费在手写探索脚本、多线并行上下文污染、凭感觉盲猜与无截断全量模拟上。所有开发者与 Agent 必须严格恪守以下五条铁律：

1. **严禁编写 ad-hoc 探索脚本**：**严禁**在终端中编写 `python -c "import json..."` 遍历 JSON、`glob.glob` 搜索代码或手工解析官方配置表。反查官方配置/Hash 必须统一使用 `scripts/inspect_ability.py`，日志诊察必须统一使用 `scripts/diff_log_turn.py`。
2. **单关绝对聚焦（严禁多线开工）**：一次**只能聚焦推进 1 个关卡 / 1 份实机日志**。在前一个关卡实现全量 `< 0.0001%` 归零前，**严禁**在同一次会话中交叉对账其他关卡或切换日志，防止上下文剧烈抖动与自我干扰。
3. **强制 `--av-budget` 截断验证（调试期禁跑全量 `pytest`）**：调试期**只用 `--av-budget <av + 1.0>` 秒跑验证**（单次执行仅需 0.5 秒），**严禁每小批都跑 ~90s 的全量 `pytest`**；仅在当前分歧点完全修复确认前后多动是否过线、或整场推进彻底收口准备交付时，方可放开 `--av-budget` 跑全场与运行 `pytest` 回归。
4. **5分钟定性与“事不过二”收束（防盲猜内卷与爆 Quota）**：
   - **5分钟快速定性**：遇到分歧点，前 5 分钟内必须通过 `diff_log_turn.py --av <av> --av-budget <av+1> --timeline --summary` 输出最早分歧动作的 SIM 全乘区与 GT 伤害，计算精确比值 $R = \text{GT} / \text{SIM}$。
   - **数学证伪（严禁盲改试错）**：提出任何假设（自爆易伤、减伤层数、倍率反了）前，必须先算该假设的理论影响是否与比值 $R$ 吻合。数学上无法解释 $R$ 的假设直接在纸面淘汰，严禁盲改代码验证。
   - **事不过二强制收束**：同一分歧点尝试修复 2 次仍未归零，严禁无休止内卷或跨关卡跳跃，必须主动停下，保存代码并向用户汇报当前定位、比值 $R$、各乘区分解与两次尝试结论。
5. **遇盲区必沉淀增强官方诊断工具（严禁一次性口头猜）**：
   - 每次排障发现现有 `diff_log_turn.py` / `inspect_ability.py` 看不到关键运行时状态（如敌方多动子技能名、二动间隙大招插队拦截条件、终结技补能台账、未知伤害减免/护盾乘区等），**不要仅靠静态脑补猜测**，必须顺手将对应运行时观测字段永久补齐进 `scripts/diff_log_turn.py`（如 `--summary` 摘要或 `--timeline` 事件行），让下次同类问题一眼直接定位。

---

## 2. 官方工具秒查规范

### 2.1 日志分歧与逐动时间线诊察（必用 `scripts/diff_log_turn.py`）

1. **首次定位最早分歧点**：
   ```powershell
   python scripts/diff_log_turn.py <battle_log.jsonl> [--extra-maze-buffs <id1,id2>]
   ```
2. **定位到具体 AV 后，强制加 `--av-budget` 截断并聚焦时间线**：
   单动分歧优先传 `--av <av> --av-budget <av+1> --timeline --summary`（输出 GT `[SKILL]` 行、SIM 全乘区 `base / dmg% / def / res / vuln / crit`，减伤/护盾附带 `red=` / `bar=`，并附带敌方子动作 `[ESKILL]`、间隙插队检查 `[SUB_END]`、终结技补能 `[ULT_EN]` 及 `reconcile_log` 逐动汇总含 `ult_e`）：
   ```powershell
   python scripts/diff_log_turn.py <battle_log.jsonl> [--extra-maze-buffs ...] --av <av> --av-budget <av+1> --timeline --summary
   ```
3. **常用选项**：
   - `--av <float>` / `--av-window <float>`：定位目标 AV 窗口（默认半径 `0.20`）；
   - `--av-budget <float>`：模拟截断 AV（调试期提速核心开关）；
   - `--summary` / `--full`：打印 `reconcile_log` 逐动汇总表 / 传 `--av` 时不自动早停、跑完整场；
   - `--threshold <float>`：告警阈值（默认 `1e-6` 即 `0.0001%`）。

### 2.2 官方配置 / Hash / Excel 秒查（必用 `scripts/inspect_ability.py`）

底层 `GameDataLoader` 维护 `.cache/vm_ability_index_v1*.pkl` 磁盘索引（按目录 mtime 自动失效），严禁手写代码遍历：

```powershell
# 1) 按 Ability / InnerModifier / GlobalModifier / GlobalTemplate 精确或子串查询
python scripts/inspect_ability.py <SymbolNameOrSubstr> [--list] [--limit 20] [--max-chars 4000] [--full]

# 2) 反查一个或多个 .NET Hash 对应的字段名与引用符号位置
python scripts/inspect_ability.py --hash <int> [<int> ...]

# 3) 按光锥 EquipmentID / SkillID 查询 ParamList 与绑定 Ability
python scripts/inspect_ability.py --equip <id>

# 4) 按 MazeBuff ID 查询 InBattleBindingKey / ModifierName 与参数
python scripts/inspect_ability.py --buff <id>

# 5) 按 BattleEvent ID 查询配置、技能列表与 ParamList
python scripts/inspect_ability.py --battle-event <id>

# 6) 按 MonsterID 查询 MonsterConfig / MonsterTemplateConfig / JsonConfig
python scripts/inspect_ability.py --monster <id>
```

### 2.3 新日志首跑分流（必用 `scripts/new_log_triage.py`）

新录制的日志**先跑分流再看细节**，它把首个分歧自动归类为可行动的五类，并直接给出下一步排查动作：

```powershell
# 单份日志：输出判定 + 首个分歧现场（AV / 受击数 / R 值 / breakdown）+ 下一步
python scripts/new_log_triage.py battle_logs/battle_20261213_120000.jsonl

# 批量（默认串行）：--json 按行输出便于统计"新日志一次过率"；退出码 0=全对齐，2=存在未对齐
python scripts/new_log_triage.py battle_logs/*.jsonl --json
```

| 判定类别 | 含义 | 下一步 |
|---|---|---|
| `未实现官方节点` | `strict=True` 抛 `NotImplementedError` | `inspect_ability.py` 查语义 → 裁剪或实现算子 |
| `时序/受击错配` | 动作数/受击集合对不上 | `diff_log_turn.py --timeline` 看并排事件 |
| `随机真值缺失` | `forced_or_failed > 0` 且伤害不可归因 | 补 `auto_rng.py` provider 或要求录制补字段 |
| `数值乘区偏差` | Hit 数一致、R 命中 0.9/1.25/暴击等签名 | 按 breakdown 最大差值分项定位 |
| `补发泄漏` | `sp_granted` / `ult_e` / `memoria` 非零 | 核对 `Local_SPAdd`、击杀回能、忆质补发 |

### 2.4 VM 覆盖门禁（`--pve-only` + `--max-pve-gaps`）

```powershell
# 只看影响 PvE 战斗的缺口（自动排除对决/演化/拳愿/电视节目等游玩模式专属节点族）
python -m simulator.vm.audit_vm_coverage --pve-only --top 12

# CI 门禁：PvE 相关缺口超过上限时退出码 2（当前基线 570 次 / 137 类，只许降）
python -m simulator.vm.audit_vm_coverage --pve-only --max-pve-gaps 570
```

---

## 3. 实机日志对齐标准排障 SOP（五步法）

### 阶段一：首跑冒烟与开局前置偏差核对（0 ~ 5 分钟）
在深入细节伤害前，先看日志前 30 行与开局状态，排除 3 类前置非引擎偏差：

| 检查项 | 核对方法 | 常见坑与影响 |
|---|---|---|
| **1. 队伍站位顺序** | 看日志首次群体回血/掉血 UID 顺序 | 站位颠倒会导致扩散相邻目标完全错位 |
| **2. 角色/光锥档案** | 核对 `data/character_db_export.json` 配装（如 `知更鸟•晴歌_爱如此刻永恒`） | 档案与录屏配装不一致会导致开局面板整体偏移 |
| **3. 开局静态面板对撞** | 提取前 20 行 `ActionDelay`（速度 = `10000 / delay`）、`MaxHP`、`CriticalDamage` | 若全队呈常数偏移（如全队 `+12 速度`、`+30% 暴伤`），说明漏传关卡全局 MazeBuff（查 `ChallengeMazeTierce.json`、`MazeBuff.json`） |

### 阶段二：清理运行时阻断异常（Crash / `NotImplementedError`）
遇到官方 JSON 中未实现的全新 AST 节点，分类分流：
1. **纯表现层节点 → 剪枝白名单**：
   - 典型特征：`WaitAnimEvent`、`LevelAudioSwitch`、`ShowUI`、`GlobalTimeSlow`、`SetComfortZoneWidthOverride`、`SetEntityArtRotation`、`RetargetPerSequence` 等只涉及动画/音效/镜头的节点。
   - 处理方式：通用/角色侧加入 `simulator/vm/loader.py` 的 `PRUNABLE_PRESENTATION_TYPES`，关卡侧加入 `simulator/vm/stage_prunable_types.py`。可用 `python -m simulator.vm.audit_vm_coverage` 审计未覆盖节点与 `IGNORED_*_TASK_STUBS` 存量。
2. **机械语义 Opcode → 原生通用实现**：
   - 典型特征：修改动态变量、添加关卡 Ability、削韧、销毁实体、随机分支等（如 `SetDynamicEntityParam`、`AddStageAbilityByName`、`DamageStance`、`DestroyBattleCharacter`、`RandomConfig`）。
   - 处理方式：按职责归属在 `simulator/vm/ops/`（`predicates.py` / `combat_ops.py` / `modifier_ops.py` / `dynamic_ops.py` / `turn_ops.py` / `stage_ops.py`）、`executor.py` 或 `runtime.py` 原生通用实现，严禁硬编码特判。
3. **高频深坑与陷阱规避**：
   - `DestroyBattleCharacter` 若带 `CharacterUniqueName` 且未提供 `TargetType`，**绝不可默认回退到 `ctx.caster_id`**（否则呼雷的 `RageEnd` 清理节点会把呼雷自身秒杀）。
   - `SummonMonster` 由 `BattleEvent`（如 `BattleEvent_20008`）或 `__LEVEL__` 发起时，`stage_runner.py` 需回退到场上存活 Boss/首个敌人作为召唤池上下文。
   - `OverrideAISkillSequence` / `AISkillSequence` 中的元素可能是 `dict`（如 `2013020 金人勾魂使` 的 `{'MNAHFIGOHML': 201302001}`），由 `stage_ai.py` 通用解析。
   - Wave 0 怪物被动：确认 `stage_director.py` 在 Wave 0 及后续波次都触发了 `*PassiveSkillInitiate` 与 `SkillType == "Passive"` 的 `EntryAbility`（`stage_data_loader.py` 中 `is_passive` 按 `SkillTriggerKey.startswith("Passive")` 判定）。

### 阶段三：优先清零 `[HIT MISMATCH]` 三方受击错配
报告中的 `Enemy hit mismatches` 是敌方行为的现场三方对撞（官方期望 vs 模拟实际 vs 日志实录）。
**只要存在任何 `[HIT MISMATCH]`，不要看后续伤害，先全部修到 0！**

| 报错现象 | 典型根因 | 通用修复文件与逻辑 |
|---|---|---|
| `sim=[] log=[...]`（敌方回合未出招） | 1. 怪物依赖 `OverrideAISkillSequence` 循环出招<br>2. 怪物 AI 依赖自定义 `*_AIFlag`<br>3. 技能通过 `AddModifier("OneMore")` 赋予同回合二动 | 1. `stage_ai.py`：`select_next_actions` 回退读取 `override_ai_skill_sequence`；`_AIFlag` 支持后缀匹配<br>2. `enemy_kit.py`：循环内实时检查 `has_modifier(..., "OneMore")` |
| `sim=[1人] log=[3人]`（扩散变单体） | 技能 `TargetInfo.SubTargetType == "TargetAdjoinEntity"` 未编译进 `is_blast` | `stage_data_loader.py` 编译 `is_blast`，`enemy_kit.py` 直接读取，严禁按 `Skill01`/`Skill02` 硬编码 |
| `sim=[4人] log=[1~3人]`（扩散变全体） | 误将非 `AllEnemy` 技能当全体结算 | `stage_data_loader.py` 编译 `is_aoe = (TargetType == "AllEnemy")`，`enemy_kit.py` 仅对 `is_aoe` 或 `GlobalTargetAlias` 走全体 |
| 模拟器多打 1 动（双倍受击/被动奶） | 1. 怪物无 `OneMorePerTurn` 却误给了二动<br>2. `RemoveModifier("OneMorePerTurn")` 位于 ConfigAI 的 `PredicateTaskList` 分支内未执行 | 1. `enemy_kit.py`：按怪物 Ability 是否声明 `OneMorePerTurn` 决定初始二动<br>2. `enemy_kit.py`：AI `PredicateTaskList` 求值时同步执行 `AddModifier`/`RemoveModifier` |
| 同 AV 多动受击目标串位 | 1. `auto_rng.py` 在同回合二动误推了 `cursor_by_av`<br>2. `known_blasts` 未排除 `primary` 自身 | `auto_rng.py`：按 `TurnBeginEvent` 序号区分同回合多动与新回合；`known_blasts` 过滤 `ent is not primary` |
| 召错随机小怪（如玄爪 vs 蚀月） | `RPG.GameCore.RandomConfig` 默认选第 0 项，与实机随机结果不同 | `metadata.py` 记录 `OnInitializeEnemy` 序列，`auto_rng.py` 提供 `summon_id_provider`，`stage_runner.py` 优先匹配实机召唤 ID |

### 阶段四：按时间轴从最早偏差 AV 逐动归零
**永远只看第 1 个出现 `err >= 0.01%` 的动作！** 后续误差 90% 都是前序 HP、韧性、忆质或击杀时机滚出来的雪崩。

#### 1. 乘区比值数学定位法（严禁盲猜盲试）
常规伤害公式为纯连乘体系：
$$\text{Damage} = \text{Base} \times (1 + \text{DmgBoost}) \times \text{DefMult} \times \text{ResMult} \times \text{VulnMult} \times \text{DamageRedMult} \times \text{BrokenMult} \times \text{CritMult}$$
欢愉伤害（`ByElationDamage` / `ElationDamage`）不吃常规增伤，改吃独立欢愉增伤乘区：
$$\text{ElationDmg} = \text{ElationBase}(Lv) \times \text{Pct} \times (1 + \text{Elation}) \times \text{PunchlineMult}(P) \times (1 + \text{ElationExtra}) \times \text{DefMult} \times \text{ResMult} \times \text{VulnMult} \times \text{DamageRedMult} \times \text{BrokenMult} \times \text{CritMult}$$
其中常规 $\text{PunchlineMult}(P) = 1 + \frac{5P}{P+240}$（需同时核对 `AttackData_EnableElationPointMultiplier`、`AttackData_ElationPointNum` 与 `ElationEchoPoint`）。
计算误差比值 $R = \frac{\text{GT Damage}}{\text{SIM Damage}}$，任何猜想必须能用该乘区公式严格解释：
- **$R \approx 1.1111$ 或 $0.9000$（$-10.000\%$ 或 $+11.111\%$）**：**韧性减伤（0.9 vs 1.0）不一致**（对比敌方破韧状态）。绝不是易伤或自爆！
  - 若发生在 Boss 转阶段后：检查转阶段前是否已破韧（`stage_runner.py` 的 `was_broken` 规则）。
  - 若仅某协同攻击差 `-10%`：检查两只怪当前 HP 高低（是否之前主副倍率选反导致血量顺序互换）。
- **$R \approx 0.8000$ 或 $1.2500$（$-20\%$ 或 $+25\%$）**：**抗性（20% 基础）或特定大额减伤层数**（如银枝护盾单层 20% 减伤漏算）。
- **$R \approx \frac{1 + V + \Delta V}{1 + V}$（几个百分点）**：**易伤乘区**（检查特定 Debuff 或自爆易伤是否未施加）。
- **$R = 1 \pm 0.005 \sim 0.02$（千分之几到百分之二）**：**固定伤害池/攻击力微小差异**：
  - 如知更鸟 Fever 累计奶量池少了一次触发、波次切换时 per-turn 标记未清理（如 `HyperCharge_TurnFlag`）。
  - 长夜月忆灵差 `~4%` 或 `~8%`：忆质层数差 1~2 层（倒查前序受击回能检测上限需 `< 35.0`，不能写死 `< 15.0`）。
  - 小伊卡累计治疗池差值：对比日志 `OnStatChange(CurrentHP)` vs 模拟器 `HealAppliedEvent`。
- **若 Base 乘区不一致**：说明是技能 Hit 数、倍率、攻击力面板或主副目标判定反了，不需要看防御或抗性（如长夜月忆灵 `AoEAttack` 主目标 2 倍倍率需按官方 `AvatarServantSkillConfig.json` 判定）。
- **若出现 `+86%` / `±50%` / `100%` 错位**：残血怪击杀时机差 1 动，导致场上目标数不同或波次切换错位。
- **整段时间轴平移**：开局速度/推拉条/减速机制未生效，或波次重置 AV 缺失。

#### 2. 事不过二执行门禁
1. **纸面算完再改代码**：计算出的理论比值若与实际 $R$ 不符，直接推翻该假说，**严禁修改代码验证无效假说**。
2. **两试不中即停**：同一动作若尝试修改 2 次仍未清零，立即停止自主尝试，向用户汇报当前比值 $R$ 与时间线排查现场。

### 阶段五：收口验收与回归防线

1. **确认五项硬指标全过**：
   - 全场总伤误差 `total_err < 0.0001%`（`err < 1e-6`）；
   - 逐动最大误差 `max_turn_err < 0.0001%`；
   - `turn_matched == turn_total`、`ult_matched == ult_total`；
   - `forced_or_failed == 0`、`sp_granted == 0`、`memoria_granted == 0.0`；
   - `enemy_hit_mismatches == []`。
2. **落地正式对齐测试**：
   在 `simulator/vm/reconcile/golden_cases.py` 登记用例限额与配装，并在 `simulator/vm/test_vm_<stage_id>_alignment.py` 中复用 `get_golden_case` / `assert_golden_alignment`（保证矩阵与单测口径一致，包含 `enemy_hit_mismatches == []` 与误差断言）。
3. **回归验证（仅在整场对账彻底收口后统一执行，调试中间批次严禁运行）**：
   - 改动调度器、`turn_ops.py`、`stage_director.py` 或生命周期边界后，**先用 1 秒跑通调度与阶段栅栏构造单测**：
     ```powershell
     python -m pytest simulator/test_scheduler_mechanics.py -v
     ```
   - 改动底层后优先跑**全量实机日志回归矩阵**（快速并行预检：一条命令跑完全部 11 组关卡 / 23 份 V2 日志，并与 `battle_logs/regression_baseline.json` 逐格比对，定位哪一格退化及首处分叉 AV；受限沙箱环境可显式加 `--serial`，默认并行建池失败时也会自动回退串行；**`pytest -m "slow"` 仍是最终验收权威**）：
     ```powershell
     python scripts/regression_matrix.py
     # 受限环境串行: python scripts/regression_matrix.py --serial
     # 仅跑部分关卡: python scripts/regression_matrix.py --filter 30325 --filter 30510021
     # 仅看差异/失败: python scripts/regression_matrix.py --only-diff
     # 收口后更新基线: python scripts/regression_matrix.py --update-baseline
     ```
     > 基线刷新须在**提交后的干净工作区**执行，否则 `git_commit` 会记录为 `<hash>-dirty`；矩阵与单测的限额/断言口径统一由 `simulator/vm/reconcile/golden_cases.py` 维护。
   - 快速回归核心用例：
     ```powershell
     python -m pytest -v
     ```
   - 涉及 `core.py` / `status.py` / `lifecycle.py` / `enemy_kit.py` / `stage_runner.py` / `modifier_engine.py` / `reconcile/` 等底层改动时跑全量回归（含全部慢速黄金日志对齐、Free-Run 不变量与内核生命周期测试）：
     ```powershell
     python -m pytest -m "slow or not slow" -v
     ```
   - 新增或清理 VM 算子后可运行覆盖率审计：
     ```powershell
     python -m simulator.vm.audit_vm_coverage
     ```
4. **干净提交并推送远端**：确认 `git status` 无遗留临时文件后提交；用户说“落盘”、“收尾”或要求提交进度时，默认在 `git commit` 后直接执行 `git push` 推送当前分支到远端（如 `origin/dev`），除非用户明确要求仅本地提交（方便跨设备无缝接续开发）。

---

## 4. 核心微内核架构与四层强制边界规范

本项目采用**纯数据驱动的官方 `TurnBasedGameData` + `ConfigAbility` 虚拟机（`simulator/vm/`）** 架构：
- **微内核零硬编码**：`core.py`、`scheduler.py`、`status.py`、`damage.py`、`lifecycle.py` 严禁出现具体角色名、怪物模板 ID 或关卡数值。
- **纯 VM 单一事实源（防回退红线）**：
  - **单状态账本**：`simulator/status.py` 直接实时聚合 `ModifierEngine.iter_stat_modifiers()` / `iter_snapshot_buffs()`，严禁再引入 `VMMod::*` 镜像同步壳。
  - **统一动作生命周期帧**：所有技能、插队、欢愉技与敌方行动统一经 `simulator/lifecycle.py` 的 `AbilityLifecycleRunner.run_ability_frame()` 执行，禁止旁路手动拼装钩子。
  - **纯 VM 击破与多动**：弱点击破状态（`MCommon_Element_*`、`FormulaType == "ByBreakDamage"`）与敌方快速再动（`MCommon_FastAction`、`ByCompareSkillUsageLimit`）均由官方配置驱动，严禁新增类似旧 `BreakStatusHelper` / `windwalk` 的混合兼容壳。
  - **官方 `PriorityConfig.json` 单一优先级全序表 (`simulator/priority_table.py`)**：所有 `TurnInsertAbility` / `TurnInsertAction` 与调度器内部插队动作统一收敛到 `INSERT_ABILITY_PRIORITY_TABLE` + `INTERNAL_SCHEDULER_PRIORITY_TABLE` 全序轴，并经 `GlobalModifyInsertAbilityPriority`（`ActionScheduler.set_priority_overrides()`）动态重映射；严禁新增或回退到散落的 `imm_prio` 魔数或零散 `preempt_follow_up` 特判。
- **四层职责绝对隔离**：
  1. **数据驱动敌方套件 (`simulator/vm/enemy_kit.py`)**：仅执行官方 `ConfigAI` 与 `ConfigAbility` 确定的机制（多动、召唤、阶段切换、印记/Debuff、护盾/锁血拦截）。严禁硬编码我方角色名、中文怪名、玩家 UID 或随机点名序列。
  2. **数据驱动关卡导演 (`simulator/vm/stage_director.py` & `wave_modes.py`)**：仅处理通用关卡事实：波次切换（`MoCWaveMode` / `AnomalyWaveMode`）、轮次边界、`BattleEvent` 调度与通用钩子。严禁写入单场随机命中序列。
  3. **纯 V2 通用回放与对账框架 (`simulator/golden/` & `simulator/vm/reconcile/runner.py`)**：全仓统一消费 `schema_version == 2` Veritas JSONL（V1 `schema_version == 1` 兼容分支与旧插件机制已退役），负责动态加载角色、注入暴击先知并驱动全自动对账（`reconcile_log(..., force_data_driven=True, use_existing_plugin=False)`）。严禁写入 `if "<log_id>" in str(log_path)` 单场分支。V2 日志必须携带最新版 Veritas 录制的完整战前面板（`OnSetBattleLineup.team_pre_battle` / `OnBattleBegin.pre_battle_team`），缺失时 `reconcile_log` 直接抛 `ValueError` 而不是静默降级。
  4. **纯 V2 机械随机真值提取 (`simulator/vm/reconcile/auto_rng.py` & `metadata.py`)**：集中从单场 V2 实机日志自动提取随机真值（非暴击账本、敌方点名、召唤 ID 与随机弹射命中）；不再存在手写 `simulator/plugins/log_<tag>.py`。

---

## 5. 官方 VM 算子扩展与关键时序规范

### 5.1 扩展未实现的官方 VM 节点 (`strict=True` 驱动)

`TaskExecutor` 与 `ModifierEngine` 默认运行在 **`strict=True`** 模式下，遇到未知的 `Task` 或 `Predicate` `$type` 会直接抛出 `NotImplementedError`。扩展新能力时按以下 4 步归属：
1. **纯表现节点**：仅涉及镜头/动画/特效/UI/音效的节点，通用/角色侧加入 `simulator/vm/loader.py` 的 `PRUNABLE_PRESENTATION_TYPES`，关卡侧加入 `simulator/vm/stage_prunable_types.py`。
2. **目标解析 (`TargetAlias` / `TargetType`)**：新增锚点或修饰符在 `simulator/vm/target_alias.py` 中按官方语义实现，注意保序去重与存活/不可选中过滤。
3. **属性映射与二次转化隔离**：新增属性在 `simulator/vm/modifier_engine.py` 加入 `PROPERTY_TO_STAT`。二次转化（`*Convert`）务必同步登记 `CONVERT_PROPERTY_PAIR` 并标记 `StatusTag.EXCLUDE_FROM_STAT_TRANSFERS`，防止转化死循环。
4. **算子归属六模块 + 控制流 (`simulator/vm/ops/`)**：
   - `predicates.py`：断言谓词（`By*`）；
   - `combat_ops.py`：伤害、治疗、护盾、削韧与能量；
   - `modifier_ops.py`：Modifier 增删/叠层/属性、`ModifyDamageData`、欢愉点与战技点；
   - `dynamic_ops.py`：动态变量读写、属性查询与表达式计算；
   - `turn_ops.py`：拉推条、插队、召唤与阿哈时刻（`ElationTime`）；
   - `stage_ops.py`：关卡能力、波次与 Boss 阶段切换；
   - `executor.py`：控制流分发与任务模板展开。
   所有数值参数统一经 `self._eval_num(...)` 求值，自动兼容固定值与 `PostfixExpr` 逆波兰表达式。

### 5.2 VM 关键时序约定

- **统一动作帧 (`AbilityLifecycleRunner.run_ability_frame`)**：所有技能/插队/欢愉技/敌方行动按统一前后钩子与事件时序运行，避免不同入口漏派发 `OnBeforeSkillUse` / `OnAfterSkillUse` / `OnActionEnd`。
- **`OnEnterBattle` 全局升序**：`TurnSimulator.__init__` 在实体初始化后调用 `sim.vm_runtime.enter_battle()`，按 `_CallbackList.Priority` 升序（如 `-92 → -80 → 0`）执行，随后刷新实体 `OnAbilityPropertyChange` 区间监听。
- **Modifier 衰减时钟 (`LifeStepMoment`)**：`ModifierPhase1End` 在 `TurnBeginEvent` 扣减；`TurnEnd` 在 `TurnEndEvent` 扣减；`SetModifierValue` 在 `ModifyFunction == "Set"` 将层数置 0 时不自动销毁 Modifier（供 `MCommon_FastAction` 等官方状态使用）。
- **新实体入场光环补发**：通过 `CreateServant` 或波次切换创建新实体时，触发 `modifier_engine.on_entity_created()` / `attach_halos_to_new_entity()`，确保 `IsHaloStatus` 自动覆盖新入场忆灵或敌方。
- **三条不可逾越的调度阶段栅栏（Phase Fences，`simulator/scheduler.py` + `simulator/vm/stage_director.py`）**：
  1. **亡语栅栏**：只要存在待执行亡语动作（`DEATHRATTLE_PRIORITY_KEYS` / `has_pending_deathrattle_or_limbo()`）或处于 `_in_deathrattle_limbo` / `_pending_deathrattle_actions` / `pending_deathrattle_together` / `_deferred_insert_death_killer` 的实体，禁止 `MonsterSummon` / `DuringElationTime_MonsterSummon`（`SUMMON_PRIORITY_KEYS`）抢跑执行，且严禁清屏切波。
  2. **无限波切波栅栏**：`DataDrivenStageDirector.can_advance_cleared_wave()` 切入下一波必须**同时满足**：非控场敌方全灭 + 无亡语/limbo + 无限补怪池真正耗尽（`runner.is_infinite_wave_pool_exhausted()`）+ 无挂起 `MonsterSummon`（`not sched.has_pending_summon()`）+ 处于原子动作帧外部（`_action_frame_depth == 0` 且 `not lc.in_after_attack`），缺一不可；当只读校验 `is_next_wave_ready_for_transition()` 为真时，`_pop_next_intent()` 在 `_reserved_queue` / `_voyage_queue` 前让位（返回 `_BLOCKED`），等待外层动作边界切换到新波次后再释放预约行动。
  3. **单一排空入口**：所有波次推进与场地事件刷新统一在动作边界经 `drain_window()` / `drain_at_boundary()` 外层完成，严禁在 `drain_with_status()` 循环体内重入 `director.after_step()`。
- **1 秒级构造单测防线 (`simulator/test_scheduler_mechanics.py`)**：
  - 每修复或新增一组关键调度/插队/切波/阿哈时刻时序（如亡语 vs 补怪、补怪 vs 我方追击、无限波池未耗尽 vs 已耗尽切波、清屏中止追加回合 `OnInsertAbort`、`EndElationTime` 与补怪相对序），必须同步在 [`simulator/test_scheduler_mechanics.py`](simulator/test_scheduler_mechanics.py) 沉淀最小构造单测，确保改动调度器时 **1 秒内**即可回归验证全部时序红线。

### 5.3 Rust 独立内核对账与排障经验（先对照 Python 黄金实现，再原生落地）

Rust 独立内核（`rust/hsr_kernel/`）已在**严格零钉齐模式**（`scripts/rust_reconcile.py` 永久禁用 `replay_pin_next_player_turn`，任何 AV 漂移 `> 0.015` 直接报错）下达成 **27/27 V2 黄金日志 `< 0.0001%` 归零**。后续扩展新日志或 M2/M3 重构时遵循：
1. **首步并排对撞（禁止凭空盲猜）**：Rust 在某份日志首个分歧 AV 出现动作序、受击数或乘区偏差时，**第一步直接并排运行** `python scripts/diff_log_turn.py <log> --av <av> --av-budget <av+1> --timeline` 与 `python scripts/rust_reconcile.py <case> --av <av> --av-budget <av+1>`，把两边同一 AV 的 `[TURN]/[ACT]/[DELAY]/[DMG]` 逐行比对，30 秒内锁定首处行为分叉。
2. **源码 1-to-1 核对语义，纯 Rust 原生实现**：定位分叉事件后，**直接打开对应 Python 源码**（如 `simulator/vm/ops/modifier_ops.py`、`simulator/core.py`、`simulator/scheduler.py`、`simulator/golden/replay.py`）逐分支比对 Rust（`rust/hsr_kernel/src/simulator.rs`、`executor.rs`、`scheduler.rs`），找出条件/顺序/状态标记的细微差异，随后用纯 Rust 原生逻辑等价修复，严禁引入 Python 运行时回退、行动条强行钉齐或角色/怪物硬编码。
3. **沉淀永久诊断输出**：若 `rust_reconcile.py --av` 看不到导致分叉的中间态（如 `ready_queue` 跳变 `DELAY`、敌方受击 `E_DMG`、回合/大招能量与剩余距离 `en=`/`dist=`），直接将其永久沉淀进 `rust_reconcile.py`（及受 `diag_trace_enabled` 守卫的 Rust 只读诊断记录），禁止写一次性临时脚本。

---

## 6. 全仓工程核心戒律与质量红线

1. **❌ 戒律 1：严禁在核心引擎中硬编码具体角色名、技能名或角色 ID**：`core.py`、`scheduler.py`、`entity.py`、`effects.py`、`status.py` 必须保持纯净微内核。
2. **❌ 戒律 2：严禁绕过 `CombatPort` 或 `VMRuntime` 契约直接篡改私有状态**：严禁静默吞掉未知 `$type` 掩盖实现缺失。
3. **❌ 戒律 3：严禁在属性汇算中使用状态名称/ID 硬编码黑名单**：二次转化隔离一律依赖 `*Convert` 与 `StatusTag`。
4. **❌ 戒律 4：严禁把单场日志 RNG 结果写进通用引擎模块**：通用模块中严禁出现 `battle_2026*` 字符串判断。
5. **❌ 戒律 5：严禁使用任何经验凑数浮点或真值反推逻辑伪造对账通过**：禁止循环自证，所有中间量由内核原生计算后单向核对。
6. **官方源数据只读**：`data/TurnBasedGameData/` 只读，所有差异必须由引擎正确解释官方 JSON/Excel 来解决。
7. **Windows PowerShell 环境兼容**：不使用 `rg`、`head`、`tail`、`&&`，不在双引号内使用转义双引号。
