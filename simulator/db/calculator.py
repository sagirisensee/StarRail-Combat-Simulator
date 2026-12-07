"""角色属性精确还原与计算引擎 (Stat Calculator)。

实现：
1. 基础白值叠加 (角色 80 级白值 + 光锥 80 级白值)；
2. 遗器主副词条档位解析与累加；
3. 套装 2 件套与 4 件套常驻效果激活；
4. 属性节点与被动光环常驻汇总；
5. 输出全套 CharacterPanel 与可溯源的 StatBreakdown。
"""
from typing import Dict, List, Optional, Tuple, Any
from .models import (
    StatBreakdown, StatSource, CharacterPanel, EquippedRelic, EquippedLightCone, 
    Element, Path
)
from .tables import (
    AVATAR_STATS, DEFAULT_5STAR_STATS, DEFAULT_4STAR_STATS,
    LIGHTCONE_STATS, DEFAULT_5STAR_LC, DEFAULT_4STAR_LC,
    RELIC_MAIN_VALUES, RELIC_SUB_RULES, RELIC_SETS,
    get_avatar_base_stats, get_lightcone_stats,
    get_relic_main_value, get_relic_sub_rule,
    infer_min_promotion,
)


def compute_panel_core(
    *,
    base_hp: float,
    base_atk: float,
    base_def: float,
    base_spd: float,
    traces: Dict[str, float],
    lc_passive: Dict[str, float],
    relic_pct: Dict[str, float],
    relic_flat: Dict[str, float],
    set_bonuses: Dict[str, float],
    element: str,
) -> Tuple[Dict[str, StatBreakdown], Dict[str, float]]:
    """统一面板公式核心（两套计算器共享的唯一事实源）。

    三分解口径（与官方 panel_stats 的 Base*/AddedRatio/Delta 一一对应）：
        final = base_white * (1 + pct) + flat
        pct  = traces + lc_passive + relic_pct + set_bonuses（同一 _PROP_META 键词汇表）
        flat = traces flat + relic_flat（行迹 flat 节点当前仅 spd 存在）
    速度口径：SpeedAddedRatio 仅作用于基础速度；flat 速度 = 行迹 + 遗器。
    基础盘：crit_rate 0.05 / crit_dmg 0.50 / err 1.0，其余为 0。

    返回 (primary_bds, sec_stats)：
        primary_bds: hp / atk / def / spd 的完整 StatBreakdown；
        sec_stats: crit_rate / crit_dmg / break_effect / err / ehr / res /
                   dmg_boost / elem_dmg_boost / elation / outgoing_healing。
    """
    # 第一阶段 (Pass 1): 先汇总全部基础白值增量 (base_hp / base_atk / base_def / base_spd)
    def _base_delta(key: str) -> float:
        return (
            float(traces.get(key, 0.0))
            + float(lc_passive.get(key, 0.0))
            + float(relic_pct.get(key, 0.0))
            + float(relic_flat.get(key, 0.0))
            + float(set_bonuses.get(key, 0.0))
        )

    eff_base_hp = float(base_hp) + _base_delta("base_hp")
    eff_base_atk = float(base_atk) + _base_delta("base_atk")
    eff_base_def = float(base_def) + _base_delta("base_def")
    eff_base_spd = float(base_spd) + _base_delta("base_spd")

    # 第二阶段 (Pass 2): 再以第一阶段白值为基数汇总百分比与固定值加成
    def _pct(key: str) -> float:
        return (
            float(traces.get(key, 0.0))
            + float(lc_passive.get(key, 0.0))
            + float(relic_pct.get(key, 0.0))
            + float(set_bonuses.get(key, 0.0))
        )

    def _flat(key: str) -> float:
        return (
            float(traces.get(key, 0.0))
            + float(lc_passive.get(key, 0.0))
            + float(relic_flat.get(key, 0.0))
            + float(set_bonuses.get(key, 0.0))
        )

    def _primary(white: float, pct_key: str, flat_key: str) -> StatBreakdown:
        pct = _pct(pct_key)
        flat = _flat(flat_key)
        return StatBreakdown(
            base_white=white,
            flat_bonus=flat,
            percent_bonus=pct,
            final_value=white * (1.0 + pct) + flat,
        )

    primary = {
        "hp": _primary(eff_base_hp, "hp_pct", "flat_hp"),
        "atk": _primary(eff_base_atk, "atk_pct", "flat_atk"),
        "def": _primary(eff_base_def, "def_pct", "flat_def"),
        "spd": _primary(eff_base_spd, "spd_pct", "spd"),
    }

    elem_norm = {"thunder": "lightning"}.get(str(element).lower(), str(element).lower())
    elem_key = f"{elem_norm}_dmg"
    sec = {
        "crit_rate": _pct("crit_rate") + 0.05,
        "crit_dmg": _pct("crit_dmg") + 0.50,
        "break_effect": _pct("break_effect"),
        "err": _pct("err") + 1.0,
        "ehr": _pct("ehr"),
        "res": _pct("res"),
        "dmg_boost": _pct("dmg_boost") + _pct(elem_key),
        "elem_dmg_boost": _pct(elem_key),
        "elation": _pct("elation_dmg"),
        "outgoing_healing": _pct("outgoing_healing"),
    }
    return primary, sec


