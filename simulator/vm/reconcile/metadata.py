# coding: utf-8
"""从官方战斗 JSONL 日志提取 LogMetadata（阵容、敌方 UID、受击/阿哈/拉条目标等）。"""

from __future__ import annotations

import json
import os
from datetime import datetime
from typing import Any, Dict, Optional, Sequence, Set, Tuple

from simulator.db.character_db import CharacterDB
from simulator.vm.reconcile.metadata_post import (
    build_enemy_uid_map,
    infer_entry_technique_stance,
    reconstruct_shielded_aha_damages,
    resolve_player_and_servant_targets,
    resolve_team_roster,
)
from simulator.vm.reconcile.metadata_trackers import (
    AhaTurnTracker,
    EnemyTurnTracker,
    PlayerTargetTracker,
    RosterAndSpawnTracker,
    StreamContext,
)
from simulator.vm.reconcile.models import (
    DEFAULT_CHAR_DB_PATH,
    LogMetadata,
    _extract_tag,
    _resolve_uid_name,
)


def _parse_log_time_ms(ts: Any) -> Optional[float]:
    if not isinstance(ts, str) or not ts:
        return None
    try:
        return datetime.fromisoformat(ts).timestamp() * 1000.0
    except ValueError:
        return None


def extract_log_metadata(
    log_path: str,
    *,
    db: Optional[CharacterDB] = None,
    team_override: Optional[Sequence[str]] = None,
) -> LogMetadata:
    """扫描实机 JSONL，自动提取 stage_id、参战阵容、敌方 UID 映射、受击/阿哈/拉条目标与风行再动。"""
    char_db = db if db is not None else CharacterDB().load(DEFAULT_CHAR_DB_PATH)
    sctx = StreamContext(char_db=char_db)
    roster_tracker = RosterAndSpawnTracker()
    enemy_tracker = EnemyTurnTracker()
    aha_tracker = AhaTurnTracker()
    player_tracker = PlayerTargetTracker()
    active_bomb_uid: int = 0
    bomb_ad_streak: list = []
    zero_ad_streak: list = []
    aoe_dmg_player_uids: Set[int] = set()
    aoe_dmg_last_ms: Optional[float] = None
    zero_ad_streak_had_aoe_dmg: bool = False
    pending_bomb_shake: Optional[Tuple[float, int]] = None
    enemy_debuff_hits_list: list = []
    in_enemy_action_ad_window: bool = False
    enemy_turn_ad_reset_seen: bool = False
    enemy_action_delay_deltas_list: list = []
    enemy_shield_avs_list: list = []
    player_shield_avs_list: list = []
    neutral_turn_avs_list: list = []
    shake_aoe_avs_list: list = []
    enemy_death_order_list: list = []

    def _commit_pending_bomb_shake() -> None:
        nonlocal pending_bomb_shake
        if pending_bomb_shake is not None:
            b_av, b_uid = pending_bomb_shake
            enemy_debuff_hits_list.append((b_av, b_uid, "MMonster_W5_AsatPramad_00_Shake"))
            pending_bomb_shake = None

    def _flush_zero_ad_streak(next_ev: str = "") -> None:
        nonlocal zero_ad_streak_had_aoe_dmg, aoe_dmg_last_ms
        if zero_ad_streak:
            if len(zero_ad_streak) >= 2 and zero_ad_streak_had_aoe_dmg and next_ev != "OnTurnBegin":
                shake_aoe_avs_list.append(zero_ad_streak[0][1])
                for b_uid, b_av in zero_ad_streak:
                    enemy_debuff_hits_list.append((b_av, b_uid, "MMonster_W5_AsatPramad_00_Shake"))
            zero_ad_streak.clear()
            zero_ad_streak_had_aoe_dmg = False
            aoe_dmg_player_uids.clear()
            aoe_dmg_last_ms = None

    def _flush_bomb_ad_streak() -> None:
        nonlocal pending_bomb_shake
        if len(bomb_ad_streak) == 1 and bomb_ad_streak[0][0] == "Player":
            _, b_uid, b_av, b_val = bomb_ad_streak[0]
            if active_bomb_uid and b_uid == active_bomb_uid and abs(b_val) <= 1e-6:
                _commit_pending_bomb_shake()
                pending_bomb_shake = (b_av, b_uid)
        bomb_ad_streak.clear()

    def _flush_turn() -> None:
        if not enemy_tracker.flush_turn(sctx.cur_av):
            aha_tracker.flush_turn(sctx.cur_av, sctx.cur_turn_owner_team)
        else:
            aha_tracker.reset_turn_state()
        if sctx.cur_turn_owner_team == "Player" and sctx.last_enemy_hp:
            av_k = round(sctx.cur_av, 2)
            for eu, ehp in sctx.last_enemy_hp.items():
                if ehp > 0.0:
                    sctx.enemy_hp_at_turn_end_raw[(av_k, eu)] = ehp

    with open(log_path, "r", encoding="utf-8") as fh:
        for line in fh:
            line = line.strip()
            if not line:
                continue
            obj = json.loads(line)
            ev = obj.get("event")
            data = obj.get("data") or {}
            aha_tracker.on_event_header(ev, data)
            if ev != "OnStatChange" or ((data.get("property") or {}).get("type") != "ActionDelay"):
                _flush_bomb_ad_streak()
                _flush_zero_ad_streak(ev)

            if ev in ("OnTurnBegin", "OnUseSkill"):
                aoe_dmg_player_uids.clear()
                aoe_dmg_last_ms = None

            if ev == "OnBattleBegin":
                roster_tracker.on_battle_begin(data)
            elif ev == "OnUpdateWave":
                player_tracker.on_update_wave()
            elif ev == "OnInitializeEnemy":
                roster_tracker.on_initialize_enemy(data, sctx)
            elif ev == "OnTurnBegin":
                roster_tracker.on_turn_begin_before_flush()
                _commit_pending_bomb_shake()
                active_bomb_uid = 0
                enemy_tracker.clear_paused()
                player_tracker.flush_pending_player_atk()
                _flush_turn()
                player_tracker.flush_pending_q_break()
                sctx.cur_av = float(data.get("action_value", sctx.cur_av))
                sctx.cur_turn_owner_team = enemy_tracker.on_turn_begin_owner(data.get("turn_owner"), sctx.cur_av)
                if data.get("turn_owner") is None:
                    neutral_turn_avs_list.append(sctx.cur_av)
                in_enemy_action_ad_window = sctx.cur_turn_owner_team == "Enemy"
                enemy_turn_ad_reset_seen = False
                player_tracker.on_turn_begin_after_owner(data.get("turn_owner"))
                roster_tracker.on_turn_begin_after_flush(data.get("turn_owner"))
                player_tracker.flush_pending_player_atk()
            elif ev == "OnUseSkill":
                player_tracker.flush_pending_q_break()
                player_tracker.flush_pending_player_atk()
                if sctx.cur_turn_owner_team is None:
                    if aha_tracker.cur_none_ally_chips:
                        _flush_turn()
                    aha_tracker.cur_none_had_skill = True
                av_ent = data.get("avatar") or {}
                if av_ent.get("team") == "Player":
                    in_enemy_action_ad_window = False
                    enemy_tracker.pause_if_active(sctx.cur_av)
                    uid = int(av_ent.get("uid") or 0)
                    skill = data.get("skill") or {}
                    sk_type = str(skill.get("type") or "")
                    sk_id = int(skill.get("skill_config_id") or 0)
                    if pending_bomb_shake is not None and pending_bomb_shake[1] == uid and sk_type in ("Ultra", "Normal", "BPSkill"):
                        pending_bomb_shake = None
                    active_bomb_uid = uid if sk_id == 700005 else 0
                    roster_tracker.on_player_use_skill(uid, sk_id)
                    cname = (
                        f"BattleEvent_{sk_id // 100}"
                        if (uid == 0 and sk_id >= 1000000)
                        else _resolve_uid_name(uid, char_db)
                    )
                    player_tracker.on_player_use_skill(sctx.cur_av, uid, cname, sk_type, sk_id)
            elif ev == "OnDamage":
                roster_tracker.on_damage_for_init_hp(data)
                player_tracker.on_damage(data, sctx.cur_av, _parse_log_time_ms(obj.get("time")), sctx.last_enemy_hp, sctx=sctx)
            elif ev == "OnStatChange":
                ent = data.get("entity") or {}
                team_tag = ent.get("team")
                uid = int(ent.get("uid") or 0)
                prop = data.get("property") or {}
                ptype = prop.get("type")
                val = float(prop.get("value", 0.0))

                if not (team_tag == "Player" and ptype in ("CurrentHP", "Shield", "MaxShield", "ActionDelay")):
                    aoe_dmg_player_uids.clear()
                    aoe_dmg_last_ms = None
                elif team_tag == "Player" and ptype == "CurrentHP" and uid > 0 and active_bomb_uid == 0:
                    aoe_dmg_player_uids.add(uid)
                    aoe_dmg_last_ms = _parse_log_time_ms(obj.get("time"))

                player_tracker.on_action_delay_zero(ptype, val)
                if ptype == "Shield" and val > 0.0:
                    if team_tag == "Enemy":
                        enemy_shield_avs_list.append(sctx.cur_av)
                    elif team_tag == "Player":
                        player_shield_avs_list.append(sctx.cur_av)
                if ptype == "ActionDelay":
                    bomb_ad_streak.append((team_tag, uid, sctx.cur_av, val))
                    if team_tag == "Player" and uid > 0 and abs(val) <= 1e-6:
                        if not zero_ad_streak:
                            cur_ms = _parse_log_time_ms(obj.get("time"))
                            zero_ad_streak_had_aoe_dmg = (
                                active_bomb_uid == 0
                                and len(aoe_dmg_player_uids) >= 2
                                and (aoe_dmg_last_ms is None or cur_ms is None or abs(cur_ms - aoe_dmg_last_ms) <= 100.0)
                            )
                        zero_ad_streak.append((uid, sctx.cur_av))
                    else:
                        _flush_zero_ad_streak(ev)
                    if in_enemy_action_ad_window and not enemy_turn_ad_reset_seen:
                        if team_tag == "Enemy" and val > 10.0:
                            enemy_turn_ad_reset_seen = True
                        elif team_tag == "Player" and val <= 1e-6:
                            enemy_turn_ad_reset_seen = True
                        elif team_tag == "Player" and uid > 0 and 0.0 < val < 15.0:
                            enemy_action_delay_deltas_list.append((sctx.cur_av, uid, val))

                if team_tag == "Enemy" and uid:
                    player_tracker.on_enemy_stance_and_delay(uid, ptype, val)
                    roster_tracker.on_enemy_stat_change(uid, ptype, val, player_tracker.cur_player_sk_info)
                    if ptype == "Speed":
                        sctx.enemy_speed[uid] = val
                        if val > 1e-6:
                            sctx.enemy_inactive_benched_euids.discard(uid)
                            sctx.enemy_hp_mirror_ghosts.discard(uid)
                        elif sctx.enemy_delay.get(uid, 0.0) >= 9e11:
                            sctx.enemy_inactive_benched_euids.add(uid)
                    elif ptype == "ActionDelay":
                        sctx.enemy_delay[uid] = val
                        if 0.0 <= val < 1e9:
                            sctx.enemy_inactive_benched_euids.discard(uid)
                            sctx.enemy_hp_mirror_ghosts.discard(uid)
                        elif val >= 9e11 and sctx.enemy_speed.get(uid, -1.0) == 0.0:
                            sctx.enemy_inactive_benched_euids.add(uid)
                    if ptype == "MaxHP":
                        player_tracker.on_enemy_max_hp_change(uid)
                    elif ptype == "CurrentSP":
                        player_tracker._last_enemy_max_hp_uid = 0
                        if val > 0.0:
                            in_enemy_action_ad_window = True
                            enemy_turn_ad_reset_seen = False
                        player_tracker.on_enemy_sp_hit(uid, val, sctx.cur_av)
                        enemy_tracker.on_enemy_sp_change(uid, val, sctx.cur_av)
                    elif ptype == "CurrentHP":
                        prev = sctx.last_enemy_hp.get(uid)
                        player_tracker.on_enemy_hp_change_for_neutral(
                            sctx.cur_av,
                            uid,
                            val,
                            prev,
                            in_enemy_turn=(enemy_tracker.cur_enemy_uid is not None),
                        )
                        if val <= 0.0:
                            sctx.enemy_direct_hit_euids.discard(uid)
                        if val <= 1e-3 and (prev is None or prev > 1e-3):
                            enemy_death_order_list.append((round(sctx.cur_av, 2), uid))
                        player_tracker.update_tie_highest_hp(uid, val, prev, sctx.last_enemy_hp)
                        player_tracker.on_enemy_hp_neutral(val, prev, sctx.cur_av, _parse_log_time_ms(obj.get("time")))
                        if aha_tracker.is_active(sctx.cur_turn_owner_team) and prev is not None:
                            aha_tracker.on_enemy_hp_change(uid, val, prev)
                            player_tracker.try_record_enemy_hp_hit(uid, val, prev)
                        elif player_tracker.try_record_enemy_hp_hit(uid, val, prev):
                            pass
                        elif (
                            enemy_tracker.cur_enemy_uid is not None
                            and uid != enemy_tracker.cur_enemy_uid
                            and prev is not None
                            and prev > 0.0
                            and val <= 0.0
                        ):
                            player_tracker.record_enemy_retarget_pick(sctx.cur_av, enemy_tracker.cur_enemy_uid, uid)
                        sctx.last_enemy_hp[uid] = val
                    else:
                        player_tracker._last_enemy_max_hp_uid = 0
                elif team_tag == "Player" and uid:
                    roster_tracker.on_player_stat_change(uid, ptype, val, char_db)
                    player_tracker.on_player_stat_change_ult(uid, ptype, val, char_db)
                    player_tracker.on_player_special_sp_change(
                        uid,
                        ptype,
                        val,
                        sctx.cur_av,
                        _parse_log_time_ms(obj.get("time")),
                    )
                    if ptype == "MaxHP":
                        if uid not in sctx.last_player_hp:
                            sctx.last_player_hp[uid] = val
                    elif ptype == "CurrentSP":
                        prof = char_db.get(uid)
                        max_sp = float(getattr(prof, "max_sp", 0) or 0) if prof is not None else 0.0
                        min_ult_spend = (max_sp * 0.8) if max_sp > 0.0 else 50.0
                        if val < -max(1.0, min_ult_spend):
                            in_enemy_action_ad_window = False
                            enemy_tracker.pause_if_active(sctx.cur_av)
                        cname = _resolve_uid_name(uid, char_db)
                        prev_sp = sctx.last_player_sp.get(uid)
                        player_tracker.on_player_sp_retarget_and_neutral(uid, val, prev_sp, sctx.cur_av)
                        is_enemy_hit_sp = enemy_tracker.on_player_sp_change(val, prev_sp, cname)
                        if not is_enemy_hit_sp and aha_tracker.is_active(sctx.cur_turn_owner_team):
                            aha_tracker.on_player_sp_change(uid, val, prev_sp, cname)
                        if val <= 0.0:
                            sctx.last_player_sp[uid] = 0.0
                        elif prev_sp is not None and (
                            is_enemy_hit_sp or (val <= 35.0 and val <= prev_sp + 1e-4)
                        ):
                            sctx.last_player_sp[uid] = prev_sp + val
                        else:
                            sctx.last_player_sp[uid] = val
                    elif ptype == "Speed":
                        prev_spd = sctx.last_player_spd.get(uid)
                        enemy_tracker.on_player_speed_change(uid, val, prev_spd, sctx.cur_av, char_db)
                        sctx.last_player_spd[uid] = val
                    elif ptype == "CurrentHP":
                        prev = sctx.last_player_hp.get(uid)
                        if pending_bomb_shake is not None and pending_bomb_shake[1] == uid and prev is not None and val > prev + 1e-2:
                            _commit_pending_bomb_shake()
                        player_tracker.on_player_hp_neutral(uid, val, prev)
                        if enemy_tracker.cur_enemy_uid is not None:
                            enemy_tracker.on_player_hp_change(uid, val, prev, char_db)
                        elif aha_tracker.is_active(sctx.cur_turn_owner_team) and prev is not None:
                            aha_tracker.on_player_hp_change(uid, val, prev, char_db)
                        if prev is None or val >= prev * 0.40 or val <= 1.0 + 1e-2:
                            sctx.last_player_hp[uid] = val

    _flush_bomb_ad_streak()
    _flush_zero_ad_streak()
    _commit_pending_bomb_shake()
    player_tracker.flush_pending_player_atk()
    player_tracker.flush_bp_draw_carry()
    player_tracker.flush_active_elation_insert()
    player_tracker.flush_pending_neutral_enemy_hp()
    _flush_turn()
    player_tracker.flush_pending_q_break()

    enemy_uid_map, stage_spec, initial_enemy_uids = build_enemy_uid_map(
        roster_tracker.stage_id,
        roster_tracker.initial_enemy_uids,
        roster_tracker.spawn_events_raw,
        init_enemy_max_hp=roster_tracker.init_enemy_max_hp,
        init_enemy_first_hp=roster_tracker.init_enemy_first_hp,
    )
    reconstruct_shielded_aha_damages(aha_tracker.aha_turns, enemy_uid_map)
    player_enemy_targets, servant_targets = resolve_player_and_servant_targets(
        player_tracker.pending_player_atk_records,
        enemy_uid_map,
        stage_spec,
    )
    team_uids, team_names = resolve_team_roster(
        char_db,
        roster_tracker.seen_uids,
        roster_tracker.inferred_slot_uids,
        roster_tracker.aoe_heal_slot_uids,
        roster_tracker.robin_s_init_ad,
        team_override,
    )
    from simulator.vm.loader import GameDataLoader

    enh_skill_map = GameDataLoader().get_enhanced_skill_ids()
    enhanced_avatars = {
        int(uid)
        for uid, sks in roster_tracker.observed_skill_ids.items()
        if sks & enh_skill_map.get(int(uid), set())
    }
    entry_element, entry_toughness, entry_actor_uid = infer_entry_technique_stance(
        stage_spec,
        enemy_uid_map,
        initial_enemy_uids,
        roster_tracker.first_skill_info,
        roster_tracker.first_skill_stance_obs,
        roster_tracker.init_enemy_first_stance,
        player_tracker.skill_atk_dmgs,
        team_uids=team_uids,
        init_enemy_first_hp=roster_tracker.init_enemy_first_hp,
        init_enemy_first_dmg=roster_tracker.init_enemy_first_dmg,
        enhanced_avatars=enhanced_avatars,
        pre_skill_stance_obs=roster_tracker.pre_skill_stance_obs,
        pre_skill_stance_step=roster_tracker.pre_skill_stance_step,
        pre_skill_dmg_attacker_uid=roster_tracker.pre_skill_dmg_attacker_uid,
        pre_skill_dmg_type=roster_tracker.pre_skill_dmg_type,
    )
    team_leader_name = (
        _resolve_uid_name(entry_actor_uid, char_db)
        if (entry_actor_uid and entry_actor_uid in team_uids)
        else None
    )

    enemy_hp_at_turn_end: Dict[Tuple[float, str], float] = {
        (av_k, enemy_uid_map[eu]): ehp
        for (av_k, eu), ehp in sctx.enemy_hp_at_turn_end_raw.items()
        if eu in enemy_uid_map
    }
    quantum_entangle_resists: Set[Tuple[float, str]] = {
        (q_av, enemy_uid_map[eu])
        for q_av, eu in player_tracker.quantum_entangle_resists_raw
        if eu in enemy_uid_map
    }

    return LogMetadata(
        log_path=os.path.abspath(log_path),
        tag=_extract_tag(log_path),
        stage_id=roster_tracker.stage_id,
        team_uids=team_uids,
        team_names=team_names,
        enemy_hits=enemy_tracker.enemy_hits,
        final_av=sctx.cur_av,
        enemy_uid_map=enemy_uid_map,
        ally_ult_targets=player_tracker.ally_ult_targets,
        enemy_retarget_picks=player_tracker.enemy_retarget_picks,
        servant_retarget_indices=player_tracker.servant_retarget_indices,
        ally_retarget_picks=player_tracker.ally_retarget_picks,
        random_config_draws=player_tracker.random_config_draws,
        player_enemy_targets=player_enemy_targets,
        servant_targets=servant_targets,
        aha_turns=aha_tracker.aha_turns,
        windwalk_enemy_uids=enemy_tracker.windwalk_enemy_uids,
        windwalk_events=enemy_tracker.windwalk_events,
        slow_hits=enemy_tracker.slow_hits,
        quantum_entangle_resists=quantum_entangle_resists,
        enemy_hp_at_turn_end=enemy_hp_at_turn_end,
        enemy_spawns=roster_tracker.enemy_spawns,
        gluttony_enemy_names={
            enemy_uid_map[u] for u in roster_tracker.gluttony_revived_euids if u in enemy_uid_map
        },
        entry_element=entry_element,
        entry_toughness=entry_toughness,
        team_leader_name=team_leader_name,
        player_obs_speeds=roster_tracker.player_obs_speeds,
        random_chance_triggers=player_tracker.random_chance_triggers,
        enhanced_avatars=enhanced_avatars,
        enemy_debuff_hits=tuple(enemy_debuff_hits_list),
        enemy_action_delay_deltas=enemy_action_delay_deltas_list,
        elation_rt_diags=player_tracker.elation_rt_diags,
        enemy_shield_avs=tuple(enemy_shield_avs_list),
        player_shield_avs=tuple(player_shield_avs_list),
        neutral_turn_avs=tuple(neutral_turn_avs_list),
        shake_aoe_avs=tuple(shake_aoe_avs_list),
        neutral_enemy_hp_hits=player_tracker.neutral_enemy_hp_hits,
        enemy_death_order=enemy_death_order_list,
    )
