# coding: utf-8
"""通用 VM 对账生成器 (reconcile_generator.py) 单元测试。"""

import ast
import json
import os
import tempfile
import unittest

from simulator.db.character_db import CharacterDB
from simulator.vm.reconcile.metadata_post import (
    PlayerAttackRecord,
    reconstruct_shielded_aha_damages,
    resolve_player_and_servant_targets,
    resolve_team_roster,
)
from simulator.vm.reconcile.metadata_trackers import PlayerTargetTracker, RosterAndSpawnTracker
from simulator.vm.reconcile.models import (
    AhaTurnRecord,
    DEFAULT_CHAR_DB_PATH,
    _get_avatar_skill_target_info,
)
from simulator.vm.reconcile_generator import (
    emit_alignment_test,
    extract_log_metadata,
    format_report,
    reconcile_log,
)

ROOT_DIR = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


class TestReconcileGenerator(unittest.TestCase):
    def test_extract_metadata_multi_stage(self) -> None:
        m1 = extract_log_metadata(os.path.join(ROOT_DIR, "battle_logs", "battle_20261114_155925.jsonl"))
        self.assertEqual(m1.stage_id, 30126122)
        self.assertEqual(m1.team_names, ["风堇", "长夜月"])
        self.assertGreater(len(m1.enemy_hits), 0)

        m4 = extract_log_metadata(os.path.join(ROOT_DIR, "battle_logs", "battle_20261115_041608.jsonl"))
        self.assertEqual(m4.stage_id, 30126122)
        self.assertEqual(len(m4.team_names), 4)
        self.assertEqual(m4.team_names[0], "风堇")

        m_new = extract_log_metadata(os.path.join(ROOT_DIR, "battle_logs", "battle_20261124_085116.jsonl"))
        self.assertEqual(m_new.stage_id, 420564)
        self.assertGreaterEqual(len(m_new.team_names), 3)

    def test_reconcile_benchmark_155925_and_emit(self) -> None:
        log_path = os.path.join(ROOT_DIR, "battle_logs", "battle_20261114_155925.jsonl")
        rep = reconcile_log(log_path, force_data_driven=True, threshold=0.0001)
        self.assertEqual(rep.stage_mode, "data_driven(30126122)")
        self.assertEqual(rep.turn_matched, rep.turn_total)
        self.assertEqual(rep.ult_matched, rep.ult_total)
        self.assertLess(rep.total_err, 0.0001)
        self.assertLess(rep.max_turn_err, 0.0001)
        text = format_report(rep, threshold=0.0001)
        self.assertIn("battle_20261114_155925.jsonl", text)

        with tempfile.TemporaryDirectory() as tmp:
            out_path = os.path.join(tmp, "test_gen.py")
            written = emit_alignment_test(rep, output_path=out_path)
            self.assertEqual(written, out_path)
            with open(out_path, "r", encoding="utf-8") as fh:
                src = fh.read()
            ast.parse(src)

    def test_v2_real_modifier_snapshot_and_stack_add_dedup(self) -> None:
        records = [
            {
                "index": 1,
                "time": "2026-12-03 00:56:16.000",
                "event": "OnSetBattleLineup",
                "data": {"avatars": [{"id": 1005, "name": "卡芙卡", "slot": 0}], "maze_buff_ids": []},
            },
            {
                "index": 2,
                "time": "2026-12-03 00:56:16.100",
                "event": "OnInitializeEnemy",
                "data": {
                    "enemy": {
                        "id": 5035012,
                        "name": "贪欢的神颅",
                        "uid": 100012,
                        "base_stats": {"properties": {"MaxHP": 100000.0, "MaxStance": 120.0}},
                    },
                    "monster_id": 5035012,
                    "slot": 0,
                    "wave": 1,
                },
            },
            {"index": 3, "time": "2026-12-03 00:56:16.110", "event": "OnUpdateWave", "data": {"wave": 1}},
            {
                "index": 4,
                "time": "2026-12-03 00:56:16.200",
                "event": "OnBattleBegin",
                "data": {
                    "schema_version": 2,
                    "stage_id": 1052096,
                    "max_waves": 1,
                    "max_cycles": 0,
                    "maze_buff_ids": [],
                    "team": [{"slot": 0, "uid": 1005, "name": "卡芙卡", "profile_name": "卡芙卡"}],
                },
            },
            {
                "index": 5,
                "time": "2026-12-03 00:56:17.000",
                "event": "OnTurnBegin",
                "data": {"action_value": 12.34, "turn_owner": {"team": "Player", "uid": 1005}},
            },
            {
                "index": 6,
                "time": "2026-12-03 00:56:17.010",
                "event": "OnModifierAdd",
                "data": {
                    "caster": {"entity_type": "Snapshot", "runtime_id": 100021, "team": "Player", "uid": 100021, "name": "卡芙卡快照"},
                    "owner": {"entity_type": "Monster", "name": "贪欢的神颅", "team": "Enemy", "uid": 100012},
                    "modifier_name": "MAvatar_Advanced_BlackSwan_00_DOT",
                    "layer": 1,
                    "behavior_flags": ["STAT_DOT"],
                },
            },
            {
                "index": 7,
                "time": "2026-12-03 00:56:17.020",
                "event": "OnModifierResist",
                "data": {
                    "attacker": {"entity_type": "Snapshot", "runtime_id": 100021, "team": "Player", "uid": 100021, "name": "卡芙卡快照"},
                    "target": {"entity_type": "Monster", "name": "贪欢的神颅", "team": "Enemy", "uid": 100012},
                },
            },
            {
                "index": 8,
                "time": "2026-12-03 00:56:17.030",
                "event": "OnModifierStack",
                "data": {
                    "caster": {"entity_type": "Snapshot", "runtime_id": 100021, "team": "Player", "uid": 100021},
                    "owner": {"entity_type": "Monster", "name": "贪欢的神颅", "team": "Enemy", "uid": 100012},
                    "modifier_name": "MAvatar_Advanced_BlackSwan_00_DOT",
                    "layer": 2,
                    "behavior_flags": ["STAT_DOT"],
                },
            },
            {
                "index": 9,
                "time": "2026-12-03 00:56:17.031",
                "event": "OnModifierAdd",
                "data": {
                    "caster": {"entity_type": "Snapshot", "runtime_id": 100021, "team": "Player", "uid": 100021},
                    "owner": {"entity_type": "Monster", "name": "贪欢的神颅", "team": "Enemy", "uid": 100012},
                    "modifier_name": "MAvatar_Advanced_BlackSwan_00_DOT",
                    "layer": 2,
                    "behavior_flags": ["STAT_DOT"],
                },
            },
            {
                "index": 10,
                "time": "2026-12-03 00:56:17.040",
                "event": "OnModifierAdd",
                "data": {
                    "caster": {"entity_type": "Snapshot", "runtime_id": 100021, "team": "Player", "uid": 100021},
                    "owner": {"entity_type": "Monster", "name": "贪欢的神颅", "team": "Enemy", "uid": 100012},
                    "modifier_name": "MAvatar_Advanced_BlackSwan_00_DOT",
                    "layer": 3,
                    "behavior_flags": ["STAT_DOT"],
                },
            },
            {"index": 11, "time": "2026-12-03 00:56:18.000", "event": "OnBattleEnd", "data": {}},
        ]
        with tempfile.TemporaryDirectory() as tmp:
            log_path = os.path.join(tmp, "battle_20261203_000001.jsonl")
            with open(log_path, "w", encoding="utf-8") as fh:
                for rec in records:
                    fh.write(json.dumps(rec, ensure_ascii=False) + "\n")
            meta = extract_log_metadata(log_path)

        enemy_name = meta.enemy_uid_map[100012]
        self.assertEqual(meta.v2_modifier_resists, ((12.34, "", enemy_name),))
        self.assertEqual(len(meta.v2_modifier_events), 3)
        self.assertTrue(all(ev[1] == "" for ev in meta.v2_modifier_events))
        self.assertEqual(
            [(ev[3], ev[4], ev[5]) for ev in meta.v2_modifier_events],
            [
                ("MAvatar_Advanced_BlackSwan_00_DOT", 1, False),
                ("MAvatar_Advanced_BlackSwan_00_DOT", 2, True),
                ("MAvatar_Advanced_BlackSwan_00_DOT", 3, False),
            ],
        )

    def test_v2_profile_inference_and_overworld_initial_sp(self) -> None:
        variant_records = [
            {
                "index": 1,
                "time": "2026-12-03 00:00:00.000",
                "event": "OnSetBattleLineup",
                "data": {
                    "avatars": [
                        {"id": 1512, "name": "知更鸟•晴歌"},
                        {"id": 1403, "name": "缇宝"},
                        {"id": 1501, "name": "火花"},
                        {"id": 1217, "name": "藿藿"},
                    ],
                    "maze_buff_ids": [],
                    "seq": 1,
                },
            },
            {
                "index": 2,
                "time": "2026-12-03 00:00:00.100",
                "event": "OnBattleBegin",
                "data": {
                    "schema_version": 2,
                    "stage_id": 1052096,
                    "max_waves": 1,
                    "max_cycles": 0,
                    "maze_buff_ids": [],
                    "seq": 2,
                    "team": [
                        {
                            "slot": 0,
                            "uid": 1512,
                            "name": "知更鸟•晴歌",
                            "light_cone_id": 23052,
                            "light_cone_rank": 1,
                            "rank": 0,
                            "initial_sp": 70.0,
                        },
                        {
                            "slot": 1,
                            "uid": 1403,
                            "name": "缇宝",
                            "light_cone_id": 23038,
                            "light_cone_rank": 5,
                            "rank": 6,
                            "initial_sp": 120.0,
                            "extra_stats": {
                                "BaseHP": 2317.896,
                                "HPDelta": 743.703795,
                                "DefenceDelta": 55.039019,
                                "SpeedDelta": 2.0,
                            },
                        },
                        {
                            "slot": 2,
                            "uid": 1501,
                            "name": "火花",
                            "light_cone_id": 23053,
                            "light_cone_rank": 1,
                            "rank": 2,
                            "initial_sp": 0.0,
                            "extra_stats": {
                                "SPRatioBase": 0.244394015,
                                "SpeedDelta": 50.932,
                            },
                        },
                        {
                            "slot": 3,
                            "uid": 1217,
                            "name": "藿藿",
                            "light_cone_id": 21021,
                            "light_cone_rank": 5,
                            "rank": 1,
                            "initial_sp": 108.6888,
                        },
                    ],
                },
            },
            {"index": 3, "time": "2026-12-03 00:00:01.000", "event": "OnBattleEnd", "data": {}},
        ]
        canonical_records = [dict(variant_records[0]), json.loads(json.dumps(variant_records[1])), dict(variant_records[2])]
        canonical_records[1]["data"]["team"][0].update({"light_cone_id": 24005, "light_cone_rank": 5})
        canonical_records[1]["data"]["team"][1]["extra_stats"] = {
            "BaseHP": 2317.896,
            "HPDelta": 786.041345,
            "DefenceDelta": 35.987019,
            "SpeedDelta": 4.6,
        }
        canonical_records[1]["data"]["team"][2]["extra_stats"] = {
            "SPRatioBase": 0.0,
            "SpeedDelta": 44.704,
        }
        db = CharacterDB().load(DEFAULT_CHAR_DB_PATH)
        with tempfile.TemporaryDirectory() as tmp:
            p_var = os.path.join(tmp, "battle_20261203_000002.jsonl")
            p_can = os.path.join(tmp, "battle_20261203_000003.jsonl")
            for p, recs in ((p_var, variant_records), (p_can, canonical_records)):
                with open(p, "w", encoding="utf-8") as fh:
                    for rec in recs:
                        fh.write(json.dumps(rec, ensure_ascii=False) + "\n")
            meta_var = extract_log_metadata(p_var, db=db)
            meta_can = extract_log_metadata(p_can, db=db)

        self.assertEqual(
            meta_var.team_names,
            ["知更鸟•晴歌_爱如此刻永恒", "缇宝_旧", "火花_魔术师翁瓦克", "藿藿"],
        )
        self.assertEqual(
            meta_can.team_names,
            ["知更鸟•晴歌", "缇宝", "火花", "藿藿"],
        )
        self.assertEqual(meta_var.technique_users_from_log, ())
        self.assertEqual(
            meta_var.v2_pre_tech_initial_energies,
            {1512: 70.0, 1403: 120.0, 1501: 0.0, 1217: 108.6888},
        )


