"""全角色属性数据库管理与转换服务 (CharacterDB Service)。

实现：
1. 玩家存档数据加载与多格式兼容；
2. 全量角色装备、光锥与遗器批量关联与属性计算；
3. 角色档案高效缓存与按 ID / 角色名多维度查询；
4. 一键导出至战斗模拟器 Entity 实体（零特定角色 ID 硬编码，角色行迹与基线校准统一由 KitHandler.apply_trace_passives 多态处理）；
5. 全量属性持久化导出为 JSON 报表。
"""
import json
import math
from typing import Dict, List, Optional, Sequence, Tuple, Union, Any

from .models import (
    CharacterProfile, CharacterPanel, Element, Path, StatBreakdown
)
from .tables import (
    AVATAR_STATS,
    DEFAULT_5STAR_STATS,
    DEFAULT_4STAR_STATS,
    RELIC_MAIN_VALUES,
    RELIC_SETS,
    RELIC_SUB_RULES,
    get_avatar_base_stats,
    get_lightcone_stats,
    infer_min_promotion,
)
from .calculator import StatCalculator, compute_panel_core

# 延迟导入模拟器核心 Entity，避免循环引用
try:
    from ..core import Entity
except ImportError:
    Entity = None


class CharacterDB:
    """全角色属性数据库服务。"""

    def __init__(self):
        self._profiles_by_id: Dict[int, CharacterProfile] = {}
        self._profiles_by_name: Dict[str, CharacterProfile] = {}
        self._raw_data: Optional[Dict[str, Any]] = None

    def load(self, source: Union[str, Dict[str, Any]]) -> "CharacterDB":
        """加载存档数据并完成全量角色属性编译。"""
        if isinstance(source, str):
            with open(source, "r", encoding="utf-8") as f:
                data = json.load(f)
        elif isinstance(source, dict):
            data = source
        else:
            raise ValueError(f"不支持的输入源类型: {type(source)}")

        self._raw_data = data
        self._compile()
        return self

    def _compile(self):
        """核心编译过程：关联角色、光锥与遗器，计算综合面板。"""
        if not self._raw_data:
            return

        self._profiles_by_id.clear()
        self._profiles_by_name.clear()

        # 兼容模式：直接加载已导出并精准计算的结构化报表 (如 character_db_export.json)
        if "characters" in self._raw_data:
            self._compile_from_export()
            return

        avatars_dict = self._raw_data.get("avatars", {})
        relics_list = self._raw_data.get("relics", [])
        lightcones_list = self._raw_data.get("lightcones", [])

        # 1. 建立装备与角色关联索引
        relics_by_avatar: Dict[int, List[Dict[str, Any]]] = {}
        for r in relics_list:
            eq = int(r.get("equip_avatar", 0))
            if eq > 0:
                relics_by_avatar.setdefault(eq, []).append(r)

        lc_by_avatar: Dict[int, Dict[str, Any]] = {}
        for lc in lightcones_list:
            eq = int(lc.get("equip_avatar", 0))
            if eq > 0:
                lc_by_avatar[eq] = lc

        # 2. 逐一编译全角色
        for aid_str, a_data in avatars_dict.items():
            aid = int(aid_str)
            raw_data_block = a_data.get("data", {})
            eidolon = int(raw_data_block.get("rank", 0))
            skills = {int(k): int(v) for k, v in raw_data_block.get("skills", {}).items()}
            level = int(a_data.get("level", 80))
            promotion = int(a_data["promotion"]) if a_data.get("promotion") is not None else infer_min_promotion(level)
            max_sp = int(a_data.get("sp_max", 120))
            init_sp = int(a_data.get("sp_value", 0))

            # 获取基础名称、属性与命途
            c_cfg = AVATAR_STATS.get(aid)
            if not c_cfg:
                c_cfg = DEFAULT_5STAR_STATS if aid >= 1000 else DEFAULT_4STAR_STATS

            name = c_cfg["name"]
            element = Element.from_str(c_cfg["element"])
            path = Path.from_str(c_cfg["path"])

            # 关联专属装备并调用纯函数计算面板
            lc_raw = lc_by_avatar.get(aid)
            relics_raw = relics_by_avatar.get(aid, [])

            panel, equipped_lc, equipped_relics = StatCalculator.calculate(
                avatar_raw={"avatar_id": aid, "level": level, "promotion": promotion},
                lc_raw=lc_raw,
                relics_raw=relics_raw
            )

            profile = CharacterProfile(
                avatar_id=aid,
                name=name,
                element=element,
                path=path,
                level=level,
                promotion=promotion,
                eidolon=eidolon,
                skills=skills,
                max_sp=max_sp,
                init_sp=init_sp,
                light_cone=equipped_lc,
                relics=equipped_relics,
                panel=panel
            )

            self._profiles_by_id[aid] = profile
            self._profiles_by_name[name] = profile

    @staticmethod
    def _resolve_export_substat_rolls(
        sub: Dict[str, Any], rule: Dict[str, Any]
    ) -> Tuple[int, int, float]:
        """从导出遗器副词条反推精确 (count, step, exact_val)，兼容旧导出中 key='unknown' 导致的档位字段失真。"""
        raw_val = float(sub.get("value", 0.0) or 0.0)
        if not all(k in sub for k in ("low_rolls", "mid_rolls", "high_rolls")):
            return 0, 0, raw_val
        low = int(sub["low_rolls"])
        mid = int(sub["mid_rolls"])
        high = int(sub["high_rolls"])
        cnt = low + mid + high
        stp = mid + 2 * high
        if cnt <= 0:
            return 0, 0, raw_val
        base_val = float(rule["base"])
        step_val = float(rule["step_val"])
        target_pct = bool(rule["is_pct"])
        exact_val = cnt * base_val + stp * step_val
        tol = 0.001 if target_pct else 0.5
        if abs(exact_val - raw_val) < tol:
            return cnt, stp, exact_val

        matches: List[Tuple[int, float]] = []
        for cand_stp in range(0, 2 * cnt + 1):
            cand = cnt * base_val + cand_stp * step_val
            if target_pct:
                trunc_cand = math.floor(cand * 1000.0 + 1e-9) / 1000.0
                if abs(trunc_cand - raw_val) < 1e-9:
                    matches.append((cand_stp, cand))
            else:
                trunc_cand = float(math.floor(cand + 1e-9))
                if abs(trunc_cand - raw_val) < 1e-9:
                    matches.append((cand_stp, cand))
        if matches:
            best_stp, best_val = min(matches, key=lambda item: abs(item[1] - raw_val))
            return cnt, best_stp, best_val
        return cnt, stp, raw_val

    @staticmethod
    def _reconstruct_exact_stats(
        avatar_id: int,
        level: int,
        element: Element,
        path: Path,
        equipped_lc: Optional[Any],
        relics_list: Sequence[Any],
        promotion: Optional[int] = None,
    ) -> Tuple[Dict[str, float], Dict[str, StatBreakdown]]:
        """由官方 ExcelOutput 与导出遗器档位词条精算精确小数面板（消除 0.1% 展示舍入与整数截断误差）。"""
        c_stats = get_avatar_base_stats(avatar_id, level=level, promotion=promotion) or {}
        trace_bonuses: Dict[str, float] = dict(c_stats.get("traces", {}))
        char_hp = float(c_stats.get("base_hp", 0.0))
        char_atk = float(c_stats.get("base_atk", 0.0))
        char_def = float(c_stats.get("base_def", 0.0))

        lc_hp, lc_atk, lc_def = 0.0, 0.0, 0.0
        lc_passive_stats: Dict[str, float] = {}
        if equipped_lc is not None and int(getattr(equipped_lc, "item_id", 0)) > 0:
            lc_cfg = get_lightcone_stats(
                int(equipped_lc.item_id),
                level=int(getattr(equipped_lc, "level", 80)),
                promotion=getattr(equipped_lc, "promotion", None),
                rank=int(getattr(equipped_lc, "superimposition", 1)),
            )
            if lc_cfg:
                lc_hp = float(lc_cfg.get("base_hp", 0.0))
                lc_atk = float(lc_cfg.get("base_atk", 0.0))
                lc_def = float(lc_cfg.get("base_def", 0.0))
                lc_path_raw = lc_cfg.get("path")
                if not lc_path_raw or Path.from_str(str(lc_path_raw)) == path:
                    lc_passive_stats = dict(lc_cfg.get("passive_stats", {}))

        set_counts: Dict[int, int] = {}
        relic_pct_bonuses: Dict[str, float] = {}
        relic_flat_bonuses: Dict[str, float] = {}

        sub_rule_by_key: Dict[str, Dict[str, Any]] = {}
        sub_rule_by_name: Dict[Tuple[str, bool], Dict[str, Any]] = {}
        for rule in RELIC_SUB_RULES.values():
            sub_rule_by_key[str(rule["key"])] = rule
            norm_n = str(rule["name"]).replace("%", "").strip()
            sub_rule_by_name[(norm_n, bool(rule["is_pct"]))] = rule

        for r in relics_list:
            sid = int(getattr(r, "relic_set_id", 0) or 0)
            if sid > 0:
                set_counts[sid] = set_counts.get(sid, 0) + 1

            main_name = str(getattr(r, "main_affix_name", "") or "")
            if main_name:
                is_pct_main = "%" in main_name
                cn_prefix = main_name.split("+")[0].strip().replace("属性", "")
                for m_rule in RELIC_MAIN_VALUES.get(int(getattr(r, "slot", 1)), {}).values():
                    rule_prefix = str(m_rule["name"]).replace("属性", "").replace("%", "").strip()
                    # 双向前缀匹配：官方表名可能带后缀（如 "治疗量加成" vs 导出名 "治疗量"）
                    name_match = bool(cn_prefix) and (
                        rule_prefix == cn_prefix
                        or rule_prefix.startswith(cn_prefix)
                        or cn_prefix.startswith(rule_prefix)
                    )
                    if bool(m_rule["is_pct"]) == is_pct_main and name_match:
                        m_key = str(m_rule["key"])
                        if is_pct_main:
                            relic_pct_bonuses[m_key] = relic_pct_bonuses.get(m_key, 0.0) + float(m_rule["val"])
                        elif m_key != "unknown":
                            relic_flat_bonuses[m_key] = relic_flat_bonuses.get(m_key, 0.0) + float(m_rule["val"])
                        break

            for sub in getattr(r, "sub_affixes", ()) or ():
                s_key = str(sub.get("key", "") or "")
                s_name = str(sub.get("name", "") or "").replace("%", "").strip()
                s_is_pct = bool(sub.get("is_pct", False))
                rule = sub_rule_by_key.get(s_key) or sub_rule_by_name.get((s_name, s_is_pct))
                target_key = str(rule["key"]) if rule is not None else s_key
                target_pct = bool(rule["is_pct"]) if rule is not None else s_is_pct
                raw_val = float(sub.get("value", 0.0) or 0.0)
                if rule is not None:
                    _, _, eff_val = CharacterDB._resolve_export_substat_rolls(sub, rule)
                else:
                    eff_val = raw_val
                if target_key and target_key != "unknown":
                    if target_pct:
                        relic_pct_bonuses[target_key] = relic_pct_bonuses.get(target_key, 0.0) + eff_val
                    else:
                        relic_flat_bonuses[target_key] = relic_flat_bonuses.get(target_key, 0.0) + eff_val

        set_bonuses: Dict[str, float] = {}
        for sid, cnt in set_counts.items():
            set_rule = RELIC_SETS.get(sid, {})
            if cnt >= 2:
                for k, v in set_rule.get("2pc", {}).items():
                    set_bonuses[k] = set_bonuses.get(k, 0.0) + float(v)
            if cnt >= 4:
                for k, v in set_rule.get("4pc", {}).items():
                    set_bonuses[k] = set_bonuses.get(k, 0.0) + float(v)

        # 统一公式核心：与 StatCalculator.calculate 共享 compute_panel_core 同一事实源
        primary_bds, sec_stats = compute_panel_core(
            base_hp=char_hp + lc_hp,
            base_atk=char_atk + lc_atk,
            base_def=char_def + lc_def,
            base_spd=float(c_stats.get("base_spd", 0.0) or 0.0),
            traces=trace_bonuses,
            lc_passive=lc_passive_stats,
            relic_pct=relic_pct_bonuses,
            relic_flat=relic_flat_bonuses,
            set_bonuses=set_bonuses,
            element=str(getattr(element, "value", element)),
        )
        return sec_stats, primary_bds

    @classmethod
    def _reconstruct_secondary_stats(
        cls,
        avatar_id: int,
        level: int,
        element: Element,
        path: Path,
        equipped_lc: Optional[Any],
        relics_list: Sequence[Any],
        promotion: Optional[int] = None,
    ) -> Dict[str, float]:
        """兼容入口：返回精算二级面板字典。"""
        sec_stats, _ = cls._reconstruct_exact_stats(
            avatar_id, level, element, path, equipped_lc, relics_list, promotion=promotion
        )
        return sec_stats

    def _compile_from_export(self):
        """从高精导出的结构化 JSON 报表直接编译角色档案。"""
        from .models import StatBreakdown, EquippedRelic, EquippedLightCone
        chars = self._raw_data.get("characters", [])
        for c in chars:
            aid = int(c["avatar_id"])
            name = c["name"]
            element = Element.from_str(c.get("element", "Physical"))
            raw_path = str(c.get("path", "Warrior"))
            path = Path.from_str(raw_path)

            level = int(c.get("level", 80))
            avatar_promo = int(c["promotion"]) if c.get("promotion") is not None else infer_min_promotion(level)
            eidolon_str = str(c.get("eidolon", "E0"))
            eidolon = int(eidolon_str.replace("E", "")) if eidolon_str.startswith("E") else 0

            # 光锥
            lc_raw = c.get("light_cone")
            equipped_lc = None
            if lc_raw:
                lc_s_str = str(lc_raw.get("superimposition", "S1"))
                lc_s = int(lc_s_str.replace("S", "")) if lc_s_str.startswith("S") else 1
                lc_lv = int(lc_raw.get("level", 80))
                lc_promo = int(lc_raw["promotion"]) if lc_raw.get("promotion") is not None else infer_min_promotion(lc_lv)
                equipped_lc = EquippedLightCone(
                    internal_uid=0,
                    item_id=int(lc_raw.get("item_id", 0)),
                    name=lc_raw.get("name", ""),
                    level=lc_lv,
                    promotion=lc_promo,
                    superimposition=lc_s,
                    base_hp=0.0,
                    base_atk=0.0,
                    base_def=0.0
                )

            # 遗器
            name_to_set_id: Dict[str, int] = {}
            for sid_tbl, sinfo in RELIC_SETS.items():
                name_to_set_id[sinfo.get("name", "")] = sid_tbl
            for rs in c.get("relic_sets", []):
                if "(ID " in rs and rs.endswith(")"):
                    try:
                        s_name = rs.split(" (ID ")[0].strip()
                        s_id = int(rs.split(" (ID ")[1][:-1])
                        name_to_set_id[s_name] = s_id
                    except Exception:
                        pass

            relics_list = []
            for r in c.get("relic_details", []):
                r_set_name = r.get("set_name", "")
                r_set_id = name_to_set_id.get(r_set_name, 0)
                relics_list.append(EquippedRelic(
                    internal_uid=0,
                    relic_id=0,
                    relic_set_id=r_set_id,
                    set_name=r_set_name,
                    slot=int(r.get("slot", 1)),
                    slot_name=r.get("slot_name", ""),
                    level=15,
                    main_affix_id=0,
                    main_affix_name=r.get("main_affix", ""),
                    main_affix_val=0.0,
                    is_main_pct=False,
                    sub_affixes=r.get("sub_affixes", [])
                ))

            # 面板
            s = c.get("stats_summary", {})
            b = c.get("breakdowns", {})
            
            def parse_pct(val_str: str) -> float:
                if isinstance(val_str, (int, float)):
                    return float(val_str)
                return float(str(val_str).replace("%", "").strip()) / 100.0 if "%" in str(val_str) else float(val_str)

            breakdowns = {}
            for k, bd in b.items():
                pct_str = bd.get("percent_bonus", "0%")
                pct_val = parse_pct(pct_str)
                breakdowns[k] = StatBreakdown(
                    base_white=float(bd.get("base_white", 0.0)),
                    flat_bonus=float(bd.get("flat_bonus", 0.0)),
                    percent_bonus=pct_val,
                    final_value=float(bd.get("final_value", 0.0))
                )

            reconstructed_sec: Optional[Dict[str, float]] = None
            reconstructed_pri: Optional[Dict[str, StatBreakdown]] = None

            def _ensure_reconstructed() -> None:
                nonlocal reconstructed_sec, reconstructed_pri
                if reconstructed_sec is None or reconstructed_pri is None:
                    reconstructed_sec, reconstructed_pri = self._reconstruct_exact_stats(
                        aid, level, element, path, equipped_lc, relics_list, promotion=avatar_promo
                    )

            for pri_k in ("hp", "atk", "def"):
                if pri_k not in b:
                    continue
                exp_bw = float(b[pri_k].get("base_white", 0.0))
                exp_fv = float(b[pri_k].get("final_value", 0.0))
                if abs(exp_bw - round(exp_bw)) < 1e-6:
                    _ensure_reconstructed()
                    assert reconstructed_pri is not None
                    exact_bd = reconstructed_pri.get(pri_k)
                    if (
                        exact_bd is not None
                        and abs(exact_bd.base_white - exp_bw) > 1e-4
                    ):
                        if abs(exact_bd.final_value - exp_fv) < 1.5:
                            breakdowns[pri_k] = exact_bd
                        elif abs(exact_bd.final_value - exp_fv) < 5.0:
                            breakdowns[pri_k] = StatBreakdown(
                                base_white=exact_bd.base_white,
                                flat_bonus=exp_fv - exact_bd.base_white * (1.0 + exact_bd.percent_bonus),
                                percent_bonus=exact_bd.percent_bonus,
                                final_value=exp_fv,
                            )

            hp_exact = float(breakdowns["hp"].final_value) if "hp" in breakdowns else float(s.get("生命值 (HP)", 0))
            atk_exact = float(breakdowns["atk"].final_value) if "atk" in breakdowns else float(s.get("攻击力 (ATK)", 0))
            def_exact = float(breakdowns["def"].final_value) if "def" in breakdowns else float(s.get("防御力 (DEF)", 0))
            spd_exact = float(s.get("速度实战精算", b.get("spd", {}).get("final_value", s.get("速度 (SPD)", 100))))

            def exact_stat(bd_key: str, summary_key: str, default_str: str) -> float:
                if bd_key in b and "final_value" in b[bd_key]:
                    return float(b[bd_key]["final_value"])
                summary_val = parse_pct(s.get(summary_key, default_str))
                _ensure_reconstructed()
                assert reconstructed_sec is not None
                if bd_key in reconstructed_sec and abs(reconstructed_sec[bd_key] - summary_val) < 0.0015:
                    return reconstructed_sec[bd_key]
                return summary_val

            dmg_boost_total = exact_stat("dmg_boost", "属性伤害加成 (DMG%)", "0.0%")
            _ensure_reconstructed()
            elem_dmg_exact = min(
                dmg_boost_total,
                float((reconstructed_sec or {}).get("elem_dmg_boost", 0.0)),
            )
            # 治疗量加成为纯重构项：旧版导出报表无该字段，恒以官方表重算为准
            healing_exact = float((reconstructed_sec or {}).get("outgoing_healing", 0.0))

            panel = CharacterPanel(
                hp=hp_exact,
                atk=atk_exact,
                def_stat=def_exact,
                spd=spd_exact,
                crit_rate=exact_stat("crit_rate", "暴击率 (CR)", "5.0%"),
                crit_dmg=exact_stat("crit_dmg", "暴击伤害 (CD)", "50.0%"),
                break_effect=exact_stat("break_effect", "击破特攻 (BE)", "0.0%"),
                err=exact_stat("err", "能量恢复效率 (ERR)", "100.0%"),
                ehr=exact_stat("ehr", "效果命中 (EHR)", "0.0%"),
                res=exact_stat("res", "效果抵抗 (RES)", "0.0%"),
                dmg_boost=dmg_boost_total,
                elem_dmg_boost=elem_dmg_exact,
                elation=exact_stat("elation", "欢愉度 (Elation)", "0.0%"),
                healing=healing_exact,
                breakdowns=breakdowns
            )

            profile = CharacterProfile(
                avatar_id=aid,
                name=name,
                element=element,
                path=path,
                level=level,
                promotion=avatar_promo,
                eidolon=eidolon,
                skills={},
                max_sp=120,
                init_sp=0,
                light_cone=equipped_lc,
                relics=relics_list,
                panel=panel
            )

            self._profiles_by_id[aid] = profile
            self._profiles_by_name[name] = profile

    def get(self, avatar_id_or_name: Union[int, str]) -> Optional[CharacterProfile]:
        """根据角色 ID 或名称查询档案。"""
        if isinstance(avatar_id_or_name, int):
            return self._profiles_by_id.get(avatar_id_or_name)
        return self.get_by_name(str(avatar_id_or_name))

    def get_by_name(self, name: str) -> Optional[CharacterProfile]:
        """根据角色名称模糊或精确查询档案 (忽略中点•、·、空格与大小写差异)。"""
        if name in self._profiles_by_name:
            return self._profiles_by_name[name]

        norm = lambda s: str(s).replace("•", "").replace("·", "").replace(".", "").replace(" ", "").lower()
        target_norm = norm(name)

        for cname, p in self._profiles_by_name.items():
            if norm(cname) == target_norm:
                return p

        for cname, p in self._profiles_by_name.items():
            if target_norm in norm(cname) or norm(cname) in target_norm:
                return p
        return None

    def list_all(self) -> List[CharacterProfile]:
        """列出数据库中所有角色档案。"""
        return list(self._profiles_by_id.values())

    def list_fully_geared(self) -> List[CharacterProfile]:
        """列出配齐光锥和 6 件遗器的角色。"""
        return [p for p in self._profiles_by_id.values() if p.is_fully_geared()]

    def list_profiles_for_id(self, avatar_id: int) -> List[CharacterProfile]:
        """列出指定 avatar_id 的全部档案（含历史配装变体）。"""
        aid = int(avatar_id)
        return [p for p in self._profiles_by_name.values() if int(p.avatar_id) == aid]

    def to_combat_entity(self, avatar_id_or_name_or_profile: Union[int, str, CharacterProfile], policy: str = "EAA") -> Any:
        """一键转换为战斗模拟器中的行动与伤害实体 (Entity)。"""
        if isinstance(avatar_id_or_name_or_profile, CharacterProfile):
            profile = avatar_id_or_name_or_profile
        elif isinstance(avatar_id_or_name_or_profile, int):
            profile = self.get(avatar_id_or_name_or_profile)
        else:
            profile = self.get_by_name(str(avatar_id_or_name_or_profile))

        from ..core import Entity

        if not profile:
            char_name = str(avatar_id_or_name_or_profile)
            return Entity(
                name=char_name,
                base_speed=134.0,
                base_atk=2600.0,
                base_crit_rate=0.60,
                base_crit_dmg=1.30,
                max_hp=10000.0,
                current_hp=10000.0,
                energy=0.0,
                max_energy=120.0,
                kit=None,
                distance_remaining=10000.0,
                policy=policy,
                is_enemy=False
            )

        panel = profile.panel
        kit_inst = None
        max_energy = float(AVATAR_STATS.get(profile.avatar_id, {}).get("max_energy") or 120.0)

        # 局内光锥/遗器被动统一由 ConfigAbility VM 适配器挂载，此处仅输出纯局外面板实体
        lc_inst = None
        relic_handlers: List[Any] = []

        breakdowns = getattr(panel, "breakdowns", {}) or {}
        base_white_hp = getattr(breakdowns.get("hp"), "base_white", panel.hp)
        base_white_speed = getattr(breakdowns.get("spd"), "base_white", panel.spd)
        base_white_atk = getattr(breakdowns.get("atk"), "base_white", 0.0)
        base_white_def = getattr(breakdowns.get("def"), "base_white", 0.0)

        entity = Entity(
            name=profile.name,
            base_speed=panel.spd,
            base_white_speed=base_white_speed,
            base_white_atk=base_white_atk,
            base_white_def=base_white_def,
            base_atk=panel.atk,
            base_def=getattr(panel, "def_stat", 600.0),
            base_crit_rate=panel.crit_rate,
            base_crit_dmg=panel.crit_dmg,
            base_break_effect=getattr(panel, "break_effect", 0.0),
            base_effect_res=getattr(panel, "res", 0.10),
            base_effect_hit_rate=getattr(panel, "ehr", 0.0),
            base_err=getattr(panel, "err", 1.0),
            base_dmg_boost=max(
                0.0,
                float(getattr(panel, "dmg_boost", 0.0) or 0.0)
                - float(getattr(panel, "elem_dmg_boost", 0.0) or 0.0),
            ),
            base_elem_dmg_boost=float(getattr(panel, "elem_dmg_boost", 0.0) or 0.0),
            base_elation=getattr(panel, "elation", 0.0),
            element=profile.element.name if hasattr(profile.element, "name") else str(profile.element),
            path=profile.path.name if hasattr(profile.path, "name") else str(profile.path),
            level=getattr(profile, "level", 80),
            max_hp=panel.hp,
            current_hp=panel.hp,
            base_white_hp=base_white_hp,
            # 治疗量加成以面板为唯一事实源（治疗衣主词条已在面板构建期计入，
            # 此处不得再经 apply_equipped_relics_affixes 重复注入）
            base_outgoing_healing=float(getattr(panel, "healing", 0.0) or 0.0),
            energy=0.0,
            max_energy=max_energy,
            avatar_id=profile.avatar_id,
            eidolon=profile.eidolon,
            kit=kit_inst,
            light_cone=lc_inst,
            relic_handlers=relic_handlers,
            distance_remaining=10000.0,
            policy=policy,
            is_enemy=False
        )

        return entity

    def export_summary_json(self, output_path: str):
        """将全库角色属性导出为人类可读的结构化 JSON 报表。"""
        records = []
        for p in self.list_all():
            rec = {
                "avatar_id": p.avatar_id,
                "name": p.name,
                "element": p.element.value,
                "path": p.path.value,
                "level": p.level,
                "eidolon": f"E{p.eidolon}",
                "light_cone": {
                    "item_id": p.light_cone.item_id,
                    "name": p.light_cone.name,
                    "superimposition": f"S{p.light_cone.superimposition}",
                    "level": p.light_cone.level
                } if p.light_cone else None,
                "relic_count": len(p.relics),
                "relic_sets": list({f"{r.set_name} (ID {r.relic_set_id})" for r in p.relics}),
                "stats_summary": p.panel.summary_dict(),
                "breakdowns": {k: v.to_dict() for k, v in p.panel.breakdowns.items()},
                "substat_roll_stats": p.get_substat_roll_summary(),
                "relic_details": [
                    {
                        "slot": r.slot,
                        "slot_name": r.slot_name,
                        "set_name": r.set_name,
                        "main_affix": f"{r.main_affix_name} +{r.main_affix_val if not r.is_main_pct else f'{r.main_affix_val*100:.1f}%'}",
                        "sub_affixes": r.sub_affixes
                    }
                    for r in p.relics
                ]
            }
            records.append(rec)

        with open(output_path, "w", encoding="utf-8") as f:
            json.dump({
                "total_avatars": len(records),
                "fully_geared_count": len(self.list_fully_geared()),
                "characters": records
            }, f, ensure_ascii=False, indent=2)

    def summary_text(self) -> str:
        """生成数据库的汇总统计文本。"""
        all_chars = self.list_all()
        geared_chars = self.list_fully_geared()
        
        lines = [
            f"=== 星穹铁道全角色属性数据库 (Character Stats DB) 汇总 ===",
            f"  总收录角色数: {len(all_chars)} 位",
            f"  满配主力 (光锥+6件遗器): {len(geared_chars)} 位",
            f"\n【前 10 位高练度主力角色面板快照】:"
        ]
        
        import math
        for p in geared_chars[:10]:
            lc_str = f"{p.light_cone.name} (S{p.light_cone.superimposition})" if p.light_cone else "无光锥"
            lines.append(
                f"  - [{p.name}] (E{p.eidolon}, 80级) | 光锥: {lc_str}\n"
                f"    HP: {math.floor(p.panel.hp):<5} | ATK: {math.floor(p.panel.atk):<5} | DEF: {math.floor(p.panel.def_stat):<5} | "
                f"SPD: {math.floor(p.panel.spd)} (精算 {p.panel.spd:.2f}) | 双暴: {p.panel.crit_rate*100:.1f}% / {p.panel.crit_dmg*100:.1f}%"
            )
        return "\n".join(lines)


# 模块级单例工厂方法
_GLOBAL_DB: Optional[CharacterDB] = None

def get_character_db(data_path: Optional[str] = None) -> CharacterDB:
    global _GLOBAL_DB
    if _GLOBAL_DB is None:
        _GLOBAL_DB = CharacterDB()
        if data_path:
            _GLOBAL_DB.load(data_path)
    return _GLOBAL_DB
