"""星穹铁道 8 大乘区伤害计算管线 (Damage Pipeline)。

遵循架构师规范：
1. 纯函数计算器：绝无任何副作用，只负责接收请求并输出可解释的伤害账单；
2. 完整 8 大乘区建模：
   - 基础乘区 (Base DMG): 属性基数 x 技能倍率 + 附加伤害
   - 双暴乘区 (Crit): 未暴击=1.0, 暴击=1+暴伤, 期望模式=1+暴击率x暴伤
   - 增伤乘区 (DMG Boost): 1 + 属性增伤 + 全增伤 + 技能类型增伤
   - 防御乘区 (DEF Mult): (攻击者等级*10 + 200) / ((攻击者等级*10 + 200) + 防御值*(1 - 敌方减防 - 攻击者无视防御))
   - 抗性乘区 (RES Mult): 1 - (基础抗性 - 抗性穿透)
   - 易伤乘区 (Vulnerability): 1 + 易伤总和
   - 减伤/韧性乘区 (Broken/Damage Reduction): 韧性未击破固定 0.9 (自带10%减伤)，击破后为 1.0
3. 返回不可变 `DamageBreakdown` 结构体，供审计与日志输出。
"""
import math
from dataclasses import dataclass
from typing import Optional, Any
from .actions import DamageType
from .status import StatType, StatusTag


@dataclass(frozen=True)
class DamageBreakdown:
    attacker_name: str
    target_name: str
    # 乘区明细
    base_dmg: float
    crit_mult: float
    is_crit: bool
    dmg_boost_mult: float
    def_mult: float
    res_mult: float
    vuln_mult: float
    reduction_mult: float
    # 最终结算伤害
    final_damage: float
    # 诊断与微观明细 (可选扩展字段，保持 100% 向后兼容)
    barrier_mult: float = 1.0
    fatigue_mult: float = 1.0
    scaling_stat: str = "atk"
    base_stat: float = 0.0
    skill_multiplier: float = 1.0
    flat_damage: float = 0.0
    dmg_boost: float = 0.0
    def_shred: float = 0.0
    target_def_shred: float = 0.0
    attacker_def_ignore: float = 0.0
    eff_res: float = 0.0
    res_pen: float = 0.0
    vuln: float = 0.0
    is_elation_dmg: bool = False
    elation_val: float = 0.0
    elation_extra_val: float = 0.0
    elation_point_num: float = 0.0
    punchline_mult: float = 1.0

    def format_details(self) -> str:
        """生成清晰可读的乘区算式账单。"""
        crit_tag = "【暴击!】" if self.is_crit else "【未暴击】"
        return (
            f"{self.attacker_name} -> {self.target_name} 伤害拆解:\n"
            f"  [基础区] {self.base_dmg:,.1f} × "
            f"[双暴区] {self.crit_mult:.2f}{crit_tag} × "
            f"[增伤区] {self.dmg_boost_mult:.2f} × "
            f"[防御区] {self.def_mult:.3f} × "
            f"[抗性区] {self.res_mult:.2f} × "
            f"[易伤区] {self.vuln_mult:.2f} × "
            f"[韧性减伤] {self.reduction_mult:.2f}\n"
            f"  => 💥 最终实际伤害: {int(round(self.final_damage)):,} 点"
        )


