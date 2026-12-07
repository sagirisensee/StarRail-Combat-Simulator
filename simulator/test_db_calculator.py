# coding: utf-8
"""Milestone 3 面板构建器公式口径单测。

覆盖：
1. compute_panel_core 统一公式核心（三分解口径 / 基础盘 / 元素归一）；
2. 治疗量加成 outgoing_healing：治疗衣主词条官方表查值、光锥治疗被动叠影缩放、
   to_combat_entity 以面板为唯一事实源（不与 apply_equipped_relics_affixes 双算）；
3. 欢愉度 elation：原始路径（StatCalculator.calculate）正确填充；
4. 两套计算器统一核心等价性：StatCalculator.calculate（原始配置格式）与
   CharacterDB._reconstruct_exact_stats（导出格式）对同一档案逐项一致；
5. 光锥命途门槛：跨命途光锥常驻被动被拦截（GT 实证口径）；
6. 非 80 级角色/光锥突破档（promotion）自动按官方 MaxLevel 推导与显式突破覆写。
"""
import unittest

from simulator.db.calculator import StatCalculator, compute_panel_core
from simulator.db.character_db import CharacterDB, get_character_db
from simulator.db.models import Element, Path
from simulator.db.tables import (
    RELIC_MAIN_VALUES,
    RELIC_SUB_RULES,
    get_avatar_base_stats,
    get_lightcone_stats,
    get_relic_main_value,
    infer_min_promotion,
)

EXPORT_PATH = "data/character_db_export.json"


def _load_db():
    return get_character_db(EXPORT_PATH)


def _reconstruct2(db, profile, path=None):
    """导出格式 -> 统一核心重算（可覆写命途用于门槛测试）。"""
    return CharacterDB._reconstruct_exact_stats(
        profile.avatar_id,
        profile.level,
        profile.element,
        path if path is not None else profile.path,
        profile.light_cone,
        profile.relics,
        promotion=profile.promotion,
    )


def _raw_inputs_from_profile(db, profile):
    """导出格式档案 -> StatCalculator 原始配置格式（affix id 按官方表反查）。"""
    subs_by_key = {}
    subs_by_name = {}
    for aid, rule in RELIC_SUB_RULES.items():
        subs_by_key[str(rule["key"])] = aid
        # 与导出路径同款名称回退：导出报表中部分词条 key 记为 "unknown"
        norm_n = str(rule["name"]).replace("%", "").strip()
        subs_by_name[(norm_n, bool(rule["is_pct"]))] = aid

    relics_raw = []
    for r in profile.relics:
        slot = int(r.slot)
        main_str = str(r.main_affix_name or "")
        is_pct_main = "%" in main_str
        cn = main_str.split("+")[0].strip().replace("属性", "")
        main_id = 0
        for aid, rule in RELIC_MAIN_VALUES.get(slot, {}).items():
            rp = str(rule["name"]).replace("属性", "").replace("%", "").strip()
            if bool(rule["is_pct"]) == is_pct_main and cn and (
                rp == cn or rp.startswith(cn) or cn.startswith(rp)
            ):
                main_id = aid
                break
        subs = []
        for s in r.sub_affixes or ():
            aid = subs_by_key.get(str(s.get("key", "")))
            if not aid:
                s_name = str(s.get("name", "") or "").replace("%", "").strip()
                aid = subs_by_name.get((s_name, bool(s.get("is_pct", False))))
            if not aid:
                continue
            cnt, stp, _ = CharacterDB._resolve_export_substat_rolls(s, RELIC_SUB_RULES[aid])
            subs.append({
                "sub_affix_id": aid,
                "count": cnt,
                "step": stp,
            })
        relics_raw.append({
            "relic_id": f"6000{slot}",
            "relic_set_id": int(r.relic_set_id),
            "level": 15,
            "main_affix_id": main_id,
            "sub_affixes": subs,
        })

    lc_raw = None
    lc = profile.light_cone
    if lc is not None and int(getattr(lc, "item_id", 0) or 0) > 0:
        lc_lv = int(getattr(lc, "level", 80) or 80)
        lc_raw = {
            "item_id": int(lc.item_id),
            "level": lc_lv,
            "promotion": int(getattr(lc, "promotion", infer_min_promotion(lc_lv))),
            "rank": int(getattr(lc, "superimposition", 1) or 1),
        }
    avatar_raw = {
        "avatar_id": profile.avatar_id,
        "level": profile.level,
        "promotion": int(getattr(profile, "promotion", infer_min_promotion(int(profile.level)))),
    }
    return avatar_raw, lc_raw, relics_raw