_STAT_KEY_TO_BUCKET = {
    "base_hp": ("hp", False),
    "hp_pct": ("hp", True),
    "flat_hp": ("hp", False),
    "base_atk": ("atk", False),
    "atk_pct": ("atk", True),
    "flat_atk": ("atk", False),
    "base_def": ("def", False),
    "def_pct": ("def", True),
    "flat_def": ("def", False),
    "base_spd": ("spd", False),
    "spd_pct": ("spd", True),
    "spd": ("spd", False),
    "crit_rate": ("crit_rate", True),
    "crit_dmg": ("crit_dmg", True),
    "break_effect": ("break_effect", True),
    "err": ("err", True),
    "ehr": ("ehr", True),
    "res": ("res", True),
    "dmg_boost": ("dmg_boost", True),
    "elation_dmg": ("elation", True),
    "outgoing_healing": ("healing", True),
}


def _stat_bucket(stat_key: str, element: str) -> Tuple[str, bool]:
    if stat_key in _STAT_KEY_TO_BUCKET:
        return _STAT_KEY_TO_BUCKET[stat_key]
    elem_norm = {"thunder": "lightning"}.get(str(element).lower(), str(element).lower())
    if stat_key == f"{elem_norm}_dmg" or stat_key.endswith("_dmg"):
        return ("dmg_boost", True)
    return (stat_key, True)