@dataclass
class DamageRequest:
    attacker: Any
    target: Any
    skill_multiplier: float             # 技能倍率 (如 1.6 代表 160%)
    flat_damage: float = 0.0            # 附加基础伤害
    attacker_level: int = 80
    target_level: int = 90
    target_base_res: float = 0.20       # 敌方初始抗性 (通常非弱点 20%)
    target_is_broken: bool = False      # 敌方是否处于弱点击破状态 (未击破自带 10% 减伤)
    force_crit: Optional[bool] = None   # None: 随机/期望; True: 必暴; False: 不暴
    fixed_crit_dmg: Optional[float] = None # 若指定固定暴击伤害 (如知更鸟协奏附加伤害 150%)，覆盖面板暴伤
    extra_dmg_boost: float = 0.0        # 技能或星魂专有额外增伤 (如缇宝 E6 追加攻击 +729%)
    extra_def_ignore: float = 0.0       # 单次命中临时减防/无视防御 (ModifyDamageData.Defender_DefenceAddedRatio)
    extra_res_pen: float = 0.0          # 单次命中临时抗性穿透
    extra_vuln: float = 0.0             # 单次命中临时易伤
    extra_crit_dmg: float = 0.0         # 单次命中临时暴击伤害
    scaling_stat: str = "atk"           # "atk" | "hp" | "summoner_hp" | "def"
    is_true_damage: bool = False        # 真实伤害: 仅取基础区数值, 跳过双暴/增伤/防御/抗性/易伤/减伤全部乘区
    damage_type: Any = None             # DamageType 枚举 (供屏障转化等按类别结算的规则读取)
    vm_hit_hooks_applied: bool = False  # VM TaskExecutor 已执行 OnBeforeHitAll 时为 True，避免外部计算二次叠乘
    is_elation_dmg: bool = False        # 欢愉伤害 (ByElationDamage / ElationDamage): 使用等级基准 + 欢愉度 * 笑点 * 增笑
    elation_level_base: float = 0.0     # ElationBasicLevelDamage[level]
    elation_point_num: float = 0.0      # 计入本段伤害的笑点数 P
    extra_elation: float = 0.0          # Attacker_ElationDamageAddedRatio
    extra_elation_extra: float = 0.0    # Attacker_ElationDamageExtraAddedRatio (增笑)
    ignore_dmg_boost: bool = False      # 击破持续伤害/纠缠跳过攻击者增伤区 (ByBreakDamage / ByPureDamage)
    property_source: Optional[Any] = None  # OverrideDamagePropertySource: 决定攻击端面板/双暴/穿透/欢愉度等属性来源
    element: str = ""                   # 本次攻击伤害元素属性（用于隔离非本属性异色持续伤害的球/行迹属伤加成）
    extra_crit_rate: float = 0.0        # 单次命中临时暴击率修正 (Attacker_CriticalChance)
    fixed_crit_rate: Optional[float] = None  # 单次命中固定暴击率覆写 (Attacker_FixedCriticalChance / AttackData_ForceCritical)


