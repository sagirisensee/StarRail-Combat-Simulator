# coding: utf-8
"""从官方战斗 JSONL 日志提取 LogMetadata（阵容、敌方 UID、受击/阿哈/拉条目标等）。"""

from __future__ import annotations

import json
import os
from datetime import datetime
from typing import Any, Dict, List, Mapping, Optional, Sequence, Set, Tuple

from simulator.db.character_db import CharacterDB
from simulator.db.tables import AVATAR_STATS
from simulator.golden.models import SERVANT_NAMES
from simulator.vm.factory import _infer_loadout_from_profile, extract_relic_set_pairs
from simulator.vm.reconcile.metadata_post import (
    build_enemy_uid_map,
    infer_entry_technique_stance,
    reconstruct_shielded_aha_damages,
    resolve_player_and_servant_targets,
    resolve_team_roster,
    resolve_v2_maze_buffs_and_entry,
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
    load_optional_char_db,
)


def _parse_log_time_ms(ts: Any) -> Optional[float]:
    if not isinstance(ts, str) or not ts:
        return None
    try:
        return datetime.fromisoformat(ts).timestamp() * 1000.0
    except ValueError:
        return None


def _match_v2_team_profile(
    snap: Mapping[str, Any],
    char_db: CharacterDB,
    *,
    pre_battle: Optional[Mapping[str, Any]] = None,
    avatar_names: Optional[Mapping[int, str]] = None,
) -> str:
    """从 V2 战前/开局快照（光锥/星魂/遗器套装/静态面板词条）匹配 CharacterDB 档案名。"""
    pb = pre_battle if isinstance(pre_battle, Mapping) else {}
    pnm = str(snap.get("profile_name") or pb.get("profile_name") or "").strip()
    if pnm:
        return pnm
    su = int(snap.get("uid") or pb.get("uid") or 0)
    if su <= 0:
        return str(snap.get("name") or pb.get("name") or "")
    cands = char_db.list_profiles_for_id(su)
    if not cands:
        return _resolve_uid_name(su, char_db, avatar_names=avatar_names)
    if len(cands) == 1:
        return cands[0].name

    canonical = char_db.get(su)
    canonical_name = canonical.name if canonical is not None else ""
    raw_lc = snap.get("light_cone_id") if snap.get("light_cone_id") is not None else pb.get("light_cone_id")
    raw_lc_rank = (
        snap.get("light_cone_rank") if snap.get("light_cone_rank") is not None else pb.get("light_cone_rank")
    )
    raw_rank = snap.get("rank") if snap.get("rank") is not None else pb.get("rank")
    obs_lc_id = int(raw_lc) if raw_lc is not None else None
    obs_lc_rank = int(raw_lc_rank) if raw_lc_rank is not None else None
    obs_rank = int(raw_rank) if raw_rank is not None else None

    ps = (
        pb.get("panel_stats")
        if isinstance(pb.get("panel_stats"), Mapping) and pb.get("panel_stats")
        else (
            snap.get("panel_stats")
            if isinstance(snap.get("panel_stats"), Mapping) and snap.get("panel_stats")
            else {}
        )
    )
    extra = snap.get("extra_stats") if isinstance(snap.get("extra_stats"), Mapping) else {}
    stat_src: Mapping[str, Any] = ps if ps else extra

    raw_obs_relic_sets = pb.get("relic_sets") if "relic_sets" in pb else snap.get("relic_sets")
    obs_relic_set_ids: Set[int] = {sid for sid, _pc in extract_relic_set_pairs(raw_obs_relic_sets)}

    def _score_profile(prof: Any) -> float:
        score = 0.0
        lc = getattr(prof, "light_cone", None)
        p_lc_id = int(getattr(lc, "item_id", 0) or 0)
        p_lc_rank = int(getattr(lc, "superimposition", 0) or 0)
        p_rank = int(getattr(prof, "eidolon", 0) or 0)
        if obs_lc_id is not None:
            score += 1000.0 if p_lc_id == obs_lc_id else -1000.0
        if obs_lc_rank is not None:
            score += 100.0 if p_lc_rank == obs_lc_rank else -100.0
        if obs_rank is not None:
            score += 100.0 if p_rank == obs_rank else -100.0

        panel = getattr(prof, "panel", None)
        bds = (getattr(panel, "breakdowns", None) or {}) if panel is not None else {}

        def _bd_attr(key: str, field: str) -> Optional[float]:
            bd = bds.get(key)
            if bd is None:
                return None
            val = bd.get(field) if isinstance(bd, Mapping) else getattr(bd, field, None)
            return float(val) if val is not None else None

        comparisons: List[Tuple[str, Optional[float], float]] = [
            ("BaseHP", _bd_attr("hp", "base_white"), 1.0),
            ("BaseAttack", _bd_attr("atk", "base_white"), 1.0),
            ("BaseDefence", _bd_attr("def", "base_white"), 1.0),
            ("BaseSpeed", _bd_attr("spd", "base_white"), 1.0),
            ("HPDelta", _bd_attr("hp", "flat_bonus"), 1.0),
            ("AttackDelta", _bd_attr("atk", "flat_bonus"), 1.0),
            ("DefenceDelta", _bd_attr("def", "flat_bonus"), 1.0),
            ("SpeedDelta", _bd_attr("spd", "flat_bonus"), 1.0),
            ("SPRatio", float(getattr(panel, "err", 1.0)) if panel is not None else None, 10.0),
            ("CriticalChanceBase", float(getattr(panel, "crit_rate", 0.0)) if panel is not None else None, 0.1),
            ("CriticalDamageBase", float(getattr(panel, "crit_dmg", 0.0)) if panel is not None else None, 0.1),
        ]
        for stat_key, expected, weight in comparisons:
            if expected is None or stat_key not in stat_src or stat_src[stat_key] is None:
                continue
            obs = float(stat_src[stat_key])
            denom = max(abs(expected), abs(obs), 1.0)
            score -= weight * abs(obs - expected) / denom

        # 依据 V2 遗器套装（优先精确套装匹配，无套装信息时回退旧 ActionDelay/翁瓦克启发式）辅助区分同角色不同配装
        prof_relic_set_ids: Set[int] = (
            {int(s_id) for s_id, _pc in _infer_loadout_from_profile(prof)[4]}
            if obs_relic_set_ids
            else set()
        )
        if obs_relic_set_ids and prof_relic_set_ids:
            matched = len(obs_relic_set_ids & prof_relic_set_ids)
            unmatched = len(obs_relic_set_ids ^ prof_relic_set_ids)
            score += 200.0 * matched - 200.0 * unmatched
        else:
            relic_set_ids = {int(s_id) for s_id, _cnt in (getattr(prof, "relic_set_counts", None) or ())}
            if not relic_set_ids:
                for r_desc in (getattr(prof, "relic_sets", None) or ()):
                    m_id = None
                    if isinstance(r_desc, str) and "(ID " in r_desc:
                        try:
                            m_id = int(r_desc.split("(ID ", 1)[1].split(")", 1)[0])
                        except ValueError:
                            m_id = None
                    if m_id:
                        relic_set_ids.add(m_id)
            if relic_set_ids:
                obs_spd = float(snap.get("speed") or 0.0)
                obs_ad = extra.get("ActionDelay")
                if obs_spd >= 120.0 and obs_ad is not None:
                    init_dist = float(obs_ad) * obs_spd
                    has_vonwacq = 308 in relic_set_ids
                    # 翁瓦克开局提前 40% (dist <= 6001)
                    if has_vonwacq and init_dist <= 6050.0:
                        score += 50.0
                    elif has_vonwacq and init_dist > 9000.0:
                        score -= 50.0
                    elif (not has_vonwacq) and abs(init_dist - 6000.0) < 50.0 and float(extra.get("SPRatioBase") or 0.0) >= 0.049:
                        score -= 50.0
                if 325 in relic_set_ids:
                    obs_el_base = float(extra.get("ElationDamageAddedRatioBase") or 0.0)
                    score += 20.0 if obs_el_base >= 0.075 else -20.0
                if 130 in relic_set_ids:
                    obs_spd_pct = float(extra.get("SpeedAddedRatio") or 0.0)
                    score += 20.0 if obs_spd_pct >= 0.055 else -20.0

        if prof.name == canonical_name:
            score += 1e-6
        return score

    return max(cands, key=_score_profile).name