class TestMetadataPostProcessors(unittest.TestCase):
    def test_reconstruct_shielded_aha_damages_ratio_and_fallback(self) -> None:
        enemy_uid_map = {101: "A_1", 102: "A_2", 201: "B_1"}
        turns = [
            AhaTurnRecord(
                av=10.0,
                enemy_damages=[(101, 2000.0), (201, 1000.0)],
                ally_chip_hits=["爻光"],
                ally_sp_gain_counts={},
                lethal_enemy_uids=set(),
            ),
            AhaTurnRecord(
                av=20.0,
                enemy_damages=[(102, 0.0), (201, 1500.0)],
                ally_chip_hits=["爻光"],
                ally_sp_gain_counts={},
                lethal_enemy_uids=set(),
            ),
            AhaTurnRecord(
                av=30.0,
                enemy_damages=[(201, 0.0)],
                ally_chip_hits=["爻光"],
                ally_sp_gain_counts={},
                lethal_enemy_uids=set(),
            ),
        ]
        reconstruct_shielded_aha_damages(turns, enemy_uid_map)
        self.assertIn(102, turns[1].shielded_enemy_uids)
        self.assertAlmostEqual(dict(turns[1].enemy_damages)[102], 3000.0, places=3)
        self.assertIn(201, turns[2].shielded_enemy_uids)
        self.assertAlmostEqual(dict(turns[2].enemy_damages)[201], 1500.0, places=3)

    def test_resolve_player_and_servant_targets_single_and_aoe_primary(self) -> None:
        class _DummyMonster:
            def __init__(self, monster_id: int, name: str) -> None:
                self.monster_id = monster_id
                self.name = name

        class _DummyWave:
            def __init__(self) -> None:
                self.monsters = [_DummyMonster(8003060, "伪装体")]

        class _DummyStageSpec:
            waves = [_DummyWave()]

        enemy_uid_map = {101: "伪装体", 201: "金人", 202: "黑潮"}
        records = [
            PlayerAttackRecord(
                atk_key=(12.34, "记忆主"),
                is_servant=True,
                skill_id=1141301,
                skill_type="Servant",
                primary_dmg_hits=1,
                hit_euids=[101, 201],
                dmg_confirmed_euids=[101, 201],
                hit_dmgs={101: 999.0, 201: 5000.0},
                sp_euids=[201],
            ),
            PlayerAttackRecord(
                atk_key=(23.45, "长夜月"),
                is_servant=True,
                skill_id=1141307,
                skill_type="Servant",
                primary_dmg_hits=1,
                hit_euids=[201, 202],
                dmg_confirmed_euids=[201, 202],
                hit_dmgs={201: 4200.0, 202: 1800.0},
                sp_euids=[],
                v2_selected_euid=201,
            ),
            PlayerAttackRecord(
                atk_key=(25.00, "长夜月"),
                is_servant=True,
                skill_id=1141307,
                skill_type="Servant",
                primary_dmg_hits=1,
                hit_euids=[201, 202],
                dmg_confirmed_euids=[201, 202],
                hit_dmgs={201: 4200.0, 202: 1800.0},
                sp_euids=[],
            ),
            PlayerAttackRecord(
                atk_key=(34.56, "星期日"),
                is_servant=False,
                skill_id=131301,
                skill_type="Normal",
                primary_dmg_hits=1,
                hit_euids=[202],
                dmg_confirmed_euids=[202],
                hit_dmgs={202: 1200.0},
                sp_euids=[],
            ),
        ]
        p_tgts, s_tgts = resolve_player_and_servant_targets(records, enemy_uid_map, _DummyStageSpec())
        self.assertEqual(p_tgts[(34.56, "星期日")], ["黑潮"])
        self.assertEqual(s_tgts[(12.34, "记忆主")], ["金人"])
        self.assertEqual(s_tgts[(23.45, "长夜月")], ["金人"])
        self.assertNotIn((25.00, "长夜月"), s_tgts)

    def test_resolve_team_roster_slot_ordering_and_override(self) -> None:
        db = CharacterDB().load(DEFAULT_CHAR_DB_PATH)
        uids_ord, names_ord = resolve_team_roster(
            db,
            seen_uids=[1407, 1409],
            inferred_slot_uids=[],
            aoe_heal_slot_uids=[1409, 1407],
            team_override=None,
        )
        self.assertEqual(uids_ord, [1409, 1407])
        self.assertEqual(names_ord[0], "风堇")

        uids_ov, names_ov = resolve_team_roster(
            db,
            seen_uids=[1407, 1409],
            inferred_slot_uids=[1409, 1407],
            aoe_heal_slot_uids=[],
            team_override=["长夜月", "风堇"],
        )
        self.assertEqual(names_ov, ["长夜月", "风堇"])
        self.assertEqual(len(uids_ov), 2)

        uids_plain, _names_plain = resolve_team_roster(
            db,
            seen_uids=[1407, 1409],
            inferred_slot_uids=[],
            aoe_heal_slot_uids=[],
            team_override=None,
        )
        self.assertEqual(uids_plain, [1407, 1409])

    def test_de_id_skill_target_info_and_generic_trackers(self) -> None:
        db = CharacterDB().load(DEFAULT_CHAR_DB_PATH)
        self.assertEqual(_get_avatar_skill_target_info(0), ("", ""))
        self.assertEqual(_get_avatar_skill_target_info(140902), ("AllTeamMember", ""))
        self.assertEqual(_get_avatar_skill_target_info(140903), ("AllTeamMember", ""))
        self.assertEqual(_get_avatar_skill_target_info(121702), ("FriendSelect", "TargetAdjoinEntity"))
        self.assertEqual(_get_avatar_skill_target_info(121703), ("AllTeamMember", ""))
        self.assertEqual(_get_avatar_skill_target_info(151203), ("FriendSelect", ""))

        roster_tracker = RosterAndSpawnTracker()
        roster_tracker.on_player_use_skill(1409, 140902)
        self.assertTrue(roster_tracker.in_aoe_heal_window)
        roster_tracker.on_player_use_skill(1217, 121702)
        self.assertFalse(roster_tracker.in_aoe_heal_window)

        tracker = PlayerTargetTracker()
        tracker.pending_tie_highest_hp_euid = 2002
        tracker.on_damage(
            {"attacker": {"team": "Player", "uid": 1307}, "type": "Additional", "damage": 100.0},
            cur_av=50.0,
        )
        self.assertIn((50.0, 1307, 2002), tracker.enemy_retarget_picks)
        self.assertIsNone(tracker.pending_tie_highest_hp_euid)

        tracker.on_player_use_skill(60.0, 1512, "知更鸟•晴歌", "Ultra", 151203)
        tracker.on_player_stat_change_ult(1307, "CurrentSP", 10.0, db)
        self.assertEqual(tracker.pending_ally_ult_sp_fallback, "黑天鹅")

        tracker.on_player_use_skill(70.0, 1217, "藿藿", "Ultra", 121703)
        tracker.on_player_stat_change_ult(1307, "CurrentSP", 24.0, db)
        self.assertIsNone(tracker.pending_ally_ult_sp_fallback)

    def test_blast_skill_ignores_foreign_aoe_with_break_hitch_but_keeps_foreign_bounce(self) -> None:
        tracker = PlayerTargetTracker()
        alive_hp = {100110: 50000.0, 100112: 50000.0, 100114: 50000.0, 100116: 50000.0, 100118: 50000.0}
        pri_targets = [100114, 100112, 100116]
        tracker.on_player_use_skill(39.66, 1501, "火花", "Normal", 150108)
        for idx, tgt_uid in enumerate(pri_targets):
            tracker.on_damage(
                {
                    "attacker": {"team": "Player", "uid": 1501},
                    "target": {"team": "Enemy", "uid": tgt_uid},
                    "type": "Basic",
                    "damage": 1000.0,
                    "ability_name": "Avatar_Sparxie_00_Skill11_Phase02",
                    "action_id": 10,
                },
                cur_av=39.66,
                t_ms=1000.0 + idx,
                last_enemy_hp=alive_hp,
            )
        for idx, tgt_uid in enumerate(pri_targets):
            tracker.on_damage(
                {
                    "attacker": {"team": "Player", "uid": 1501},
                    "target": {"team": "Enemy", "uid": tgt_uid},
                    "type": "Elation",
                    "damage": 2000.0,
                    "ability_name": "Avatar_Sparxie_00_Skill11_Phase02",
                    "action_id": 10,
                },
                cur_av=39.66,
                t_ms=1010.0 + idx,
                last_enemy_hp=alive_hp,
            )
        for idx, tgt_uid in enumerate((100114, 100116)):
            tracker.on_damage(
                {
                    "attacker": {"team": "Player", "uid": 1501},
                    "target": {"team": "Enemy", "uid": tgt_uid},
                    "type": "Elation",
                    "damage": 1500.0,
                    "ability_name": "Avatar_Sparxie_00_Skill11_Phase02",
                    "action_id": 10,
                },
                cur_av=39.66,
                t_ms=1040.0 + idx * 25.0,
                last_enemy_hp=alive_hp,
            )
        # Foreign attacker pure-deterministic AoE waves (even with intervening Break hitch) -> ignored via AST
        for idx, tgt_uid in enumerate((100110, 100112, 100114, 100116, 100118)):
            tracker.on_damage(
                {
                    "attacker": {"team": "Player", "uid": 1506},
                    "target": {"team": "Enemy", "uid": tgt_uid},
                    "type": "Elation",
                    "damage": 3000.0,
                    "ability_name": "Avatar_SilverWolf999_00_Item1_Phase02",
                    "action_id": 11,
                },
                cur_av=39.66,
                t_ms=1200.0 + idx * 2.0,
                last_enemy_hp=alive_hp,
            )
        wave2_order = [100114, 100112, 100116, 100110, 100118]
        wave2_ts = [1500.0, 1501.0, 1503.0, 1509.0, 1511.0]
        for idx, (tgt_uid, hit_ts) in enumerate(zip(wave2_order, wave2_ts)):
            if idx == 3:
                tracker.on_damage(
                    {
                        "attacker": {"team": "Player", "uid": 1506},
                        "target": {"team": "Enemy", "uid": tgt_uid},
                        "type": "Break",
                        "damage": 500.0,
                        "ability_name": "Avatar_SilverWolf999_00_Item1_Phase02",
                        "action_id": 11,
                    },
                    cur_av=39.66,
                    t_ms=1506.0,
                    last_enemy_hp=alive_hp,
                )
            tracker.on_damage(
                {
                    "attacker": {"team": "Player", "uid": 1506},
                    "target": {"team": "Enemy", "uid": tgt_uid},
                    "type": "Elation",
                    "damage": 3000.0,
                    "ability_name": "Avatar_SilverWolf999_00_Item1_Phase02",
                    "action_id": 11,
                },
                cur_av=39.66,
                t_ms=hit_ts,
                last_enemy_hp=alive_hp,
            )
        tracker.flush_pending_player_atk()
        self.assertEqual(
            tracker.enemy_retarget_picks,
            [(39.66, 1501, 100114), (39.66, 1501, 100116)],
        )

        # Foreign 2-hit random bounce -> kept via pure_random AST
        tracker2 = PlayerTargetTracker()
        two_hp = {2001: 5000.0, 2002: 5000.0}
        tracker2.on_player_use_skill(40.0, 1501, "火花", "Normal", 150108)
        for idx, tgt_uid in enumerate((2001, 2002)):
            tracker2.on_damage(
                {
                    "attacker": {"team": "Player", "uid": 1506},
                    "target": {"team": "Enemy", "uid": tgt_uid},
                    "type": "Elation",
                    "damage": 2000.0,
                    "ability_name": "Avatar_SilverWolf999_00_Skill41_Phase02",
                    "action_id": 12,
                },
                cur_av=40.0,
                t_ms=2000.0 + idx * 30.0,
                last_enemy_hp=two_hp,
            )
        tracker2.flush_pending_player_atk()
        self.assertEqual(
            tracker2.enemy_retarget_picks,
            [(40.0, 1506, 2001), (40.0, 1506, 2002)],
        )


