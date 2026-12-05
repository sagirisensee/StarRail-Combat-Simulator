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
        with tempfile.TemporaryDirectory() as tmp:
            p_var = os.path.join(tmp, "battle_20261203_000002.jsonl")
            p_can = os.path.join(tmp, "battle_20261203_000003.jsonl")
            for p, recs in ((p_var, variant_records), (p_can, canonical_records)):
                with open(p, "w", encoding="utf-8") as fh:
                    for rec in recs:
                        fh.write(json.dumps(rec, ensure_ascii=False) + "\n")
            meta_var = extract_log_metadata(p_var)
            meta_can = extract_log_metadata(p_can)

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

    def test_resolve_team_roster_slot_ordering_and_override(self) -> None:
        db = CharacterDB().load(DEFAULT_CHAR_DB_PATH)
        uids_ord, names_ord = resolve_team_roster(
            db,
            seen_uids=[1407, 1409],
            inferred_slot_uids=[],
            aoe_heal_slot_uids=[1409, 1407],
            robin_s_init_ad=0.0,
            team_override=None,
        )
        self.assertEqual(uids_ord, [1409, 1407])
        self.assertEqual(names_ord[0], "风堇")

        uids_ov, names_ov = resolve_team_roster(
            db,
            seen_uids=[1407, 1409],
            inferred_slot_uids=[1409, 1407],
            aoe_heal_slot_uids=[],
            robin_s_init_ad=0.0,
            team_override=["长夜月", "风堇"],
        )
        self.assertEqual(names_ov, ["长夜月", "风堇"])
        self.assertEqual(len(uids_ov), 2)

        uids_plain, _names_plain = resolve_team_roster(
            db,
            seen_uids=[1407, 1409],
            inferred_slot_uids=[],
            aoe_heal_slot_uids=[],
            robin_s_init_ad=0.0,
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
                },
                cur_av=39.66,
                t_ms=1040.0 + idx * 25.0,
                last_enemy_hp=alive_hp,
            )
        # Foreign attacker AoE wave 1 (<= 3ms gaps)
        for idx, tgt_uid in enumerate((100110, 100112, 100114, 100116, 100118)):
            tracker.on_damage(
                {
                    "attacker": {"team": "Player", "uid": 1506},
                    "target": {"team": "Enemy", "uid": tgt_uid},
                    "type": "Elation",
                    "damage": 3000.0,
                },
                cur_av=39.66,
                t_ms=1200.0 + idx * 2.0,
                last_enemy_hp=alive_hp,
            )
        # Foreign attacker AoE wave 2 starting with exact Blast pri targets,
        # plus an intervening Break causing a 6ms gap before target #4.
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

        # Foreign 2-hit random bounce (30ms gap, no Break, 2 alive enemies) must keep both picks.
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


if __name__ == "__main__":
    unittest.main()