class DamageCalculator:
    """无副作用的纯函数伤害计算器。"""

    @staticmethod
    def calculate(req: DamageRequest) -> DamageBreakdown:
        stat_src = req.property_source or req.attacker
        atk_stat = stat_src.base_atk
        base_dmg_boost = float(getattr(stat_src, "base_dmg_boost", 0.0) or 0.0)
        elem_dmg_boost = float(getattr(stat_src, "base_elem_dmg_boost", 0.0) or 0.0)
        if elem_dmg_boost != 0.0:
            _elem_alias = {"thunder": "lightning", "electric": "lightning"}
            req_elem = str(getattr(req, "element", "") or "").strip().lower()
            src_elem = str(getattr(stat_src, "element", "") or "").strip().lower()
            req_norm = _elem_alias.get(req_elem, req_elem)
            src_norm = _elem_alias.get(src_elem, src_elem)
            if not req_norm or not src_norm or req_norm == src_norm:
                base_dmg_boost += elem_dmg_boost
        sim_ctx = getattr(req.attacker, "simulator", None) or getattr(stat_src, "simulator", None)
        if sim_ctx:
            mgr = sim_ctx.status_mgr
            white_atk = getattr(stat_src, "base_white_atk", 0.0) or stat_src.base_atk
            atk_stat = mgr.calculate_stat(stat_src.name, stat_src.base_atk, StatType.ATK_BASE, white_base=white_atk)
            dmg_boost = mgr.calculate_stat(stat_src.name, base_dmg_boost, StatType.DMG_BOOST) + getattr(req, "extra_dmg_boost", 0.0)
            res_pen = mgr.calculate_stat(stat_src.name, 0.0, StatType.RES_PEN) + getattr(req, "extra_res_pen", 0.0)
            # 防御乘区同时汇总：目标身上的减防 Debuff + 攻击者身上的无视防御 Buff (如专武冥花、缇宝E4、花火E2)
            if getattr(req.target, "is_enemy", False):
                target_def_shred = mgr.calculate_stat(req.target.name, 0.0, StatType.DEF_SHRED)
            else:
                target_def_shred = mgr.calculate_stat(req.target.name, 0.0, StatType.DEF_SHRED, category="debuff")
            attacker_def_ignore = mgr.calculate_stat(stat_src.name, 0.0, StatType.DEF_SHRED, category="buff") + getattr(req, "extra_def_ignore", 0.0)
            def_shred = target_def_shred + attacker_def_ignore
            vuln = mgr.calculate_stat(req.target.name, 0.0, StatType.VULNERABILITY) + getattr(req, "extra_vuln", 0.0)
        else:
            dmg_boost = base_dmg_boost + getattr(req, "extra_dmg_boost", 0.0)
            res_pen = getattr(req, "extra_res_pen", 0.0)
            def_shred = getattr(req, "extra_def_ignore", 0.0)
            target_def_shred = 0.0
            attacker_def_ignore = def_shred
            vuln = getattr(req, "extra_vuln", 0.0)

        is_elation_dmg = bool(getattr(req, "is_elation_dmg", False))
        # 1. 基础伤害区 (支持攻/生命/防多维度属性缩放与欢愉等级基准)
        scaling = getattr(req, "scaling_stat", "atk")
        if is_elation_dmg:
            base_stat = float(getattr(req, "elation_level_base", 0.0) or 0.0)
        elif scaling == "hp":
            if sim_ctx and hasattr(sim_ctx, "port"):
                base_stat = float(sim_ctx.port.max_hp(stat_src.name) or getattr(stat_src, "max_hp", 0.0))
            else:
                base_stat = getattr(stat_src, "max_hp", 0.0)
        elif scaling == "summoner_hp":
            master_nm = getattr(stat_src, "master_name", None)
            if master_nm and sim_ctx and hasattr(sim_ctx, "port"):
                base_stat = float(sim_ctx.port.max_hp(master_nm) or 0.0)
            elif sim_ctx and hasattr(sim_ctx, "port"):
                base_stat = float(sim_ctx.port.max_hp(stat_src.name) or getattr(stat_src, "max_hp", 0.0))
            else:
                base_stat = getattr(stat_src, "max_hp", 0.0)
        elif scaling == "def":
            def_val = getattr(stat_src, "base_def", 0.0)
            if sim_ctx:
                white_def = getattr(stat_src, "base_white_def", 0.0) or def_val
                def_val = sim_ctx.status_mgr.calculate_stat(stat_src.name, def_val, StatType.DEF_PERCENT, white_base=white_def)
            base_stat = def_val
        else:
            base_stat = atk_stat

        base_dmg = base_stat * req.skill_multiplier + req.flat_damage

        # 真实伤害: 无视防御与抗性, 不可暴击, 不吃增伤/易伤/韧性减伤, 基础区数值即最终伤害
        if getattr(req, "is_true_damage", False):
            return DamageBreakdown(
                attacker_name=req.attacker.name,
                target_name=req.target.name,
                base_dmg=base_dmg,
                crit_mult=1.0,
                is_crit=False,
                dmg_boost_mult=1.0,
                def_mult=1.0,
                res_mult=1.0,
                vuln_mult=1.0,
                reduction_mult=1.0,
                final_damage=base_dmg,
                barrier_mult=1.0,
                scaling_stat=scaling,
                base_stat=base_stat,
                skill_multiplier=req.skill_multiplier,
                flat_damage=req.flat_damage,
            )

        # 2. 双暴区
        base_cr = req.fixed_crit_rate if req.fixed_crit_rate is not None else getattr(stat_src, "crit_rate", 0.05)
        crit_rate = float(base_cr) + float(getattr(req, "extra_crit_rate", 0.0))
        crit_dmg = (req.fixed_crit_dmg if req.fixed_crit_dmg is not None else getattr(stat_src, "crit_dmg", 0.50)) + getattr(req, "extra_crit_dmg", 0.0)
        crit_mode = str(getattr(sim_ctx, "crit_mode", "sample") or "sample") if sim_ctx is not None else "sample"

        if req.force_crit is not None:
            is_crit = req.force_crit
            crit_mult = (1.0 + crit_dmg) if is_crit else 1.0
        elif getattr(stat_src, "is_enemy", False):
            # 敌方怪物攻击默认不可暴击 (星铁全系列普通怪物/首领均无暴击能力)
            is_crit = False
            crit_mult = 1.0
        elif callable(getattr(sim_ctx, "crit_oracle", None)) and not req.is_true_damage:
            oracle = getattr(sim_ctx, "crit_oracle")
            is_crit = bool(oracle(req))
            crit_mult = (1.0 + crit_dmg) if is_crit else 1.0
        elif crit_mode == "expected":
            eff_cr = max(0.0, min(1.0, crit_rate))
            crit_mult = 1.0 + eff_cr * float(crit_dmg)
            is_crit = eff_cr >= 0.5
        elif crit_mode == "always":
            is_crit = True
            crit_mult = 1.0 + crit_dmg
        elif crit_mode == "never":
            is_crit = False
            crit_mult = 1.0
        else:
            # 默认按暴击率判定 (优先使用独立挂载的 sim.rng；大于等于 100% 必暴)
            rng = getattr(sim_ctx, "rng", None) if sim_ctx is not None else None
            if rng is not None:
                rand_val = rng.random()
            else:
                import random
                rand_val = random.random()
            is_crit = (rand_val < crit_rate) or (crit_rate >= 1.0)
            crit_mult = (1.0 + crit_dmg) if is_crit else 1.0

        # 3. 增伤区 (ByBreakDamage 不吃增伤; 欢愉伤害不吃常规属性/全伤增伤, 改吃 (1+欢愉度)*(1+5P/(P+240))*(1+增笑))
        elation_val_bd = 0.0
        elation_extra_val_bd = 0.0
        elation_pt_bd = 0.0
        punchline_mult_bd = 1.0
        if getattr(req, "ignore_dmg_boost", False):
            dmg_boost = 0.0
            dmg_boost_mult = 1.0
        elif is_elation_dmg:
            base_elation = float(getattr(stat_src, "base_elation", 0.0) or 0.0)
            if sim_ctx:
                mgr_el = sim_ctx.status_mgr
                elation_val = mgr_el.calculate_stat(stat_src.name, base_elation, StatType.ELATION) + float(
                    getattr(req, "extra_elation", 0.0) or 0.0
                )
                elation_extra_val = mgr_el.calculate_stat(stat_src.name, 0.0, StatType.ELATION_EXTRA) + float(
                    getattr(req, "extra_elation_extra", 0.0) or 0.0
                )
            else:
                elation_val = base_elation + float(getattr(req, "extra_elation", 0.0) or 0.0)
                elation_extra_val = float(getattr(req, "extra_elation_extra", 0.0) or 0.0)
            p = max(0.0, float(math.floor(float(getattr(req, "elation_point_num", 0.0) or 0.0) + 1e-9)))
            punchline_mult = 1.0 + (5.0 * p) / (p + 240.0)
            dmg_boost_mult = (1.0 + elation_val) * punchline_mult * (1.0 + elation_extra_val)
            dmg_boost = dmg_boost_mult - 1.0
            elation_val_bd = elation_val
            elation_extra_val_bd = elation_extra_val
            elation_pt_bd = p
            punchline_mult_bd = punchline_mult
        else:
            dmg_boost_mult = 1.0 + dmg_boost

        # 4. 防御区
        # 目标防御力:
        # - 若目标为我方角色 (is_enemy=False 且具备 defense/base_def 属性), 承伤严格基于角色实际防御力属性;
        # - 若目标为敌方怪物, 按星铁底层公式基准防御: Lv * 10 + 200
        is_target_enemy = getattr(req.target, "is_enemy", False)
        attacker_lvl = getattr(stat_src, "level", None) or req.attacker_level
        target_lvl = getattr(req.target, "level", None) or req.target_level

        if not is_target_enemy and hasattr(req.target, "defense"):
            target_def_base = req.target.defense
        elif not is_target_enemy and hasattr(req.target, "base_def"):
            target_def_base = req.target.base_def
            _sim_def = getattr(req.target, "simulator", None) or getattr(req.attacker, "simulator", None)
            _sm_def = getattr(_sim_def, "status_mgr", None) if _sim_def is not None else None
            if _sm_def is not None:
                target_def_base = _sm_def.calculate_stat(req.target.name, target_def_base, StatType.DEF_PERCENT)
        else:
            target_def_base = target_lvl * 10 + 200

        effective_def = target_def_base * max(0.0, (1.0 - min(1.0, def_shred)))
        attacker_factor = attacker_lvl * 10 + 200
        def_mult = attacker_factor / (attacker_factor + effective_def)

        # 5. 抗性区
        # 我方角色基础全属性抗性默认为 0.0 (除非指定 damage_res); 敌方非弱点抗性默认为 req.target_base_res (通常 0.20)
        if not is_target_enemy and req.target_base_res == 0.20:
            target_base_res = 0.0
            if hasattr(req.target, "damage_res") and isinstance(req.target.damage_res, dict):
                target_base_res = req.target.damage_res.get(getattr(req, "element", ""), 0.0)
        else:
            target_base_res = req.target_base_res
        eff_res = target_base_res - res_pen
        res_mult = max(0.0, min(2.0, 1.0 - eff_res))

        # 6. 易伤区（实机易伤乘区上限为 3.5x，即 +250%）
        vuln_mult = max(0.0, min(3.5, 1.0 + vuln))

        # 7. 韧性减伤区 (敌方未破韧按目标实体的 toughness_dmg_reduction 减免，标准规则为 0.10 对应 0.90x 承伤;
        # 破韧固定 1.0x; 我方角色无韧性减免条固定 1.0x; 特殊关卡首领若形态配置为 0.0 则承伤 1.00x)
        _sim_red = getattr(req.target, "simulator", None) or getattr(req.attacker, "simulator", None)
        _vm_red = getattr(_sim_red, "vm_runtime", None) if _sim_red is not None else None
        _in_deathrattle_bypass = bool(
            getattr(req.target, "_in_deathrattle_limbo", False)
            and getattr(req.target, "_deathrattle_stripped", False)
            and not getattr(_vm_red, "_in_after_attack", False)
        )
        if not is_target_enemy or req.target_is_broken or _in_deathrattle_bypass:
            reduction_mult = 1.0
        else:
            tough_red = getattr(req.target, "toughness_dmg_reduction", 0.10)
            reduction_mult = max(0.0, 1.0 - float(tough_red))

        # 屏障转化与关卡独立减伤乘区: 目标屏障护体时, 附加伤害按 25% 结算;
        # 目标携带关卡独立减伤/易损属性 (damage_reduction) 时统一在此乘区结算,
        # 彻底消除角色 Kit 插件对特定 Boss 屏障状态的耦合感知。
        barrier_mult = 1.0
        if getattr(req.target, "barrier_guarded", False):
            if getattr(req, "damage_type", None) == DamageType.ADDITIONAL:
                barrier_mult = 0.25
        if barrier_mult == 1.0:
            target_dmg_red = float(getattr(req.target, "damage_reduction", 0.0) or 0.0)
            barrier_mult = max(0.0, 1.0 - target_dmg_red)

        fatigue = 0.0
        if not is_elation_dmg and hasattr(req.attacker, "simulator") and req.attacker.simulator:
            fatigue = req.attacker.simulator.status_mgr.calculate_stat(req.attacker.name, 0.0, StatType.FATIGUE)
        raw_min_fatigue = getattr(req.attacker, "min_fatigue_ratio", None)
        min_fatigue = 0.2 if raw_min_fatigue is None else float(raw_min_fatigue)
        fatigue_mult = max(min_fatigue, 1.0 - max(0.0, fatigue)) if fatigue > 0.0 else 1.0

        # 最终汇总
        final_dmg = (
            base_dmg
            * crit_mult
            * dmg_boost_mult
            * def_mult
            * res_mult
            * vuln_mult
            * reduction_mult
            * barrier_mult
            * fatigue_mult
        )

        return DamageBreakdown(
            attacker_name=req.attacker.name,
            target_name=req.target.name,
            base_dmg=base_dmg,
            crit_mult=crit_mult,
            is_crit=is_crit,
            dmg_boost_mult=dmg_boost_mult,
            def_mult=def_mult,
            res_mult=res_mult,
            vuln_mult=vuln_mult,
            reduction_mult=reduction_mult,
            final_damage=final_dmg,
            barrier_mult=barrier_mult,
            fatigue_mult=fatigue_mult,
            scaling_stat=scaling,
            base_stat=base_stat,
            skill_multiplier=req.skill_multiplier,
            flat_damage=req.flat_damage,
            dmg_boost=dmg_boost,
            def_shred=def_shred,
            target_def_shred=target_def_shred,
            attacker_def_ignore=attacker_def_ignore,
            eff_res=eff_res,
            res_pen=res_pen,
            vuln=vuln,
            is_elation_dmg=is_elation_dmg,
            elation_val=elation_val_bd,
            elation_extra_val=elation_extra_val_bd,
            elation_point_num=elation_pt_bd,
            punchline_mult=punchline_mult_bd,
        )