def extract_log_metadata(
    log_path: str,
    *,
    db: Optional[CharacterDB] = None,
    team_override: Optional[Sequence[str]] = None,
) -> LogMetadata:
    """扫描实机 JSONL，自动提取 stage_id、参战阵容、敌方 UID 映射、受击/阿哈/拉条目标与风行再动。"""
    char_db = db if db is not None else load_optional_char_db(DEFAULT_CHAR_DB_PATH)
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
    battle_started: bool = False
    v2_resists_raw: List[Tuple[float, Any, Any]] = []
    v2_mod_events_raw: List[Tuple[float, Any, Any, str, int, bool, Tuple[str, ...]]] = []
    v2_mod_timeline_raw: List[Tuple[int, float, str, Any, Any, str, int, bool, Tuple[str, ...]]] = []
    v2_rng_choices_raw: List[Dict[str, Any]] = []
    v2_aha_dmgs_raw: List[Tuple[float, Any, float]] = []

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

            if ev == "OnSetBattleLineup":
                roster_tracker.on_set_battle_lineup(data)
                sctx.avatar_names = roster_tracker.v2_avatar_names
            elif ev == "OnBattleBegin":
                battle_started = True
                roster_tracker.on_battle_begin(data)
                sctx.avatar_names = roster_tracker.v2_avatar_names
            elif ev == "OnUpdateWave":
                player_tracker.on_update_wave()
            elif ev == "OnUpdateTeamFormation":
                if data.get("team") == "Enemy":
                    sctx.v2_enemy_formation = {
                        int(e.get("uid") or 0)
                        for e in (data.get("entities") or ())
                        if isinstance(e, Mapping) and int(e.get("uid") or 0) > 0
                    }
            elif ev == "OnInitializeEnemy":
                if sctx.v2_enemy_formation is not None:
                    _init_ent = data.get("enemy") if isinstance(data.get("enemy"), Mapping) else data
                    _init_uid = int(_init_ent.get("uid") or 0) if isinstance(_init_ent, Mapping) else 0
                    if _init_uid > 0:
                        sctx.v2_enemy_formation.add(_init_uid)
                if not battle_started:
                    roster_tracker.on_wave0_initialize_enemy(data, sctx)
                else:
                    roster_tracker.on_initialize_enemy(data, sctx)
            elif ev == "OnTurnBegin":
                battle_started = True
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
            elif ev == "OnModifierResist":
                v2_resists_raw.append((round(sctx.cur_av, 2), data.get("attacker"), data.get("target")))
                v2_mod_timeline_raw.append(
                    (
                        int(data.get("seq") or obj.get("index") or len(v2_mod_timeline_raw)),
                        round(sctx.cur_av, 2),
                        "RESIST",
                        data.get("attacker"),
                        data.get("target"),
                        "",
                        0,
                        False,
                        tuple(str(f) for f in (data.get("flags") or ()) if f),
                    )
                )
            elif ev in ("OnModifierAdd", "OnModifierStack"):
                m_name_raw = str(data.get("modifier_name") or "")
                m_layer_raw = int(data.get("layer") or 0)
                m_is_stack = ev == "OnModifierStack"
                m_flags_raw = tuple(str(f) for f in (data.get("behavior_flags") or ()) if f)
                v2_mod_events_raw.append(
                    (
                        round(sctx.cur_av, 2),
                        data.get("caster"),
                        data.get("owner"),
                        m_name_raw,
                        m_layer_raw,
                        m_is_stack,
                        m_flags_raw,
                    )
                )
                v2_mod_timeline_raw.append(
                    (
                        int(data.get("seq") or obj.get("index") or len(v2_mod_timeline_raw)),
                        round(sctx.cur_av, 2),
                        "ADD",
                        data.get("caster"),
                        data.get("owner"),
                        m_name_raw,
                        m_layer_raw,
                        m_is_stack,
                        m_flags_raw,
                    )
                )
            elif ev == "OnRngChoice":
                v2_rng_choices_raw.append(dict(data))
            elif ev == "OnUseSkill":
                av_ent = data.get("avatar") or {}
                skill = data.get("skill") or {}
                sk_type = str(skill.get("type") or "")
                if not battle_started:
                    if av_ent.get("team") == "Player" and sk_type == "Maze":
                        uid = int(av_ent.get("uid") or 0)
                        if uid > 0 and uid not in roster_tracker.v2_maze_skill_uids:
                            roster_tracker.v2_maze_skill_uids.append(uid)
                    continue
                player_tracker.flush_pending_q_break()
                player_tracker.flush_pending_player_atk()
                if sctx.cur_turn_owner_team is None:
                    if aha_tracker.cur_none_ally_chips:
                        _flush_turn()
                    aha_tracker.cur_none_had_skill = True
                if av_ent.get("team") == "Enemy":
                    enemy_tracker.on_v2_enemy_use_skill(
                        int(av_ent.get("uid") or 0),
                        data,
                        sctx.cur_av,
                        char_db,
                        avatar_names=roster_tracker.v2_avatar_names,
                    )
                elif av_ent.get("team") == "Player":
                    in_enemy_action_ad_window = False
                    enemy_tracker.pause_if_active(sctx.cur_av)
                    uid = int(av_ent.get("uid") or 0)
                    sk_id = int(skill.get("skill_config_id") or 0)
                    if pending_bomb_shake is not None and pending_bomb_shake[1] == uid and sk_type in ("Ultra", "Normal", "BPSkill"):
                        pending_bomb_shake = None
                    active_bomb_uid = uid if sk_id == 700005 else 0
                    roster_tracker.on_player_use_skill(uid, sk_id)
                    cname = (
                        f"BattleEvent_{sk_id // 100}"
                        if (uid == 0 and sk_id >= 1000000)
                        else _resolve_uid_name(uid, char_db, avatar_names=roster_tracker.v2_avatar_names)
                    )
                    player_tracker.on_player_use_skill(
                        sctx.cur_av,
                        uid,
                        cname,
                        sk_type,
                        sk_id,
                        v2_selected_target=data.get("selected_target"),
                        v2_targets=data.get("targets"),
                        char_db=char_db,
                        avatar_names=roster_tracker.v2_avatar_names,
                    )
            elif ev == "OnDamage":
                if not battle_started:
                    continue
                player_tracker.on_any_damage_for_random_config(data, sctx.cur_av)
                atk_ent = data.get("attacker") or {}
                atk_detail = data.get("attacker_detail") or {}
                atk_team = atk_ent.get("team")
                if atk_detail.get("entity_type") == "BattleEvent":
                    tgt_ent = data.get("target") or {}
                    if tgt_ent.get("team") == "Enemy":
                        v2_aha_dmgs_raw.append(
                            (round(sctx.cur_av, 2), tgt_ent, float(data.get("damage") or 0.0))
                        )
                    continue
                if atk_team == "Enemy":
                    enemy_tracker.on_v2_enemy_damage(
                        data,
                        sctx.cur_av,
                        char_db,
                        avatar_names=roster_tracker.v2_avatar_names,
                    )
                elif atk_team != "Neutral":
                    roster_tracker.on_damage_for_init_hp(data)
                    player_tracker.on_damage(data, sctx.cur_av, _parse_log_time_ms(obj.get("time")), sctx.last_enemy_hp, sctx=sctx)
            elif ev == "OnStatChange":
                if not battle_started:
                    ent = data.get("entity") or {}
                    prop = data.get("property") or {}
                    uid = int(ent.get("uid") or 0)
                    ptype = prop.get("type")
                    val = float(prop.get("value", 0.0))
                    if ent.get("team") == "Enemy" and uid > 0:
                        if ptype == "CurrentStance":
                            roster_tracker.v2_pre_battle_stance.setdefault(uid, val)
                        elif ptype == "CurrentHP":
                            sctx.last_enemy_hp[uid] = val
                        elif ptype == "MaxHP" and val > 0.0:
                            roster_tracker.init_enemy_max_hp[uid] = val
                    continue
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
                    player_tracker.on_player_stat_change_ult(
                        uid,
                        ptype,
                        val,
                        char_db,
                        avatar_names=roster_tracker.v2_avatar_names,
                    )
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
                        max_sp = 0.0
                        for pb in roster_tracker.v2_pre_battle_team:
                            if int(pb.get("uid") or 0) == uid:
                                ps_pb = pb.get("panel_stats")
                                if isinstance(ps_pb, Mapping):
                                    raw_msp = ps_pb.get("MaxSP") or ps_pb.get("MaxSpecialSP")
                                    if raw_msp is not None and float(raw_msp) > 0.0:
                                        max_sp = float(raw_msp)
                                        break
                        if max_sp <= 0.0:
                            for sn in roster_tracker.v2_team_snapshots:
                                if int(sn.get("uid") or 0) == uid and sn.get("max_sp") is not None:
                                    max_sp = float(sn["max_sp"] or 0.0)
                                    if max_sp > 0.0:
                                        break
                        if max_sp <= 0.0:
                            max_sp = float((AVATAR_STATS.get(uid) or {}).get("max_energy") or 0.0)
                        if max_sp <= 0.0:
                            prof = char_db.get(uid)
                            if prof is not None:
                                max_sp = float(getattr(prof, "max_sp", 0) or 0)
                        min_ult_spend = (max_sp * 0.8) if max_sp > 0.0 else 50.0
                        if val < -max(1.0, min_ult_spend):
                            in_enemy_action_ad_window = False
                            enemy_tracker.pause_if_active(sctx.cur_av)
                        cname = _resolve_uid_name(uid, char_db, avatar_names=roster_tracker.v2_avatar_names)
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
                        enemy_tracker.on_player_speed_change(
                            uid,
                            val,
                            prev_spd,
                            sctx.cur_av,
                            char_db,
                            avatar_names=roster_tracker.v2_avatar_names,
                        )
                        sctx.last_player_spd[uid] = val
                    elif ptype == "CurrentHP":
                        prev = sctx.last_player_hp.get(uid)
                        if pending_bomb_shake is not None and pending_bomb_shake[1] == uid and prev is not None and val > prev + 1e-2:
                            _commit_pending_bomb_shake()
                        player_tracker.on_player_hp_neutral(uid, val, prev)
                        if enemy_tracker.cur_enemy_uid is not None:
                            enemy_tracker.on_player_hp_change(
                                uid,
                                val,
                                prev,
                                char_db,
                                avatar_names=roster_tracker.v2_avatar_names,
                            )
                        elif aha_tracker.is_active(sctx.cur_turn_owner_team) and prev is not None:
                            aha_tracker.on_player_hp_change(
                                uid,
                                val,
                                prev,
                                char_db,
                                avatar_names=roster_tracker.v2_avatar_names,
                            )
                        if prev is None or val >= prev * 0.40 or val <= 1.0 + 1e-2:
                            sctx.last_player_hp[uid] = val

    _flush_bomb_ad_streak()
    _flush_zero_ad_streak()
    _commit_pending_bomb_shake()
    player_tracker.flush_pending_player_atk()
    player_tracker.flush_bp_draw_carry()
    player_tracker.flush_active_elation_insert()
    player_tracker.flush_pending_neutral_enemy_hp()
    player_tracker.flush_pending_gluttony_shoot()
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
    pre_battle_by_uid: Dict[int, Mapping[str, Any]] = {}
    for pb in roster_tracker.v2_pre_battle_team:
        pu = int(pb.get("uid") or 0)
        if pu > 0:
            pre_battle_by_uid[pu] = pb
    snap_by_uid: Dict[int, Mapping[str, Any]] = {
        int(s.get("uid") or 0): s
        for s in roster_tracker.v2_team_snapshots
        if int(s.get("uid") or 0) > 0
    }

    if roster_tracker.v2_lineup_uids and not team_override:
        snap_profiles: Dict[int, str] = {}
        for snap in roster_tracker.v2_team_snapshots:
            su = int(snap.get("uid") or 0)
            if su > 0:
                pnm = _match_v2_team_profile(
                    snap,
                    char_db,
                    pre_battle=pre_battle_by_uid.get(su),
                    avatar_names=roster_tracker.v2_avatar_names,
                )
                if pnm:
                    snap_profiles[su] = pnm
        for su, pb in pre_battle_by_uid.items():
            if su not in snap_profiles:
                pnm = _match_v2_team_profile(
                    pb,
                    char_db,
                    pre_battle=pb,
                    avatar_names=roster_tracker.v2_avatar_names,
                )
                if pnm:
                    snap_profiles[su] = pnm
        team_uids = list(roster_tracker.v2_lineup_uids)
        team_names = [
            snap_profiles.get(u) or _resolve_uid_name(u, char_db, avatar_names=roster_tracker.v2_avatar_names)
            for u in team_uids
        ]
    else:
        team_uids, team_names = resolve_team_roster(
            char_db,
            roster_tracker.seen_uids,
            roster_tracker.inferred_slot_uids,
            roster_tracker.aoe_heal_slot_uids,
            roster_tracker.robin_s_init_ad,
            team_override,
        )

    v2_relic_sets_by_uid: Dict[int, List[Tuple[int, int]]] = {}
    for u in team_uids:
        pb = pre_battle_by_uid.get(u) or {}
        sn = snap_by_uid.get(u) or {}
        rba = roster_tracker.v2_relics_by_avatar.get(u) or {}
        has_explicit_relics = (
            ("relic_sets" in pb)
            or ("relics" in pb)
            or ("relic_sets" in sn)
            or ("relics" in sn)
            or ("sets" in rba)
            or ("pieces" in rba)
        )
        if not has_explicit_relics:
            continue
        if "relic_sets" in pb:
            raw_sets = pb.get("relic_sets")
        elif "relic_sets" in sn:
            raw_sets = sn.get("relic_sets")
        else:
            raw_sets = rba.get("sets")
        v2_relic_sets_by_uid[u] = extract_relic_set_pairs(raw_sets)

    auto_extra_maze_buff_ids, v2_entry_elem, v2_entry_toughness, v2_entry_actor_uid = (
        resolve_v2_maze_buffs_and_entry(
            roster_tracker.v2_maze_buff_ids,
            team_uids,
            roster_tracker.v2_wave0_max_stance,
            roster_tracker.v2_pre_battle_stance,
        )
    )
    from simulator.vm.loader import GameDataLoader

    enh_skill_map = GameDataLoader().get_enhanced_skill_ids()
    enhanced_avatars = {
        int(uid)
        for uid, sks in roster_tracker.observed_skill_ids.items()
        if sks & enh_skill_map.get(int(uid), set())
    } | set(roster_tracker.v2_enhanced_ids)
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
    if v2_entry_elem is not None:
        entry_element = v2_entry_elem
        if roster_tracker.v2_pre_battle_stance:
            has_delta = any(
                float(roster_tracker.v2_wave0_max_stance.get(eu, 0.0) or 0.0) > float(st) > 0.0
                for eu, st in roster_tracker.v2_pre_battle_stance.items()
            )
            if has_delta:
                entry_toughness = v2_entry_toughness
    if v2_entry_actor_uid is not None:
        entry_actor_uid = v2_entry_actor_uid
    if roster_tracker.v2_has_explicit_entry_element:
        entry_element = roster_tracker.v2_explicit_entry_element
    if roster_tracker.v2_explicit_entry_toughness is not None:
        entry_toughness = roster_tracker.v2_explicit_entry_toughness
    if roster_tracker.v2_explicit_entry_actor_uid is not None:
        entry_actor_uid = roster_tracker.v2_explicit_entry_actor_uid

    v2_has_explicit_technique_users = roster_tracker.v2_explicit_technique_uids is not None
    technique_users_from_log: Tuple[str, ...] = ()
    if v2_has_explicit_technique_users:
        assert roster_tracker.v2_explicit_technique_uids is not None
        tech_names: List[str] = []
        for u in roster_tracker.v2_explicit_technique_uids:
            nm = _resolve_uid_name(u, char_db, avatar_names=roster_tracker.v2_avatar_names)
            if nm and nm not in tech_names:
                tech_names.append(nm)
        technique_users_from_log = tuple(tech_names)
    else:
        mb_set = set(roster_tracker.v2_maze_buff_ids)
        skill_uid_set = set(roster_tracker.v2_maze_skill_uids)
        tech_names = []
        for u in team_uids:
            if u in skill_uid_set or (u * 100 + 1) in mb_set:
                nm = _resolve_uid_name(u, char_db, avatar_names=roster_tracker.v2_avatar_names)
                if nm and nm not in tech_names:
                    tech_names.append(nm)
        technique_users_from_log = tuple(tech_names)

    def _resolve_resist_name(ent: Any) -> str:
        if not isinstance(ent, Mapping):
            return ""
        if str(ent.get("entity_type") or "") == "Snapshot":
            return ""
        team_tag = ent.get("team")
        u = int(ent.get("uid") or 0)
        if team_tag == "Enemy":
            return enemy_uid_map.get(u, str(ent.get("name") or ""))
        if team_tag == "Player":
            if bool(ent.get("is_servant")) or u >= 10000:
                return SERVANT_NAMES.get(u, str(ent.get("name") or ""))
            return _resolve_uid_name(u, char_db, avatar_names=roster_tracker.v2_avatar_names)
        return str(ent.get("name") or "")

    v2_modifier_resists: Tuple[Tuple[float, str, str], ...] = tuple(
        (r_av, _resolve_resist_name(r_atk), _resolve_resist_name(r_tgt))
        for r_av, r_atk, r_tgt in v2_resists_raw
        if _resolve_resist_name(r_tgt)
    )
    mod_events_list: List[Tuple[float, str, str, str, int, bool, Tuple[str, ...]]] = []
    for m_av, m_caster, m_owner, mod_name, m_layer, is_stack, bflags in v2_mod_events_raw:
        if not mod_name:
            continue
        m_owner_name = _resolve_resist_name(m_owner)
        if not m_owner_name:
            continue
        if (
            not is_stack
            and mod_events_list
            and mod_events_list[-1][5] is True
            and (
                mod_events_list[-1][0],
                mod_events_list[-1][2],
                mod_events_list[-1][3],
                mod_events_list[-1][4],
            ) == (m_av, m_owner_name, mod_name, m_layer)
        ):
            continue
        mod_events_list.append(
            (
                m_av,
                _resolve_resist_name(m_caster),
                m_owner_name,
                mod_name,
                m_layer,
                is_stack,
                bflags,
            )
        )
    v2_modifier_events: Tuple[Tuple[float, str, str, str, int, bool, Tuple[str, ...]], ...] = tuple(mod_events_list)
    v2_has_modifier_stream = bool(v2_modifier_events)
    timeline_list: List[Tuple[int, float, str, str, str, str, int, Tuple[str, ...]]] = []
    last_add_key: Optional[Tuple[float, str, str, int]] = None
    last_add_is_stack = False
    for t_seq, t_av, t_kind, t_caster, t_owner, t_mod_name, t_layer, t_is_stack, t_flags in v2_mod_timeline_raw:
        if t_kind == "ADD" and not t_mod_name:
            continue
        t_owner_name = _resolve_resist_name(t_owner)
        if not t_owner_name:
            continue
        t_caster_name = _resolve_resist_name(t_caster)
        if t_kind == "ADD":
            cur_add_key = (t_av, t_owner_name, t_mod_name, t_layer)
            if (not t_is_stack) and last_add_is_stack and last_add_key == cur_add_key:
                continue
            last_add_key = cur_add_key
            last_add_is_stack = t_is_stack
        else:
            last_add_key = None
            last_add_is_stack = False
        timeline_list.append(
            (
                t_seq,
                t_av,
                t_kind,
                t_caster_name,
                t_owner_name,
                t_mod_name,
                t_layer,
                t_flags,
            )
        )
    v2_modifier_timeline: Tuple[Tuple[int, float, str, str, str, str, int, Tuple[str, ...]], ...] = tuple(timeline_list)
    seen_ww_events = set(enemy_tracker.windwalk_events)
    for m_av, m_caster, m_owner, mod_name, _m_layer, _is_stack, _bflags in v2_mod_events_raw:
        if (
            mod_name == "MCommon_FastAction"
            and isinstance(m_owner, Mapping)
            and m_owner.get("team") == "Enemy"
        ):
            eu = int(m_owner.get("uid") or 0)
            caster_eu = int(m_caster.get("uid") or 0) if isinstance(m_caster, Mapping) else 0
            # 仅自身触发的风行再动记入 windwalk_events；友方技能赋予的 MCommon_FastAction 由施法者 ConfigAbility 原生施加
            if eu > 0 and (caster_eu == 0 or caster_eu == eu):
                enemy_tracker.windwalk_enemy_uids.add(eu)
                ww_key = (m_av, eu)
                if ww_key not in seen_ww_events:
                    seen_ww_events.add(ww_key)
                    enemy_tracker.windwalk_events.append(ww_key)
    v2_pre_tech_initial_energies: Dict[int, float] = {}
    for snap in roster_tracker.v2_team_snapshots:
        su = int(snap.get("uid") or 0)
        if su <= 0:
            continue
        ps = (pre_battle_by_uid.get(su) or {}).get("panel_stats")
        if "pre_tech_initial_sp" in snap and snap["pre_tech_initial_sp"] is not None:
            v2_pre_tech_initial_energies[su] = float(snap["pre_tech_initial_sp"])
        elif isinstance(ps, Mapping) and "CurrentSP" in ps and ps["CurrentSP"] is not None:
            v2_pre_tech_initial_energies[su] = float(ps["CurrentSP"])
        elif (
            isinstance(ps, Mapping)
            and roster_tracker.max_cycles == 0
            and float(ps.get("MaxSP") or 0.0) > 0.0
            and "CurrentSP" not in ps
        ):
            v2_pre_tech_initial_energies[su] = 0.0
        elif (
            roster_tracker.max_cycles == 0
            and not technique_users_from_log
            and not roster_tracker.v2_maze_skill_uids
            and snap.get("initial_sp") is not None
        ):
            v2_pre_tech_initial_energies[su] = float(snap["initial_sp"])
    for su, pb in pre_battle_by_uid.items():
        if su in v2_pre_tech_initial_energies:
            continue
        ps = pb.get("panel_stats")
        if isinstance(ps, Mapping) and "CurrentSP" in ps and ps["CurrentSP"] is not None:
            v2_pre_tech_initial_energies[su] = float(ps["CurrentSP"])
        elif (
            isinstance(ps, Mapping)
            and roster_tracker.max_cycles == 0
            and float(ps.get("MaxSP") or 0.0) > 0.0
            and "CurrentSP" not in ps
        ):
            v2_pre_tech_initial_energies[su] = 0.0
    v2_aha_damages: Dict[float, List[Tuple[str, float]]] = {}
    for a_av, a_tgt, a_dmg in v2_aha_dmgs_raw:
        tname = _resolve_resist_name(a_tgt)
        if tname:
            v2_aha_damages.setdefault(a_av, []).append((tname, a_dmg))
    team_leader_name = (
        _resolve_uid_name(entry_actor_uid, char_db, avatar_names=roster_tracker.v2_avatar_names)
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
    battle_event_actions: Tuple[Tuple[float, int, int, Optional[str]], ...] = tuple(
        (b_av, b_id, b_sid, enemy_uid_map.get(b_euid) if b_euid is not None else None)
        for b_av, b_id, b_sid, b_euid in player_tracker.battle_event_actions_raw
    )
    v2_enemy_friend_targets: Tuple[Tuple[float, str, int, str], ...] = tuple(
        (f_av, enemy_uid_map[f_euid], f_sid, enemy_uid_map[f_tgt])
        for f_av, f_euid, f_sid, f_tgt in enemy_tracker.v2_enemy_friend_targets
        if f_euid in enemy_uid_map and f_tgt in enemy_uid_map
    )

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
        schema_version=roster_tracker.schema_version,
        maze_buff_ids=tuple(roster_tracker.v2_maze_buff_ids),
        auto_extra_maze_buff_ids=auto_extra_maze_buff_ids,
        technique_users_from_log=technique_users_from_log,
        v2_avatar_names=dict(roster_tracker.v2_avatar_names),
        v2_team_snapshots=tuple(roster_tracker.v2_team_snapshots),
        v2_pre_battle_team=tuple(roster_tracker.v2_pre_battle_team),
        v2_relic_sets_by_uid=v2_relic_sets_by_uid,
        v2_modifier_resists=v2_modifier_resists,
        v2_has_modifier_stream=v2_has_modifier_stream,
        v2_modifier_events=v2_modifier_events,
        v2_modifier_timeline=v2_modifier_timeline,
        v2_rng_choices=tuple(v2_rng_choices_raw),
        v2_pre_tech_initial_energies=v2_pre_tech_initial_energies,
        v2_aha_damages=v2_aha_damages,
        v2_has_explicit_technique_users=v2_has_explicit_technique_users,
        v2_entry_element=roster_tracker.v2_explicit_entry_element,
        v2_entry_toughness=roster_tracker.v2_explicit_entry_toughness,
        v2_entry_actor_uid=roster_tracker.v2_explicit_entry_actor_uid,
        battle_event_actions=battle_event_actions,
        v2_enemy_friend_targets=v2_enemy_friend_targets,
    )