class StatCalculator:
    """纯函数面板计算引擎（支持两阶段白值聚合、逐项来源溯源与局外/局内视图分离）。"""

    SLOT_NAMES = {
        1: "头部 (Head)",
        2: "手部 (Hands)",
        3: "躯干 (Body)",
        4: "脚部 (Feet)",
        5: "位面球 (Planar Sphere)",
        6: "连结绳 (Link Rope)",
    }

    @classmethod
    def calculate(
        cls,
        avatar_raw: Dict[str, Any],
        lc_raw: Optional[Dict[str, Any]],
        relics_raw: List[Dict[str, Any]],
        *,
        view: str = "battle",
        conditional_lc_passive: Optional[Dict[str, float]] = None,
        conditional_set_bonuses: Optional[Dict[str, float]] = None,
    ) -> Tuple[CharacterPanel, Optional[EquippedLightCone], List[EquippedRelic]]:
        """计算角色与装备面板。

        注意：``view="battle"`` 配合 ``conditional_lc_passive`` / ``conditional_set_bonuses``
        仅用于离线静态展示与面板溯源对比，切勿将已叠入局内条件增益的结果再喂给 VM 战斗实体
        （否则官方 VM 的 ``OnEnterBattle`` 会重复叠加导致双倍生效）。
        """
        if view not in ("card", "battle"):
            raise ValueError(f"非法面板视图口径: {view!r}，仅支持 'card' 或 'battle'")
        avatar_id = int(avatar_raw.get("avatar_id", 0))
        avatar_level = int(avatar_raw.get("level", 80))
        avatar_promo_raw = avatar_raw.get("promotion")
        avatar_promo = int(avatar_promo_raw) if avatar_promo_raw is not None else None

        # 1. 按官方 AvatarPromotionConfig + AvatarSkillTreeConfig 获取任意等级精确白值与小行迹
        c_stats = get_avatar_base_stats(avatar_id, level=avatar_level, promotion=avatar_promo)
        if not c_stats:
            c_stats = DEFAULT_5STAR_STATS if avatar_id >= 1000 else DEFAULT_4STAR_STATS

        char_hp = float(c_stats["base_hp"])
        char_atk = float(c_stats["base_atk"])
        char_def = float(c_stats["base_def"])
        char_spd = float(c_stats["base_spd"])
        char_elem = str(c_stats.get("element", "Physical"))
        trace_bonuses = dict(c_stats.get("traces", {}))

        sources: Dict[str, List[StatSource]] = {}

        def _add_source(
            stat_key: str,
            val: float,
            *,
            source: str,
            category: str,
            is_pct: Optional[bool] = None,
            in_battle_only: bool = False,
        ) -> None:
            if abs(float(val)) <= 1e-12:
                return
            bucket, default_pct = _stat_bucket(stat_key, char_elem)
            sources.setdefault(bucket, []).append(
                StatSource(
                    source=source,
                    category=category,
                    stat_key=stat_key,
                    value=float(val),
                    is_pct=default_pct if is_pct is None else bool(is_pct),
                    in_battle_only=in_battle_only,
                )
            )

        _add_source("base_hp", char_hp, source="角色白值", category="base", is_pct=False)
        _add_source("base_atk", char_atk, source="角色白值", category="base", is_pct=False)
        _add_source("base_def", char_def, source="角色白值", category="base", is_pct=False)
        _add_source("base_spd", char_spd, source="角色白值", category="base", is_pct=False)
        _add_source("crit_rate", 0.05, source="基础属性", category="base", is_pct=True)
        _add_source("crit_dmg", 0.50, source="基础属性", category="base", is_pct=True)
        _add_source("err", 1.0, source="基础属性", category="base", is_pct=True)
        for tk, tv in trace_bonuses.items():
            _add_source(tk, float(tv), source="行迹属性节点", category="trace")

        # 2. 解析光锥白值与常驻被动
        equipped_lc: Optional[EquippedLightCone] = None
        lc_hp, lc_atk, lc_def = 0.0, 0.0, 0.0
        lc_passive_stats: Dict[str, float] = {}

        if lc_raw:
            item_id = int(lc_raw.get("item_id", 0))
            lc_level = int(lc_raw.get("level", 80))
            lc_promo_raw = lc_raw.get("promotion")
            lc_promo = int(lc_promo_raw) if lc_promo_raw is not None else None
            lc_rank = int(lc_raw.get("rank", 1))
            lc_cfg = get_lightcone_stats(item_id, level=lc_level, promotion=lc_promo, rank=lc_rank)
            if not lc_cfg:
                lc_cfg = DEFAULT_5STAR_LC if item_id >= 23000 else DEFAULT_4STAR_LC

            lc_hp = float(lc_cfg["base_hp"])
            lc_atk = float(lc_cfg["base_atk"])
            lc_def = float(lc_cfg["base_def"])
            lc_path = lc_cfg.get("path")
            char_path = c_stats.get("path")
            lc_path_matched = not (lc_path and char_path and lc_path != char_path)
            static_lc_passive = dict(lc_cfg.get("passive_stats", {})) if lc_path_matched else {}
            lc_passive_stats = dict(static_lc_passive)

            resolved_lc_promo = int(
                lc_cfg.get("promotion", lc_promo if lc_promo is not None else infer_min_promotion(lc_level))
            )
            lc_name = lc_cfg["name"]
            _add_source("base_hp", lc_hp, source=f"光锥白值:{lc_name}", category="base", is_pct=False)
            _add_source("base_atk", lc_atk, source=f"光锥白值:{lc_name}", category="base", is_pct=False)
            _add_source("base_def", lc_def, source=f"光锥白值:{lc_name}", category="base", is_pct=False)
            for lk, lv in static_lc_passive.items():
                _add_source(lk, float(lv), source=f"光锥常驻:{lc_name}", category="light_cone")
            if view == "battle" and lc_path_matched and conditional_lc_passive:
                for ck, cv in conditional_lc_passive.items():
                    lc_passive_stats[ck] = lc_passive_stats.get(ck, 0.0) + float(cv)
                    _add_source(
                        ck,
                        float(cv),
                        source=f"光锥局内条件:{lc_name}",
                        category="conditional",
                        in_battle_only=True,
                    )
            equipped_lc = EquippedLightCone(
                internal_uid=lc_raw.get("internal_uid", 0),
                item_id=item_id,
                name=lc_name,
                level=lc_level,
                promotion=resolved_lc_promo,
                superimposition=lc_rank,
                base_hp=lc_hp,
                base_atk=lc_atk,
                base_def=lc_def,
                passive_stats=dict(static_lc_passive),
            )

        # 基础白值汇总
        base_white_hp = char_hp + lc_hp
        base_white_atk = char_atk + lc_atk
        base_white_def = char_def + lc_def
        base_white_spd = char_spd  # 光锥不提供基础速度

        # 3. 统计遗器词条与套装
        equipped_relics: List[EquippedRelic] = []
        set_counts: Dict[int, int] = {}
        relic_flat_bonuses: Dict[str, float] = {}
        relic_pct_bonuses: Dict[str, float] = {}

        for r_raw in relics_raw:
            r_id = str(r_raw.get("relic_id", 0))
            slot = int(r_id[-1]) if r_id and r_id[-1].isdigit() and int(r_id[-1]) in range(1, 7) else 1
            rarity = int(r_id[0]) - 1 if len(r_id) >= 6 and r_id[0].isdigit() and int(r_id[0]) in range(3, 7) else 5
            set_id = int(r_raw.get("relic_set_id", 0))
            level = int(r_raw.get("level", 15))
            main_affix_id = int(r_raw.get("main_affix_id", 1))
            
            set_counts[set_id] = set_counts.get(set_id, 0) + 1
            set_name = r_raw.get("set_name") or RELIC_SETS.get(set_id, {}).get("name", f"套装{set_id}")

            # 按官方 RelicMainAffixConfig 精确计算当前星级与强化等级的主词条
            main_info = get_relic_main_value(slot, main_affix_id, level=level, rarity=rarity)
            m_key = main_info["key"]
            m_val = float(main_info["val"])
            m_pct = bool(main_info["is_pct"])

            slot_label = cls.SLOT_NAMES.get(slot, f"部件{slot}")
            if m_pct:
                relic_pct_bonuses[m_key] = relic_pct_bonuses.get(m_key, 0.0) + m_val
            else:
                relic_flat_bonuses[m_key] = relic_flat_bonuses.get(m_key, 0.0) + m_val
            _add_source(m_key, m_val, source=f"遗器主词条({slot_label})", category="relic_main", is_pct=m_pct)

            # 按官方 RelicSubAffixConfig 精确计算副词条档位值
            parsed_subs: List[Dict[str, Any]] = []
            for sub in r_raw.get("sub_affixes", []):
                sid = int(sub.get("sub_affix_id", 0))
                cnt = int(sub.get("count", 1))
                stp = int(sub.get("step", 0))

                sub_rule = get_relic_sub_rule(sid, rarity=rarity)
                if sub_rule:
                    s_key = sub_rule["key"]
                    s_val = cnt * sub_rule["base"] + stp * sub_rule["step_val"]
                    s_pct = sub_rule["is_pct"]

                    if s_pct:
                        relic_pct_bonuses[s_key] = relic_pct_bonuses.get(s_key, 0.0) + s_val
                    else:
                        relic_flat_bonuses[s_key] = relic_flat_bonuses.get(s_key, 0.0) + s_val
                    _add_source(s_key, s_val, source=f"遗器副词条({slot_label})", category="relic_sub", is_pct=s_pct)

                    # 计算低、中、高档位命中次数
                    min_high = max(0, stp - cnt)
                    high = min_high
                    mid = stp - 2 * high
                    low = cnt - mid - high
                    quality = round((stp / (cnt * 2.0)) * 100, 1) if cnt > 0 else 0.0

                    parsed_subs.append({
                        "name": sub_rule["name"],
                        "key": s_key,
                        "value": round(s_val, 4),
                        "count": cnt,
                        "step": stp,
                        "low_rolls": low,
                        "mid_rolls": mid,
                        "high_rolls": high,
                        "quality_pct": quality,
                        "is_pct": s_pct
                    })

            equipped_relics.append(EquippedRelic(
                internal_uid=r_raw.get("internal_uid", 0),
                relic_id=int(r_id),
                relic_set_id=set_id,
                set_name=set_name,
                slot=slot,
                slot_name=cls.SLOT_NAMES.get(slot, f"部件{slot}"),
                level=level,
                main_affix_id=main_affix_id,
                main_affix_name=main_info["name"],
                main_affix_val=m_val,
                is_main_pct=m_pct,
                sub_affixes=parsed_subs
            ))

        # 按部件 1-6 排序
        equipped_relics.sort(key=lambda r: r.slot)

        # 4. 激活套装属性加成
        set_bonuses: Dict[str, float] = {}
        for sid, cnt in set_counts.items():
            set_rule = RELIC_SETS.get(sid, {})
            s_name = set_rule.get("name", f"套装{sid}")
            if cnt >= 2:
                for k, v in set_rule.get("2pc", {}).items():
                    set_bonuses[k] = set_bonuses.get(k, 0.0) + v
                    _add_source(k, float(v), source=f"套装2pc({s_name})", category="set")
            if cnt >= 4:
                for k, v in set_rule.get("4pc", {}).items():
                    set_bonuses[k] = set_bonuses.get(k, 0.0) + v
                    _add_source(k, float(v), source=f"套装4pc({s_name})", category="set")
        if view == "battle" and conditional_set_bonuses:
            for ck, cv in conditional_set_bonuses.items():
                set_bonuses[ck] = set_bonuses.get(ck, 0.0) + float(cv)
                _add_source(
                    ck,
                    float(cv),
                    source="套装局内条件",
                    category="conditional",
                    in_battle_only=True,
                )

        # 5. 两阶段统一公式核心汇总（Pass 1 白值增量 -> Pass 2 百分比与固定值）
        primary, sec = compute_panel_core(
            base_hp=base_white_hp,
            base_atk=base_white_atk,
            base_def=base_white_def,
            base_spd=base_white_spd,
            traces=trace_bonuses,
            lc_passive=lc_passive_stats,
            relic_pct=relic_pct_bonuses,
            relic_flat=relic_flat_bonuses,
            set_bonuses=set_bonuses,
            element=char_elem,
        )

        panel = CharacterPanel(
            hp=primary["hp"].final_value,
            atk=primary["atk"].final_value,
            def_stat=primary["def"].final_value,
            spd=primary["spd"].final_value,
            crit_rate=sec["crit_rate"],
            crit_dmg=sec["crit_dmg"],
            break_effect=sec["break_effect"],
            err=sec["err"],
            ehr=sec["ehr"],
            res=sec["res"],
            dmg_boost=sec["dmg_boost"],
            elem_dmg_boost=sec["elem_dmg_boost"],
            elation=sec["elation"],
            healing=sec["outgoing_healing"],
            breakdowns={
                "hp": primary["hp"],
                "atk": primary["atk"],
                "def": primary["def"],
                "spd": primary["spd"],
                "crit_rate": StatBreakdown(base_white=0.05, flat_bonus=0.0, percent_bonus=sec["crit_rate"] - 0.05, final_value=sec["crit_rate"]),
                "crit_dmg": StatBreakdown(base_white=0.50, flat_bonus=0.0, percent_bonus=sec["crit_dmg"] - 0.50, final_value=sec["crit_dmg"]),
                "healing": StatBreakdown(base_white=0.0, flat_bonus=0.0, percent_bonus=sec["outgoing_healing"], final_value=sec["outgoing_healing"]),
                "elation": StatBreakdown(base_white=0.0, flat_bonus=0.0, percent_bonus=sec["elation"], final_value=sec["elation"]),
            },
            sources=sources,
            view=view,
        )

        return panel, equipped_lc, equipped_relics