class TestComputePanelCore(unittest.TestCase):
    def test_formula_bases_and_normalization(self):
        primary, sec = compute_panel_core(
            base_hp=1000.0, base_atk=500.0, base_def=400.0, base_spd=100.0,
            traces={"hp_pct": 0.10, "spd": 5.0},
            lc_passive={"outgoing_healing": 0.10, "elation_dmg": 0.12},
            relic_pct={"crit_rate": 0.20},
            relic_flat={"flat_hp": 50.0, "spd": 2.6},
            set_bonuses={"spd_pct": -0.08},
            element="Thunder",
        )
        self.assertAlmostEqual(primary["hp"].final_value, 1000.0 * 1.10 + 50.0, places=9)
        self.assertAlmostEqual(primary["atk"].final_value, 500.0, places=9)
        # 速度：pct 仅作用基础速度，flat = 行迹 + 遗器
        self.assertAlmostEqual(primary["spd"].final_value, 100.0 * (1.0 - 0.08) + 5.0 + 2.6, places=9)
        self.assertAlmostEqual(sec["crit_rate"], 0.05 + 0.20, places=9)
        self.assertAlmostEqual(sec["crit_dmg"], 0.50, places=9)
        self.assertAlmostEqual(sec["err"], 1.0, places=9)
        self.assertAlmostEqual(sec["outgoing_healing"], 0.10, places=9)
        self.assertAlmostEqual(sec["elation"], 0.12, places=9)
        # thunder -> lightning 归一（无项则为 0）
        self.assertAlmostEqual(sec["elem_dmg_boost"], 0.0, places=9)
        self.assertAlmostEqual(sec["dmg_boost"], 0.0, places=9)

    def test_elem_dmg_from_traces_and_set(self):
        primary, sec = compute_panel_core(
            base_hp=1.0, base_atk=1.0, base_def=1.0, base_spd=1.0,
            traces={"quantum_dmg": 0.144},
            lc_passive={},
            relic_pct={"quantum_dmg": 0.10},
            relic_flat={},
            set_bonuses={"quantum_dmg": 0.10},
            element="Quantum",
        )
        self.assertAlmostEqual(sec["elem_dmg_boost"], 0.344, places=9)
        self.assertAlmostEqual(sec["dmg_boost"], 0.344, places=9)