class TestV2PreBattleAndRelicSets(unittest.TestCase):
    def test_synthetic_v2_pre_battle_relic_sets_and_profile_match(self) -> None:
        from simulator.vm.reconcile.metadata import _match_v2_team_profile

        records = [
            {
                "index": 1,
                "time": "2026-12-06 00:00:00.000",
                "event": "OnSetBattleLineup",
                "data": {
                    "avatars": [
                        {"id": 1310, "name": "流萤"},
                        {"id": 1501, "name": "火花"},
                    ],
                    "enhanced_ids": {"1310": 1},
                    "maze_buff_ids": [],
                    "team_pre_battle": [
                        {
                            "slot": 0,
                            "uid": 1310,
                            "name": "流萤",
                            "level": 80,
                            "promotion": 6,
                            "rank": 2,
                            "enhanced_id": 1,
                            "light_cone_id": 23025,
                            "light_cone_rank": 1,
                            "panel_stats": {
                                "MaxHP": 3209.1,
                                "Attack": 2475.9,
                                "Defence": 1495.7,
                                "Speed": 162.172,
                                "CurrentSP": 120.0,
                                "MaxSP": 240.0,
                            },
                            "relic_sets": [
                                {
                                    "set_id": 119,
                                    "count": 4,
                                    "effects": [{"set_id": 119, "require_num": 4}],
                                },
                                {"set_id": 316, "count": 2},
                            ],
                        },
                        {
                            "slot": 1,
                            "uid": 1501,
                            "name": "火花",
                            "level": 80,
                            "promotion": 6,
                            "rank": 2,
                            "light_cone_id": 23053,
                            "light_cone_rank": 1,
                            "panel_stats": {
                                "MaxHP": 3233.0,
                                "Attack": 2177.0,
                                "Defence": 1053.0,
                                "Speed": 164.352,
                                "MaxSP": 160.0,
                            },
                            "relic_sets": [
                                {
                                    "set_id": 130,
                                    "count": 4,
                                    "effects": [{"set_id": 130, "require_num": 4}],
                                },
                                {"set_id": 308, "count": 2},
                            ],
                        },
                    ],
                },
            },
            {
                "index": 2,
                "time": "2026-12-06 00:00:00.100",
                "event": "OnBattleBegin",
                "data": {
                    "schema_version": 2,
                    "stage_id": 1052096,
                    "max_waves": 1,
                    "max_cycles": 0,
                    "maze_buff_ids": [],
                    "team": [
                        {
                            "slot": 0,
                            "uid": 1310,
                            "name": "流萤",
                            "rank": 2,
                            "light_cone_id": 23025,
                            "light_cone_rank": 1,
                            "initial_sp": 130.0,
                        },
                        {
                            "slot": 1,
                            "uid": 1501,
                            "name": "火花",
                            "rank": 2,
                            "light_cone_id": 23053,
                            "light_cone_rank": 1,
                            "initial_sp": 80.0,
                        },
                    ],
                    "pre_battle_team": [
                        {
                            "slot": 0,
                            "uid": 1310,
                            "name": "流萤",
                            "level": 80,
                            "promotion": 6,
                            "rank": 2,
                            "enhanced_id": 1,
                            "light_cone_id": 23025,
                            "light_cone_rank": 1,
                            "panel_stats": {
                                "MaxHP": 3209.1,
                                "Attack": 2475.9,
                                "Defence": 1495.7,
                                "Speed": 162.172,
                                "CurrentSP": 120.0,
                                "MaxSP": 240.0,
                            },
                            "relic_sets": [
                                {
                                    "set_id": 119,
                                    "count": 4,
                                    "effects": [{"set_id": 119, "require_num": 4}],
                                },
                                {"set_id": 316, "count": 2},
                            ],
                        },
                        {
                            "slot": 1,
                            "uid": 1501,
                            "name": "火花",
                            "level": 80,
                            "promotion": 6,
                            "rank": 2,
                            "light_cone_id": 23053,
                            "light_cone_rank": 1,
                            "panel_stats": {
                                "MaxHP": 3233.0,
                                "Attack": 2177.0,
                                "Defence": 1053.0,
                                "Speed": 164.352,
                                "MaxSP": 160.0,
                            },
                            "relic_sets": [
                                {
                                    "set_id": 130,
                                    "count": 4,
                                    "effects": [{"set_id": 130, "require_num": 4}],
                                },
                                {"set_id": 308, "count": 2},
                            ],
                        },
                    ],
                },
            },
            {"index": 3, "time": "2026-12-06 00:00:01.000", "event": "OnBattleEnd", "data": {}},
        ]
        with tempfile.TemporaryDirectory() as tmp:
            log_path = os.path.join(tmp, "battle_20261206_000001.jsonl")
            with open(log_path, "w", encoding="utf-8") as fh:
                for rec in records:
                    fh.write(json.dumps(rec, ensure_ascii=False) + "\n")
            db = CharacterDB().load(DEFAULT_CHAR_DB_PATH)
            meta = extract_log_metadata(log_path, db=db)

        self.assertEqual(len(meta.v2_pre_battle_team), 2)
        self.assertEqual(meta.team_names, ["流萤", "火花_魔术师翁瓦克"])
        self.assertIn(1310, meta.enhanced_avatars)
        self.assertEqual(
            meta.v2_relic_sets_by_uid,
            {
                1310: [(119, 4), (316, 2)],
                1501: [(130, 4), (308, 2)],
            },
        )
        self.assertEqual(meta.v2_pre_tech_initial_energies, {1310: 120.0, 1501: 0.0})

        # Direct _match_v2_team_profile distinguishes variant purely by relic_sets
        matched = _match_v2_team_profile(
            {"uid": 1501, "rank": 2, "light_cone_id": 23053, "light_cone_rank": 1},
            db,
            pre_battle={
                "uid": 1501,
                "relic_sets": [{"set_id": 130, "count": 4}, {"set_id": 308, "count": 2}],
            },
        )
        self.assertEqual(matched, "火花_魔术师翁瓦克")

    def test_apply_pre_battle_panel_and_db_missing_entity(self) -> None:
        from simulator.vm.factory import apply_pre_battle_panel, build_vm_entity

        db = CharacterDB().load(DEFAULT_CHAR_DB_PATH)
        pb_1225 = {
            "uid": 1225,
            "level": 80,
            "promotion": 6,
            "rank": 2,
            "light_cone_id": 24003,
            "light_cone_rank": 5,
            "panel_stats": {
                "BaseHP": 2183.832,
                "BaseAttack": 1111.32,
                "BaseDefence": 954.765,
                "BaseSpeed": 102.0,
                "MaxHP": 5066.62,
                "CurrentHP": 5066.62,
                "Attack": 1689.76,
                "Defence": 1153.24,
                "Speed": 176.452,
                "CriticalChance": 0.21848,
                "CriticalDamage": 0.5648,
                "BreakDamageAddedRatio": 1.34632,
                "SPRatio": 1.194394,
                "StatusProbability": 0.0432,
                "StatusResistance": 0.108,
            },
            "relic_sets": [
                {"set_id": 110, "count": 4, "effects": [{"set_id": 110, "require_num": 4}]},
                {"set_id": 316, "count": 2, "effects": [{"set_id": 316, "require_num": 2}]},
            ],
        }
        ent_db = build_vm_entity(1225, db=db, pre_battle_panel=pb_1225)
        ent_db.base_elem_dmg_boost = 0.3888
        ent_db.base_dmg_boost = 0.10
        ent_db.base_outgoing_healing = 0.3456
        apply_pre_battle_panel(ent_db, pb_1225)
        self.assertAlmostEqual(ent_db.base_max_hp, 5066.62, places=3)
        self.assertAlmostEqual(ent_db.base_speed, 176.452, places=3)
        self.assertAlmostEqual(ent_db.base_break_effect, 1.34632, places=5)
        self.assertAlmostEqual(ent_db.base_elem_dmg_boost, 0.0, places=6)
        self.assertAlmostEqual(ent_db.base_dmg_boost, 0.0, places=6)
        self.assertAlmostEqual(ent_db.base_outgoing_healing, 0.0, places=6)
        self.assertEqual([(h.set_id, h.pieces) for h in ent_db.relic_handlers], [(110, 4), (316, 2)])
        self.assertEqual(ent_db.light_cone.equip_id, 24003)
        self.assertEqual(ent_db.light_cone.superimposition, 5)

        empty_db = CharacterDB()
        pb_1321 = {
            "uid": 1321,
            "level": 80,
            "promotion": 6,
            "rank": 0,
            "light_cone_id": 23043,
            "light_cone_rank": 1,
            "panel_stats": {
                "BaseHP": 2039.184,
                "BaseAttack": 1261.26,
                "BaseDefence": 1135.575,
                "BaseSpeed": 96.0,
                "MaxHP": 3740.02,
                "CurrentHP": 3740.02,
                "Attack": 2304.47,
                "Defence": 1490.28,
                "Speed": 174.372,
                "CriticalChance": 0.10508,
                "CriticalDamage": 0.55184,
                "BreakDamageAddedRatio": 1.356,
                "SPRatio": 1.194394,
                "StatusResistance": 0.33984,
            },
            "relic_sets": [
                {"set_id": 119, "count": 4, "effects": [{"set_id": 119, "require_num": 4}]},
                {"set_id": 316, "count": 2, "effects": [{"set_id": 316, "require_num": 2}]},
            ],
        }
        ent_missing = build_vm_entity(1321, db=empty_db, pre_battle_panel=pb_1321)
        self.assertEqual(ent_missing.name, "UID_1321")
        self.assertEqual(ent_missing.avatar_id, 1321)
        self.assertEqual(ent_missing.element, "Fire")
        self.assertAlmostEqual(ent_missing.base_max_hp, 3740.02, places=3)
        self.assertAlmostEqual(ent_missing.base_speed, 174.372, places=3)
        self.assertEqual([(h.set_id, h.pieces) for h in ent_missing.relic_handlers], [(119, 4), (316, 2)])
        self.assertEqual(ent_missing.light_cone.equip_id, 23043)

    def test_real_log_024926_pre_battle_and_relics_metadata(self) -> None:
        log_path = os.path.join(ROOT_DIR, "battle_logs", "battle_20261206_024926.jsonl")
        if not os.path.exists(log_path):
            self.skipTest(f"Missing live log: {log_path}")
        meta = extract_log_metadata(log_path)
        self.assertEqual(len(meta.v2_pre_battle_team), 4)
        self.assertIn(1310, meta.enhanced_avatars)
        self.assertEqual(
            meta.v2_relic_sets_by_uid,
            {
                1225: [(110, 4), (316, 2)],
                1310: [(119, 4), (316, 2)],
                1321: [(119, 4), (316, 2)],
                1506: [(129, 4), (325, 2)],
            },
        )

    def test_real_log_155925_reconcile_without_char_db(self) -> None:
        import json
        from simulator.db.character_db import CharacterDB
        from simulator.golden.parser import parse_golden_jsonl
        from simulator.vm.reconcile.runner import reconcile_log

        log_path = os.path.join(ROOT_DIR, "battle_logs", "battle_20261114_155925.jsonl")
        if not os.path.exists(log_path):
            self.skipTest(f"Missing live log: {log_path}")
        rep = reconcile_log(log_path, db=CharacterDB(), force_data_driven=True)
        self.assertGreater(rep.turn_total, 0)
        self.assertEqual(rep.turn_matched, rep.turn_total)
        self.assertEqual(rep.ult_matched, rep.ult_total)
        self.assertEqual(rep.forced_or_failed, 0)
        self.assertEqual(rep.sp_granted, 0)
        self.assertEqual(rep.memoria_granted, 0.0)
        self.assertEqual(rep.presence_grants, 0)
        self.assertEqual(rep.enemy_hit_mismatches, [])
        self.assertLess(rep.max_turn_err, 1e-6)
        self.assertLess(rep.total_err, 1e-6)
        self.assertEqual(list(rep.meta.team_names), ["风堇", "长夜月"])

        with open(log_path, encoding="utf-8") as f:
            first_obj = json.loads(f.readline())
        self.assertEqual(first_obj.get("event"), "OnSetBattleLineup")
        lineup_data = first_obj.get("data") or {}
        self.assertNotIn("relics_by_avatar", lineup_data)
        tpb = lineup_data.get("team_pre_battle") or []
        self.assertEqual(len(tpb), 2)
        for pb in tpb:
            ps = pb.get("panel_stats") or {}
            self.assertIn("AggroBase", ps)
            for tot_k, base_k, r_k, d_k in (
                ("MaxHP", "BaseHP", "HPAddedRatio", "HPDelta"),
                ("Attack", "BaseAttack", "AttackAddedRatio", "AttackDelta"),
                ("Defence", "BaseDefence", "DefenceAddedRatio", "DefenceDelta"),
                ("Speed", "BaseSpeed", "SpeedAddedRatio", "SpeedDelta"),
            ):
                calc = float(ps[base_k]) * (1.0 + float(ps.get(r_k, 0.0))) + float(ps.get(d_k, 0.0))
                self.assertAlmostEqual(calc, float(ps[tot_k]), delta=1e-6)

        seq = parse_golden_jsonl(log_path)
        all_skills = [sk for t in seq.turns for sk in t.skills]
        all_dmgs = [d for t in seq.turns for d in t.damages]
        self.assertGreater(len(all_skills), 0)
        self.assertGreater(len(all_dmgs), 0)
        self.assertTrue(all(sk.action_id is not None and sk.action_id > 0 for sk in all_skills))
        self.assertTrue(
            all(
                bool(d.ability_name)
                and d.action_id is not None
                and d.action_id > 0
                and d.attack_id is not None
                and d.attack_id > 0
                and d.hit_id is not None
                and d.hit_id > 0
                for d in all_dmgs
            )
        )

    def test_custom_non_db_avatar_name_from_lineup(self) -> None:
        import json
        import tempfile
        from simulator.db.character_db import CharacterDB
        from simulator.golden.parser import extract_decisions, extract_timeline, parse_golden_jsonl

        events = [
            {
                "index": 1,
                "event": "OnSetBattleLineup",
                "data": {"avatars": [{"id": 8006, "name": "自定义开拓者"}], "maze_buff_ids": [], "seq": 1},
            },
            {
                "index": 2,
                "event": "OnInitializeEnemy",
                "data": {
                    "enemy": {
                        "id": 402302001,
                        "name": "月夜天马",
                        "uid": 100009,
                        "base_stats": {
                            "properties": {
                                "ActionDelay": 75.7575,
                                "Attack": 625.5,
                                "CurrentHP": 1000000.0,
                                "CurrentStance": 480.0,
                                "Defence": 1150.0,
                                "Level": 95.0,
                                "MaxHP": 1000000.0,
                                "MaxStance": 480.0,
                                "Speed": 132.0,
                            }
                        },
                    },
                    "monster_id": 402302001,
                    "wave": 0,
                    "slot": 0,
                    "seq": 2,
                },
            },
            {
                "index": 3,
                "event": "OnBattleBegin",
                "data": {
                    "max_cycles": 45,
                    "max_waves": 1,
                    "stage_id": 30126122,
                    "schema_version": 2,
                    "maze_buff_ids": [],
                    "pre_battle_team": [
                        {
                            "slot": 0,
                            "uid": 8006,
                            "name": "自定义开拓者",
                            "level": 80,
                            "promotion": 6,
                            "rank": 6,
                            "max_hp": 3000.0,
                            "attack": 2000.0,
                            "defence": 1000.0,
                            "speed": 120.0,
                            "crit_rate": 0.5,
                            "crit_dmg": 1.0,
                            "break_effect": 0.0,
                            "effect_hit_rate": 0.0,
                            "effect_res": 0.0,
                            "energy_regen_rate": 1.0,
                            "outgoing_healing": 0.0,
                            "elation": 0.0,
                            "panel_stats": {
                                "MaxHP": 3000.0,
                                "CurrentHP": 3000.0,
                                "Attack": 2000.0,
                                "Defence": 1000.0,
                                "Speed": 120.0,
                                "MaxSP": 160.0,
                                "CurrentSP": 80.0,
                            },
                        }
                    ],
                    "team": [
                        {
                            "slot": 0,
                            "uid": 8006,
                            "name": "自定义开拓者",
                            "level": 80,
                            "promotion": 6,
                            "rank": 6,
                            "initial_sp": 80.0,
                            "max_sp": 160.0,
                            "max_hp": 3000.0,
                            "attack": 2000.0,
                            "defence": 1000.0,
                            "speed": 120.0,
                            "crit_rate": 0.5,
                            "crit_dmg": 1.0,
                            "panel_stats": {
                                "MaxHP": 3000.0,
                                "CurrentHP": 3000.0,
                                "Attack": 2000.0,
                                "Defence": 1000.0,
                                "Speed": 120.0,
                                "MaxSP": 160.0,
                                "CurrentSP": 80.0,
                            },
                        }
                    ],
                    "seq": 3,
                },
            },
            {
                "index": 4,
                "event": "OnTurnBegin",
                "data": {"action_value": 0.0, "turn_owner": {"team": "Player", "uid": 8006}, "seq": 4},
            },
            {
                "index": 5,
                "event": "OnUseSkill",
                "data": {
                    "avatar": {"team": "Player", "uid": 8006},
                    "skill": {"name": "自定义普攻", "skill_config_id": 800601, "type": "Normal"},
                    "selected_target": {"uid": 100009, "team": "Enemy", "name": "月夜天马"},
                    "seq": 5,
                },
            },
            {
                "index": 6,
                "event": "OnDamage",
                "data": {
                    "attacker": {"team": "Player", "uid": 8006},
                    "damage": 1234.5,
                    "overkill_damage": 0.0,
                    "type": "Normal",
                    "is_crit": False,
                    "target": {"uid": 100009, "team": "Enemy", "name": "月夜天马", "entity_type": "Monster"},
                    "attacker_detail": {"entity_type": "Avatar"},
                    "damage_element": "Ice",
                    "formula_type": "ByAttack",
                    "skill_effect": "SingleAttack",
                    "hp_initial": 1000000.0,
                    "hp_final": 998765.5,
                    "seq": 6,
                },
            },
            {
                "index": 7,
                "event": "OnTurnEnd",
                "data": {"action_value": 0.0, "turn_owner": {"team": "Player", "uid": 8006}, "seq": 7},
            },
            {"index": 8, "event": "OnBattleEnd", "data": {"action_value": 10.0, "seq": 8}},
        ]

        with tempfile.NamedTemporaryFile("w", encoding="utf-8", suffix=".jsonl", delete=False) as tf:
            for item in events:
                tf.write(json.dumps(item, ensure_ascii=False) + "\n")
            tmp_path = tf.name

        try:
            seq = parse_golden_jsonl(tmp_path)
            tl = extract_timeline(tmp_path)
            decs = extract_decisions(tmp_path)
            meta = extract_log_metadata(tmp_path, db=CharacterDB())

            self.assertEqual(seq.avatar_names.get(8006), "自定义开拓者")
            self.assertEqual(len(seq.turns), 1)
            self.assertEqual(seq.turns[0].owner, "自定义开拓者")
            self.assertEqual([d.attacker for d in seq.turns[0].damages], ["自定义开拓者"])
            self.assertEqual(len(tl), 1)
            self.assertEqual(tl[0].actor, "自定义开拓者")
            self.assertEqual([d.actor for d in decs], ["自定义开拓者"])
            self.assertEqual(list(meta.team_names), ["自定义开拓者"])
            self.assertEqual(meta.v2_avatar_names.get(8006), "自定义开拓者")
        finally:
            if os.path.exists(tmp_path):
                os.remove(tmp_path)

    def test_telemetry_reconstructor_matches_live_024926(self) -> None:
        import copy
        import json
        from scripts.backfill_v2_pre_battle import reconstruct_event_telemetry

        log_path = os.path.join(ROOT_DIR, "battle_logs", "battle_20261206_024926.jsonl")
        if not os.path.exists(log_path):
            self.skipTest(f"Missing live log: {log_path}")

        with open(log_path, encoding="utf-8") as f:
            orig_events = [json.loads(line) for line in f if line.strip()]

        stripped = copy.deepcopy(orig_events)
        for obj in stripped:
            data = obj.get("data")
            if not isinstance(data, dict):
                continue
            for key in ("action_id", "attack_id", "hit_id", "hit_depth", "parent_hit_id", "ability_use_id"):
                data.pop(key, None)

        reconstruct_event_telemetry(stripped, overwrite_telemetry=True)

        skill_total = 0
        skill_mismatch = 0
        dmg_total = 0
        aid_match = 0
        triple_match = 0
        nested_match = 0
        nested_total = 0
        mismatch_samples = []

        for orig, pred in zip(orig_events, stripped):
            ev = orig.get("event")
            od = orig.get("data") or {}
            pd = pred.get("data") or {}
            if ev == "OnUseSkill" and od.get("action_id") is not None:
                skill_total += 1
                if od.get("action_id") != pd.get("action_id"):
                    skill_mismatch += 1
            elif ev == "OnDamage":
                ev_index = int(orig.get("index") or 0)
                if ev_index in (173, 179):
                    # 024926 录制于 LevelEntity last_damage_action_id 修复部署前
                    continue
                dmg_total += 1
                o_aid = od.get("action_id")
                p_aid = pd.get("action_id")
                if o_aid == p_aid:
                    aid_match += 1
                o_triple = (o_aid, od.get("attack_id"), od.get("hit_id"))
                p_triple = (p_aid, pd.get("attack_id"), pd.get("hit_id"))
                if o_triple == p_triple:
                    triple_match += 1
                elif len(mismatch_samples) < 12:
                    mismatch_samples.append(
                        f"idx={ev_index} ab={od.get('ability_name')} mod={od.get('modifier_name')} "
                        f"orig={o_triple} depth={od.get('hit_depth')} parent={od.get('parent_hit_id')} "
                        f"pred={p_triple} p_depth={pd.get('hit_depth')} p_parent={pd.get('parent_hit_id')}"
                    )
                if od.get("hit_depth") or od.get("parent_hit_id"):
                    nested_total += 1
                    if (
                        od.get("hit_depth") == pd.get("hit_depth")
                        and od.get("parent_hit_id") == pd.get("parent_hit_id")
                    ):
                        nested_match += 1

        self.assertGreater(skill_total, 0)
        self.assertEqual(skill_mismatch, 0)
        self.assertGreater(dmg_total, 0)
        self.assertGreater(nested_total, 0)

        aid_rate = aid_match / dmg_total
        triple_rate = triple_match / dmg_total
        diag_msg = (
            f"skill={skill_total - skill_mismatch}/{skill_total} "
            f"action_id={aid_match}/{dmg_total} ({aid_rate:.2%}) "
            f"triple={triple_match}/{dmg_total} ({triple_rate:.2%}) "
            f"nested={nested_match}/{nested_total} "
            f"samples={mismatch_samples}"
        )
        self.assertGreaterEqual(aid_rate, 0.98, diag_msg)
        self.assertGreaterEqual(triple_rate, 0.95, diag_msg)
        self.assertEqual(nested_match, nested_total, diag_msg)

    def test_backfill_match_skips_non_damage_events(self) -> None:
        from scripts.backfill_v2_pre_battle import SimHitRecord, _match_log_damages_to_sim

        events = [
            {"index": 1, "event": "OnSetBattleLineup", "data": {"avatars": []}},
            {"index": 2, "event": "OnBattleBegin", "data": {"stage_id": 1}},
            {"index": 3, "event": "OnTurnBegin", "data": {"action_value": 10.0}},
            {
                "index": 4,
                "event": "OnDamage",
                "data": {
                    "attacker": {"team": "Player", "uid": 1001},
                    "attacker_detail": {"entity_type": "Avatar"},
                    "target": {"team": "Enemy", "uid": 2001},
                    "damage": 100.0,
                    "is_crit": True,
                    "type": "Normal",
                    "ability_name": "MAvatar_Test_Skill",
                },
            },
            {"index": 5, "event": "OnBattleEnd", "data": {}},
        ]
        sim_hits = [
            SimHitRecord(
                is_pre_battle=False,
                av=10.0,
                attacker_team="Player",
                attacker_uid=1001,
                attacker_is_servant=False,
                target_team="Enemy",
                target_uid=2001,
                damage=100.0,
                is_crit=True,
                damage_type="Normal",
                ability_name="MAvatar_Test_Skill",
                modifier_name="",
                sim_action_id=5,
                sim_wave_id=1,
            )
        ]
        used: set = set()
        parsed: dict = {}
        matched = _match_log_damages_to_sim(events, sim_hits, used_out=used, parsed_out=parsed)

        # 诊断列表只能包含 OnDamage 事件（OnBattleBegin/OnTurnBegin 不得混入）
        self.assertEqual(set(parsed), {3})
        self.assertEqual(set(matched), {3})
        self.assertEqual(used, {0})

    def test_backfill_match_pre_battle_pass2c_name_fallback(self) -> None:
        from scripts.backfill_v2_pre_battle import SimHitRecord, _match_log_damages_to_sim

        events = [
            {"index": 1, "event": "OnSetBattleLineup", "data": {"avatars": []}},
            {
                "index": 2,
                "event": "OnDamage",
                "data": {
                    "attacker": {"team": "Player", "uid": 1001},
                    "attacker_detail": {"entity_type": "Avatar"},
                    "target": {"team": "Enemy", "uid": 2001},
                    "damage": 100.0,
                    "is_crit": False,
                    "type": "Break",
                    "formula_type": "ByBreakDamage",
                    "ability_name": "MAvatar_Test_Break",
                },
            },
            {"index": 3, "event": "OnBattleBegin", "data": {"stage_id": 1}},
        ]
        # 两条候选：同名破韧伤害与不同名干扰项，数值都与日志不等，Pass 1/2a 均会拒绝；
        # Pass 2c 按“精确 5 元组 + 技能/修饰器名”兜底，名称匹配应压过暴击不一致。
        sim_hits = [
            SimHitRecord(
                is_pre_battle=True,
                av=0.0,
                attacker_team="Player",
                attacker_uid=1001,
                attacker_is_servant=False,
                target_team="Enemy",
                target_uid=2001,
                damage=80.0,
                is_crit=False,
                damage_type="Break",
                ability_name="MOther_Ability",
                modifier_name="MOther_Modifier",
                sim_action_id=1,
                sim_wave_id=1,
            ),
            SimHitRecord(
                is_pre_battle=True,
                av=0.0,
                attacker_team="Player",
                attacker_uid=1001,
                attacker_is_servant=False,
                target_team="Enemy",
                target_uid=2001,
                damage=50.0,
                is_crit=True,
                damage_type="Break",
                ability_name="MAvatar_Test_Break",
                modifier_name="MTest_Break",
                sim_action_id=1,
                sim_wave_id=1,
            ),
        ]
        used: set = set()
        parsed: dict = {}
        matched = _match_log_damages_to_sim(events, sim_hits, used_out=used, parsed_out=parsed)

        self.assertEqual(set(parsed), {1})
        self.assertIn(1, matched)
        self.assertEqual(matched[1].ability_name, "MAvatar_Test_Break")
        self.assertEqual(matched[1].modifier_name, "MTest_Break")

    def test_backfill_audit_reports_blank_fields(self) -> None:
        from scripts.backfill_v2_pre_battle import audit_backfilled_log

        events = [
            {
                "index": 1,
                "event": "OnSetBattleLineup",
                "data": {
                    "avatars": [],
                    "team_pre_battle": [{"uid": 1001}],
                    "relics_by_avatar": {"1001": []},
                },
            },
            {
                "index": 2,
                "event": "OnBattleBegin",
                "data": {
                    "pre_battle_team": [
                        {
                            "uid": 1001,
                            "panel_stats": {
                                "BaseHP": 1000.0,
                                "HPAddedRatio": 0.1,
                                "HPDelta": 50.0,
                                "MaxHP": 1150.0,
                                "AggroBase": 100.0,
                            },
                        }
                    ],
                    "team": [{"uid": 1001, "panel_stats": {}}],
                },
            },
            {
                "index": 3,
                "event": "OnDamage",
                "data": {
                    "attacker": {"team": "Player", "uid": 1001},
                    "target": {"team": "Enemy", "uid": 2001},
                    "damage": 10.0,
                    "type": "Normal",
                    "modifier_name": "MTest",
                },
            },
            {
                "index": 4,
                "event": "OnDamage",
                "data": {
                    "attacker": {"team": "Player", "uid": 1001},
                    "target": {"team": "Enemy", "uid": 2001},
                    "damage": 10.0,
                    "type": "Normal",
                    "ability_name": "MAbility",
                    "action_id": 1,
                    "attack_id": 1,
                    "hit_id": 1,
                },
            },
            {
                "index": 5,
                "event": "OnUseSkill",
                "data": {"skill": {"name": "", "skill_config_id": 0, "type": "Unknown"}},
            },
            {
                "index": 6,
                "event": "OnUseSkill",
                "data": {
                    "skill": {"name": "A", "skill_config_id": 1, "type": "Normal"},
                    "action_id": 3,
                },
            },
        ]
        res = audit_backfilled_log(events)

        self.assertEqual(res["lineup_pre_battle"], 1)
        self.assertTrue(res["lineup_has_relics_by_avatar"])
        self.assertEqual(res["onbb_pre_battle"], 1)
        self.assertEqual(res["onbb_aggro_ok"], 1)
        self.assertEqual(res["onbb_panel_ok"], 1)
        self.assertEqual(res["onbb_team_total"], 1)
        self.assertEqual(res["onbb_team_with_panel"], 1)
        self.assertEqual(res["dmg_total"], 2)
        self.assertEqual(res["dmg_ab_blank"], 1)
        self.assertEqual(res["dmg_telemetry_missing"], 1)
        self.assertEqual(res["skill_total"], 2)
        self.assertEqual(res["skill_action_missing"], 1)
        self.assertEqual(len(res["samples"]), 2)

    def test_backfilled_golden_logs_have_no_blank_combat_fields(self) -> None:
        from scripts.backfill_v2_pre_battle import audit_backfilled_log

        targets = (
            "battle_20261130_060208.jsonl",  # 30326041
            "battle_20261203_030952.jsonl",  # 30326042
            "battle_20261203_031656.jsonl",  # 30326043
            "battle_20261203_014306.jsonl",  # 1052106
        )
        for name in targets:
            with self.subTest(log=name):
                log_path = os.path.join(ROOT_DIR, "battle_logs", name)
                if not os.path.exists(log_path):
                    self.skipTest(f"Missing live log: {log_path}")
                with open(log_path, encoding="utf-8") as fh:
                    events = [json.loads(line) for line in fh if line.strip()]
                res = audit_backfilled_log(events)

                self.assertGreaterEqual(res["lineup_pre_battle"], 1)
                self.assertFalse(res["lineup_has_relics_by_avatar"])
                self.assertGreaterEqual(res["onbb_pre_battle"], 1)
                self.assertEqual(res["onbb_aggro_ok"], res["onbb_pre_battle"])
                self.assertEqual(res["onbb_panel_ok"], res["onbb_pre_battle"])
                self.assertEqual(res["onbb_team_with_panel"], res["onbb_team_total"])
                self.assertEqual(res["dmg_ab_blank"], 0)
                self.assertEqual(res["dmg_telemetry_missing"], 0)
                # 仅官方旧版发射器遗留的 cfg=0 空技能占位事件允许缺少 action_id
                placeholders = sum(
                    1
                    for obj in events
                    if obj.get("event") == "OnUseSkill"
                    and int((((obj.get("data") or {}).get("skill") or {}).get("skill_config_id")) or 0) <= 0
                )
                self.assertEqual(res["skill_action_missing"], placeholders)

    def test_reconcile_rejects_missing_pre_battle_panel(self) -> None:
        import tempfile
        from simulator.db.character_db import CharacterDB
        from simulator.vm.reconcile.runner import reconcile_log

        # 模拟旧版 dll 录制：只有 OnBattleBegin.team 快照，没有 team_pre_battle / pre_battle_team
        events = [
            {
                "index": 1,
                "event": "OnSetBattleLineup",
                "data": {"avatars": [{"id": 8006, "name": "旧版开拓者"}], "maze_buff_ids": [], "seq": 1},
            },
            {
                "index": 2,
                "event": "OnInitializeEnemy",
                "data": {
                    "enemy": {
                        "id": 402302001,
                        "name": "月夜天马",
                        "uid": 100009,
                        "base_stats": {
                            "properties": {
                                "ActionDelay": 75.7575,
                                "Attack": 625.5,
                                "CurrentHP": 1000000.0,
                                "CurrentStance": 480.0,
                                "Defence": 1150.0,
                                "Level": 95.0,
                                "MaxHP": 1000000.0,
                                "MaxStance": 480.0,
                                "Speed": 132.0,
                            }
                        },
                    },
                    "monster_id": 402302001,
                    "wave": 0,
                    "slot": 0,
                    "seq": 2,
                },
            },
            {
                "index": 3,
                "event": "OnBattleBegin",
                "data": {
                    "max_cycles": 3,
                    "max_waves": 1,
                    "stage_id": 30126122,
                    "schema_version": 2,
                    "maze_buff_ids": [],
                    "team": [
                        {
                            "slot": 0,
                            "uid": 8006,
                            "name": "旧版开拓者",
                            "level": 80,
                            "promotion": 6,
                            "rank": 6,
                            "light_cone_id": 0,
                            "light_cone_rank": 1,
                            "initial_sp": 80.0,
                            "max_sp": 160.0,
                            "max_hp": 3000.0,
                            "attack": 2000.0,
                            "defence": 1000.0,
                            "speed": 120.0,
                            "crit_rate": 0.5,
                            "crit_dmg": 1.0,
                        }
                    ],
                    "seq": 3,
                },
            },
            {"index": 4, "event": "OnBattleEnd", "data": {"action_value": 10.0, "seq": 4}},
        ]

        with tempfile.NamedTemporaryFile("w", encoding="utf-8", suffix=".jsonl", delete=False) as tf:
            for item in events:
                tf.write(json.dumps(item, ensure_ascii=False) + "\n")
            tmp_path = tf.name
        try:
            with self.assertRaises(ValueError) as ctx:
                reconcile_log(tmp_path, db=CharacterDB())
            self.assertIn("战前面板", str(ctx.exception))
            self.assertIn("backfill_v2_pre_battle", str(ctx.exception))
        finally:
            if os.path.exists(tmp_path):
                os.remove(tmp_path)

    def test_sequence_recorder_populates_v2_telemetry(self) -> None:
        from types import SimpleNamespace
        from simulator.actions import ActionKind
        from simulator.damage import DamageType
        from simulator.events import ActionExecuteEvent, DamageAppliedEvent, EventBus, TurnBeginEvent
        from simulator.golden.parser import SequenceRecorder

        bus = EventBus()
        ally = SimpleNamespace(name="风堇", is_memosprite=False, is_enemy=False, is_countdown=False, is_battle_event=False)
        sim = SimpleNamespace(
            event_bus=bus,
            entities=[ally],
            current_action_id=5,
            record_break_damage=False,
            _diag_last_dmg_ability="",
            _diag_last_dmg_modifier="",
            _diag_last_dmg_wave=0,
        )
        rec = SequenceRecorder(sim)

        bus.publish(TurnBeginEvent(av=12.5, cycle=0, actor_id="风堇", actor_name="风堇", speed=120.0, turn_id=1))
        bus.publish(
            ActionExecuteEvent(
                av=12.5,
                cycle=0,
                actor_id="风堇",
                actor_name="风堇",
                action_type="战技",
                description="test",
                action_kind=ActionKind.SKILL,
                skill_config_id=140902,
                action_id=5,
            )
        )
        sim._diag_last_dmg_ability = "MAvatar_Hyacine_00_Skill02"
        sim._diag_last_dmg_modifier = "MAvatar_Hyacine_00_Mod"
        sim._diag_last_dmg_wave = 10
        bus.publish(
            DamageAppliedEvent(
                av=12.5,
                cycle=0,
                attacker_name="风堇",
                target_name="敌A",
                damage=1200.0,
                is_crit=True,
                breakdown=None,
                target_hp_left=5000.0,
                damage_tag="Skill",
                damage_type=DamageType.SKILL,
                action_id=5,
            )
        )
        bus.publish(
            DamageAppliedEvent(
                av=12.5,
                cycle=0,
                attacker_name="风堇",
                target_name="敌B",
                damage=800.0,
                is_crit=False,
                breakdown=None,
                target_hp_left=4200.0,
                damage_tag="Skill",
                damage_type=DamageType.SKILL,
                action_id=5,
            )
        )
        sim._diag_last_dmg_ability = "MAvatar_Hyacine_00_Additional"
        sim._diag_last_dmg_modifier = ""
        sim._diag_last_dmg_wave = 11
        bus.publish(
            DamageAppliedEvent(
                av=12.5,
                cycle=0,
                attacker_name="风堇",
                target_name="敌A",
                damage=500.0,
                is_crit=False,
                breakdown=None,
                target_hp_left=4500.0,
                damage_tag="True",
                damage_type=DamageType.TRUE,
                action_id=5,
            )
        )
        sim.current_av = 12.5
        seq = rec.finish()

        self.assertEqual(len(seq.turns), 1)
        sk = seq.turns[0].skills[0]
        self.assertEqual(sk.action_id, 5)
        dmgs = seq.turns[0].damages
        self.assertEqual(len(dmgs), 3)
        self.assertEqual((dmgs[0].action_id, dmgs[0].attack_id, dmgs[0].hit_id), (5, 1, 1))
        self.assertEqual(dmgs[0].ability_name, "MAvatar_Hyacine_00_Skill02")
        self.assertEqual(dmgs[0].modifier_name, "MAvatar_Hyacine_00_Mod")
        self.assertEqual(dmgs[0].target_name, "敌A")
        self.assertIs(dmgs[0].is_crit, True)
        self.assertEqual((dmgs[1].action_id, dmgs[1].attack_id, dmgs[1].hit_id), (5, 1, 2))
        self.assertEqual(dmgs[1].target_name, "敌B")
        self.assertIs(dmgs[1].is_crit, False)
        self.assertEqual((dmgs[2].action_id, dmgs[2].attack_id, dmgs[2].hit_id), (5, 2, 1))
        self.assertEqual(dmgs[2].ability_name, "MAvatar_Hyacine_00_Additional")
        self.assertIsNone(dmgs[2].is_crit)

    def test_reconcile_zero_char_db_default_and_action_diffs(self) -> None:
        log_path = os.path.join(ROOT_DIR, "battle_logs", "battle_20261114_155925.jsonl")
        rep = reconcile_log(log_path, force_data_driven=True)

        self.assertLess(rep.total_err, 1e-6)
        self.assertLess(rep.max_turn_err, 1e-6)
        self.assertEqual(rep.enemy_hit_mismatches, [])
        self.assertGreater(len(rep.action_diffs), 0)
        self.assertTrue(all(ad.err < 1e-6 for ad in rep.action_diffs))
        self.assertTrue(all(ad.gt_hits == ad.sim_hits > 0 for ad in rep.action_diffs))
        self.assertTrue(all(ad.gt_action_id is not None and ad.sim_action_id is not None for ad in rep.action_diffs))
        self.assertTrue(all(ad.abilities for ad in rep.action_diffs))
        for td in rep.turn_diffs:
            self.assertGreater(len(td.gt_action_ids), 0)
            self.assertGreater(len(td.sim_action_ids), 0)
            self.assertGreater(len(td.ability_breakdown), 0)

    def test_online_single_pass_crit_oracle_from_v2_golden(self) -> None:
        from types import SimpleNamespace
        from simulator.actions import ActionKind, DamageType
        from simulator.events import ActionExecuteEvent, EventBus
        from simulator.golden.models import BattleSequence, DamageHit, TurnRecord
        from simulator.golden.replay import attach_exact_crit_oracle
        from simulator.status import StatType

        g = BattleSequence(
            source="test",
            turns=[
                TurnRecord(
                    index=1,
                    av=10.0,
                    owner="角色A",
                    damages=[
                        DamageHit(attacker="角色A", damage_type="Break", damage=500.0, is_crit=False),
                        DamageHit(
                            attacker="角色A",
                            damage_type="Skill",
                            damage=900.0,
                            is_crit=False,
                            ability_name="Ab_X",
                            target_uid=1002,
                        ),
                        DamageHit(attacker="角色A", damage_type="DoT", damage=300.0, is_crit=False),
                        DamageHit(
                            attacker="角色A",
                            damage_type="Skill",
                            damage=1800.0,
                            is_crit=True,
                            ability_name="Ab_X",
                            target_uid=1001,
                        ),
                        DamageHit(attacker="角色A", damage_type="True", damage=400.0, is_crit=False),
                    ],
                ),
                TurnRecord(
                    index=2,
                    av=20.0,
                    owner="角色B",
                    damages=[
                        DamageHit(
                            attacker="角色B",
                            damage_type="Skill",
                            damage=2000.0,
                            is_crit=False,
                            ability_name="Ab_Y",
                            target_uid=1001,
                        ),
                    ],
                ),
            ],
        )

        bus = EventBus()
        ent_a = SimpleNamespace(name="角色A", is_enemy=False, is_countdown=False, is_memosprite=False)
        ent_b = SimpleNamespace(name="角色B", is_enemy=False, is_countdown=False, is_memosprite=False)
        tgt_1 = SimpleNamespace(name="怪甲")
        tgt_2 = SimpleNamespace(name="怪乙")
        cr_by_name = {"角色A": 0.5, "角色B": 1.0}
        sim = SimpleNamespace(
            event_bus=bus,
            current_av=10.0,
            _diag_last_dmg_ability="Ab_X",
            get_entity=lambda nm: {"角色A": ent_a, "角色B": ent_b}.get(nm),
            port=SimpleNamespace(stat=lambda nm, st: cr_by_name[nm] if st == StatType.CRIT_RATE else 0.0),
        )
        non_crits_out = set()
        details_out = []
        attach_exact_crit_oracle(
            sim,
            golden=g,
            enemy_uid_map={1001: "怪甲", 1002: "怪乙"},
            non_crits_out=non_crits_out,
            non_crit_details_out=details_out,
        )

        bus.publish(
            ActionExecuteEvent(
                av=10.0,
                cycle=0,
                actor_id="角色A",
                actor_name="角色A",
                action_type="战技",
                description="test",
                action_kind=ActionKind.SKILL,
                action_id=1,
            )
        )
        # Reversed target order relative to GT: 怪甲 is True, 怪乙 is False
        c0 = sim.crit_oracle(SimpleNamespace(attacker=ent_a, target=tgt_1, damage_type=DamageType.SKILL))
        c1 = sim.crit_oracle(SimpleNamespace(attacker=ent_a, target=tgt_2, damage_type=DamageType.SKILL))
        self.assertIs(c0, True)
        self.assertIs(c1, False)

        sim.current_av = 20.0
        sim._diag_last_dmg_ability = "Ab_Y"
        bus.publish(
            ActionExecuteEvent(
                av=20.0,
                cycle=0,
                actor_id="角色B",
                actor_name="角色B",
                action_type="战技",
                description="test",
                action_kind=ActionKind.SKILL,
                action_id=2,
            )
        )
        # eff_cr == 1.0 guards against forced False
        c2 = sim.crit_oracle(SimpleNamespace(attacker=ent_b, target=tgt_1, damage_type=DamageType.SKILL))
        self.assertIs(c2, True)
        self.assertEqual(non_crits_out, {(0, 1)})
        self.assertEqual(len(details_out), 1)
        self.assertIn("ab=Ab_X tgt=怪乙", details_out[0])

    def test_ability_retarget_profile_official_ast(self) -> None:
        from simulator.vm.reconcile.models import AbilityRetargetProfile, get_ability_retarget_profile

        for ab, mod, dt, expected in (
            ("Avatar_SilverWolf999_00_Item1_Phase02", "", "Elation", AbilityRetargetProfile("pure_deterministic")),
            ("Avatar_SilverWolf999_00_MazeSkill_Insert", "", "Elation", AbilityRetargetProfile("pure_deterministic")),
            ("Avatar_Nihilux_10_Skill21_Phase01", "", "Elation", AbilityRetargetProfile("pure_deterministic")),
            ("Avatar_Pearl_00_Skill04_Phase02", "MAvatar_Pearl_00_Skill04_Buff", "Elation", AbilityRetargetProfile("pure_deterministic")),
            ("Avatar_SilverWolf999_00_Skill11_Phase02", "", "Elation", AbilityRetargetProfile("pure_random")),
            ("Avatar_SilverWolf999_00_Skill41_Phase02", "", "Elation", AbilityRetargetProfile("pure_random")),
            ("Avatar_Constance_00_Insert_Phase02", "", "Follow-Up", AbilityRetargetProfile("pure_random")),
            ("Avatar_YaoGuang_00_PassiveSkill", "G_MAvatar_YaoGuang_00_Passive_ToMember", "Elation", AbilityRetargetProfile("pure_random")),
            ("Avatar_Sparxie_00_Skill04_Phase02", "", "Elation", AbilityRetargetProfile("mixed", ("aoe",), ())),
            ("Avatar_SilverWolf999_00_Skill11_Item1_Phase02", "", "Elation", AbilityRetargetProfile("mixed", ("aoe", "aoe", "aoe", "aoe", "aoe"), ())),
            ("Avatar_SilverWolf999_00_Skill11_Item2_Phase02", "", "Elation", AbilityRetargetProfile("mixed", ("aoe",), ())),
            ("Avatar_SilverWolf999_00_Skill11_Item3_Phase02", "", "Elation", AbilityRetargetProfile("mixed", ("aoe",), ())),
            ("Avatar_YaoGuang_00_Skill04_Phase02", "", "Elation", AbilityRetargetProfile("mixed", ("aoe",), ())),
            ("Avatar_Nihilux_10_Skill03_Phase02", "", "Elation", AbilityRetargetProfile("mixed", ("aoe",), ())),
            ("Avatar_Sparxie_00_Skill11_Phase02", "", "Elation", AbilityRetargetProfile("mixed", ("blast",), ())),
            ("Avatar_Lingsha_00_BPSkill_BattleEvent_Phase02", "", "Follow-Up", AbilityRetargetProfile("mixed", ("aoe",), ())),
            ("Servant_CyreneServant_00_Skill01_Phase02", "", "Servant", AbilityRetargetProfile("mixed", ("aoe",), ())),
            ("Avatar_PlayerGirl_20_Skill02_Phase02", "", "Skill", AbilityRetargetProfile("mixed", ("single",), ())),
        ):
            with self.subTest(ability=ab, modifier=mod, dtype=dt):
                self.assertEqual(get_ability_retarget_profile(ab, mod, dt), expected)

    def test_mixed_multi_wave_aoe_loop_and_two_enemy_bounce(self) -> None:
        from simulator.vm.reconcile.models import (
            _analyze_ast_node,
            _coalesce_det_scopes,
            _get_retarget_ast_loader,
        )

        # Part 1: Avatar_SilverWolf999_00_Skill11_Item1_Phase02 with 2 alive enemies:
        # 5 leading AoE waves (attack_id=1..5) + True damage listener (attack_id=6)
        # + 2 Bounce hits onto {202, 201} under attack_id=7 -> strip all 5 AoE waves, keep both Bounce picks
        tracker = PlayerTargetTracker()
        alive_hp = {201: 50000.0, 202: 50000.0}
        tracker.on_player_use_skill(17.12, 1506, "银狼LV.999", "Normal", 150610)
        for atk_id in range(1, 6):
            for hit_idx, tgt_uid in enumerate((201, 202), start=1):
                tracker.on_damage(
                    {
                        "attacker": {"team": "Player", "uid": 1506},
                        "target": {"team": "Enemy", "uid": tgt_uid},
                        "type": "Elation",
                        "damage": 28000.0,
                        "ability_name": "Avatar_SilverWolf999_00_Skill11_Item1_Phase02",
                        "action_id": 94,
                        "attack_id": atk_id,
                        "hit_id": hit_idx,
                    },
                    cur_av=17.12,
                    last_enemy_hp=alive_hp,
                )
        tracker.on_damage(
            {
                "attacker": {"team": "Player", "uid": 1506},
                "target": {"team": "Enemy", "uid": 201},
                "type": "True",
                "damage": 100000.0,
                "ability_name": "_M_SilverWolf999_00_Item1_Listener",
                "modifier_name": "_M_SilverWolf999_00_Item1_Listener",
                "action_id": 94,
                "attack_id": 6,
                "hit_id": 1,
            },
            cur_av=17.12,
            last_enemy_hp=alive_hp,
        )
        for hit_idx, tgt_uid in enumerate((202, 201), start=1):
            tracker.on_damage(
                {
                    "attacker": {"team": "Player", "uid": 1506},
                    "target": {"team": "Enemy", "uid": tgt_uid},
                    "type": "Elation",
                    "damage": 18000.0,
                    "ability_name": "Avatar_SilverWolf999_00_Skill11_Item1_Phase02",
                    "action_id": 94,
                    "attack_id": 7,
                    "hit_id": hit_idx,
                },
                cur_av=17.12,
                last_enemy_hp=alive_hp,
            )
        tracker.flush_pending_player_atk()
        self.assertEqual(tracker.enemy_retarget_picks, [(17.12, 1506, 202), (17.12, 1506, 201)])

        # Part 2: Dynamic loop (unresolvable hash) + Bounce AST produces repeatable leading ("aoe*",)
        # and _coalesce_det_scopes folds ("aoe*", "aoe") -> ("aoe*",)
        synth_ast = [
            {
                "$type": "RPG.GameCore.LoopExecuteTaskListWithInterval",
                "MaxLoopCount": {
                    "IsDynamic": True,
                    "PostfixExpr": {
                        "OpCodes": "AQAR",
                        "FixedValues": [],
                        "DynamicHashes": [999999999],
                    },
                },
                "TaskList": [
                    {
                        "$type": "RPG.GameCore.DamageByAttackProperty",
                        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllEnemy"},
                        "AttackProperty": {"AttackType": "ElationDamage"},
                    }
                ],
            },
            {
                "$type": "RPG.GameCore.Retarget",
                "ByRandom": True,
                "MaxNumber": {"IsDynamic": False, "FixedValue": {"Value": 1}},
                "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllEnemy"},
                "TaskList": [
                    {
                        "$type": "RPG.GameCore.DamageByAttackProperty",
                        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "ParamEntity"},
                        "AttackProperty": {"AttackType": "ElationDamage"},
                    }
                ],
            },
        ]
        res = _analyze_ast_node(
            synth_ast,
            ldr=_get_retarget_ast_loader(),
            target_dtype="Elation",
            in_random=False,
            param_seqs={},
            seen_tpls=frozenset(),
            seen_rand_before=False,
            local_floats={},
        )
        self.assertEqual(res, (True, True, ("aoe*",), ()))
        self.assertEqual(_coalesce_det_scopes(("aoe*", "aoe")), ("aoe*",))

    def test_enemy_turn_tracker_splits_sub_actions_by_action_id(self) -> None:
        from simulator.vm.reconcile.metadata_trackers import EnemyTurnTracker

        tracker = EnemyTurnTracker()
        db = CharacterDB()
        avatar_names = {1409: "风堇", 1413: "长夜月", 1501: "火花"}

        tracker.on_turn_begin_owner({"team": "Enemy", "uid": 100012}, 50.0)
        tracker.on_v2_enemy_damage(
            {"attacker": {"team": "Enemy", "uid": 100012}, "target": {"team": "Player", "uid": 1409}, "type": "Enemy", "action_id": 10},
            50.0,
            db,
            avatar_names=avatar_names,
        )
        tracker.on_v2_enemy_damage(
            {"attacker": {"team": "Enemy", "uid": 100012}, "target": {"team": "Player", "uid": 1413}, "type": "Enemy", "action_id": 10},
            50.0,
            db,
            avatar_names=avatar_names,
        )
        tracker.on_v2_enemy_damage(
            {"attacker": {"team": "Enemy", "uid": 100012}, "target": {"team": "Player", "uid": 1501}, "type": "Enemy", "action_id": 11},
            50.0,
            db,
            avatar_names=avatar_names,
        )
        tracker.flush_turn(50.0)

        self.assertEqual(len(tracker.enemy_hits), 1)
        rec = tracker.enemy_hits[0]
        self.assertEqual(rec.v2_action_id, 10)
        self.assertEqual(len(rec.sub_records), 2)
        self.assertEqual([sr.v2_action_id for sr in rec.sub_records], [10, 11])
        self.assertEqual([sr.v2_hit_targets for sr in rec.sub_records], [["风堇", "长夜月"], ["火花"]])


if __name__ == "__main__":
    unittest.main()