class TestHealingPanel(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.db = _load_db()

    def test_heal_body_main_official_table_value(self):
        p = self.db.get_by_name("藿藿")
        self.assertIsNotNone(p, "藿藿 档案缺失")
        expected = float(get_relic_main_value(3, 6, level=15, rarity=5)["val"])
        self.assertAlmostEqual(expected, 0.345606, places=6)
        self.assertAlmostEqual(p.panel.healing, expected, places=9)
        self.assertIn("治疗量加成 (Heal)", p.panel.summary_dict())

    def test_to_combat_entity_single_injection(self):
        p = self.db.get_by_name("藿藿")
        ent = self.db.to_combat_entity(p)
        self.assertAlmostEqual(ent.base_outgoing_healing, p.panel.healing, places=9)
        self.assertAlmostEqual(ent.base_outgoing_healing, 0.345606, places=6)

    def test_protocols_affix_is_table_driven(self):
        from simulator.protocols import apply_equipped_relics_affixes

        class _Stub:
            base_outgoing_healing = 0.0

        p = self.db.get_by_name("藿藿")
        stub = _Stub()
        apply_equipped_relics_affixes(p.relics, stub)
        expected = float(get_relic_main_value(3, 6, level=15, rarity=5)["val"])
        self.assertAlmostEqual(stub.base_outgoing_healing, expected, places=9)

    def test_lc_healing_passive_rank_scaled(self):
        # 加拉赫光锥 21007：outgoing_healing 随叠影 1->5 线性 0.10 -> 0.20
        p = self.db.get_by_name("加拉赫")
        if p is None or p.light_cone is None:
            self.skipTest("档案无加拉赫光锥")
        lc_id = int(p.light_cone.item_id)
        if lc_id != 21007:
            self.skipTest(f"加拉赫档案光锥为 {lc_id} 非 21007")
        panel1, _, _ = StatCalculator.calculate(
            {"avatar_id": p.avatar_id, "level": 80, "promotion": 6},
            {"item_id": lc_id, "level": 80, "promotion": 6, "rank": 1},
            [],
        )
        panel5, _, _ = StatCalculator.calculate(
            {"avatar_id": p.avatar_id, "level": 80, "promotion": 6},
            {"item_id": lc_id, "level": 80, "promotion": 6, "rank": 5},
            [],
        )
        self.assertAlmostEqual(panel1.healing, 0.10, places=9)
        self.assertAlmostEqual(panel5.healing, 0.20, places=9)


class TestElationPanel(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.db = _load_db()

    def test_raw_path_fills_elation(self):
        p = self.db.get_by_name("真珠")
        self.assertIsNotNone(p, "真珠 档案缺失")
        avatar_raw, lc_raw, _ = _raw_inputs_from_profile(self.db, p)
        panel, _, _ = StatCalculator.calculate(avatar_raw, lc_raw, [])
        lc_cfg = get_lightcone_stats(int(lc_raw["item_id"]), rank=int(lc_raw["rank"])) or {}
        expect = float((lc_cfg.get("passive_stats") or {}).get("elation_dmg", 0.0))
        traces = (get_avatar_base_stats(p.avatar_id) or {}).get("traces") or {}
        expect += float(traces.get("elation_dmg", 0.0))
        self.assertAlmostEqual(panel.elation, expect, places=9)
        self.assertGreater(panel.elation, 0.0)

    def test_export_path_elation_unchanged(self):
        # 导出路径（_compile_from_export）原本就经 exact_stat 填 elation，回归保护
        p = self.db.get_by_name("星神★阿哈")
        self.assertIsNotNone(p, "阿哈 档案缺失")
        self.assertAlmostEqual(p.panel.elation, 0.2, places=6)


class TestCalculatorUnification(unittest.TestCase):
    """两套计算器（原始格式 / 导出格式）经 compute_panel_core 后逐项等价。"""

    NAMES = ("藿藿", "缇宝", "丹恒•腾荒", "杰帕德", "黑天鹅", "遐蝶", "忘归人", "星期日", "貊泽")

    @classmethod
    def setUpClass(cls):
        cls.db = _load_db()

    def test_both_calculators_agree(self):
        for name in self.NAMES:
            p = self.db.get_by_name(name)
            if p is None:
                continue
            avatar_raw, lc_raw, relics_raw = _raw_inputs_from_profile(self.db, p)
            panel, _, _ = StatCalculator.calculate(avatar_raw, lc_raw, relics_raw)
            sec, primary = _reconstruct2(self.db, p)
            with self.subTest(name):
                self.assertAlmostEqual(panel.hp, primary["hp"].final_value, places=7)
                self.assertAlmostEqual(panel.atk, primary["atk"].final_value, places=7)
                self.assertAlmostEqual(panel.def_stat, primary["def"].final_value, places=7)
                self.assertAlmostEqual(panel.spd, primary["spd"].final_value, places=7)
                self.assertAlmostEqual(panel.crit_rate, sec["crit_rate"], places=7)
                self.assertAlmostEqual(panel.crit_dmg, sec["crit_dmg"], places=7)
                self.assertAlmostEqual(panel.break_effect, sec["break_effect"], places=7)
                self.assertAlmostEqual(panel.err, sec["err"], places=7)
                self.assertAlmostEqual(panel.ehr, sec["ehr"], places=7)
                self.assertAlmostEqual(panel.res, sec["res"], places=7)
                self.assertAlmostEqual(panel.dmg_boost, sec["dmg_boost"], places=7)
                self.assertAlmostEqual(panel.elem_dmg_boost, sec["elem_dmg_boost"], places=7)
                self.assertAlmostEqual(panel.elation, sec["elation"], places=7)
                self.assertAlmostEqual(panel.healing, sec["outgoing_healing"], places=7)


class TestLightConePathGate(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.db = _load_db()

    def test_offpath_lc_passive_gated(self):
        # 丹恒•腾荒：档案命途 存护 vs 光锥 23002 毁灭（被动 atk_pct 0.24）。
        # GT 实证（battle_20261207_045350）：实机面板同样不含该被动 -> 门槛保留。
        p = self.db.get_by_name("丹恒•腾荒")
        self.assertIsNotNone(p, "丹恒•腾荒 档案缺失")
        self.assertEqual(int(p.light_cone.item_id), 23002)
        _, primary_pres = _reconstruct2(self.db, p)
        _, primary_destr = _reconstruct2(self.db, p, path=Path.DESTRUCTION)
        delta = primary_destr["atk"].percent_bonus - primary_pres["atk"].percent_bonus
        lc_cfg = get_lightcone_stats(int(p.light_cone.item_id), rank=int(p.light_cone.superimposition)) or {}
        expect = float((lc_cfg.get("passive_stats") or {}).get("atk_pct", 0.0))
        self.assertAlmostEqual(delta, expect, places=6)
        self.assertGreater(expect, 0.0)


class TestPromotionInference(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.db = _load_db()

    def test_infer_min_promotion_boundaries(self):
        expected = [
            (1, 0), (20, 0),
            (21, 1), (30, 1),
            (31, 2), (40, 2),
            (41, 3), (50, 3),
            (51, 4), (60, 4),
            (61, 5), (70, 5),
            (71, 6), (80, 6),
        ]
        for lv, promo in expected:
            with self.subTest(level=lv):
                self.assertEqual(infer_min_promotion(lv), promo)

    def test_moze_lv50_lc_exact_base_white(self):
        panel, equipped_lc, _ = StatCalculator.calculate(
            {"avatar_id": 1223, "level": 80},
            {"item_id": 21024, "level": 50, "rank": 5},
            [],
        )
        self.assertIsNotNone(equipped_lc)
        self.assertEqual(equipped_lc.promotion, 3)
        self.assertAlmostEqual(panel.breakdowns["hp"].base_white, 1301.04, places=6)
        self.assertAlmostEqual(panel.breakdowns["atk"].base_white, 875.16, places=6)
        self.assertAlmostEqual(panel.breakdowns["def"].base_white, 582.30, places=6)

        p = self.db.get_by_name("貊泽")
        self.assertIsNotNone(p, "貊泽 档案缺失")
        self.assertIsNotNone(p.light_cone)
        self.assertEqual(p.light_cone.promotion, 3)
        _, primary = _reconstruct2(self.db, p)
        self.assertAlmostEqual(primary["hp"].base_white, 1301.04, places=6)
        self.assertAlmostEqual(primary["atk"].base_white, 875.16, places=6)
        self.assertAlmostEqual(primary["def"].base_white, 582.30, places=6)

    def test_gepard_lv70_lc_exact_base_white(self):
        panel, equipped_lc, _ = StatCalculator.calculate(
            {"avatar_id": 1104, "level": 80},
            {"item_id": 21016, "level": 70, "rank": 5},
            [],
        )
        self.assertIsNotNone(equipped_lc)
        self.assertEqual(equipped_lc.promotion, 5)
        self.assertAlmostEqual(panel.breakdowns["hp"].base_white, 2306.688, places=6)
        self.assertAlmostEqual(panel.breakdowns["atk"].base_white, 861.672, places=6)
        self.assertAlmostEqual(panel.breakdowns["def"].base_white, 995.985, places=6)

        p = self.db.get_by_name("杰帕德")
        self.assertIsNotNone(p, "杰帕德 档案缺失")
        self.assertIsNotNone(p.light_cone)
        self.assertEqual(p.light_cone.promotion, 5)
        _, primary = _reconstruct2(self.db, p)
        self.assertAlmostEqual(primary["hp"].base_white, 2306.688, places=6)
        self.assertAlmostEqual(primary["atk"].base_white, 861.672, places=6)
        self.assertAlmostEqual(primary["def"].base_white, 995.985, places=6)

    def test_explicit_ascended_promotion_override(self):
        lc_base = get_lightcone_stats(21024, level=50)
        lc_asc = get_lightcone_stats(21024, level=50, promotion=4)
        self.assertIsNotNone(lc_base)
        self.assertIsNotNone(lc_asc)
        self.assertEqual(lc_base["promotion"], 3)
        self.assertEqual(lc_asc["promotion"], 4)
        self.assertGreater(lc_asc["base_hp"], lc_base["base_hp"])
        self.assertGreater(lc_asc["base_atk"], lc_base["base_atk"])
        self.assertGreater(lc_asc["base_def"], lc_base["base_def"])

        av_base = get_avatar_base_stats(1223, level=70)
        av_asc = get_avatar_base_stats(1223, level=70, promotion=6)
        self.assertIsNotNone(av_base)
        self.assertIsNotNone(av_asc)
        self.assertEqual(av_base["promotion"], 5)
        self.assertEqual(av_asc["promotion"], 6)
        self.assertGreater(av_asc["base_hp"], av_base["base_hp"])
        self.assertGreater(av_asc["base_atk"], av_base["base_atk"])
        self.assertGreater(av_asc["base_def"], av_base["base_def"])


if __name__ == "__main__":
    unittest.main()
