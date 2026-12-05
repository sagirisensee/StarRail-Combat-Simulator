# coding: utf-8
"""从战斗 JSONL 单遍扫描过程中按机制隔离的状态追踪器（Tracker）。"""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any, Dict, FrozenSet, List, Mapping, Optional, Set, Tuple

from simulator.db.character_db import CharacterDB
from simulator.vm.reconcile.metadata_post import PlayerAttackRecord
from simulator.vm.reconcile.models import (
    AhaTurnRecord,
    EnemyHitRecord,
    _get_avatar_bounce_insert_uids,
    _get_avatar_damage_types,
    _get_avatar_skill_effects,
    _get_avatar_skill_target_info,
    _get_avatar_skill_trigger_keys,
    _get_servant_bounce_skill_ids,
    _get_servant_skill_effects,
    _resolve_uid_name,
)


@dataclass
class StreamContext:
    """流式扫描期间各 Tracker 共享的时间与属性快照上下文。"""

    char_db: CharacterDB
    cur_av: float = 0.0
    cur_turn_owner_team: Optional[str] = None
    last_enemy_hp: Dict[int, float] = field(default_factory=dict)
    enemy_speed: Dict[int, float] = field(default_factory=dict)
    enemy_delay: Dict[int, float] = field(default_factory=dict)
    enemy_inactive_benched_euids: Set[int] = field(default_factory=set)
    enemy_hp_mirror_ghosts: Set[int] = field(default_factory=set)
    enemy_direct_hit_euids: Set[int] = field(default_factory=set)
    last_player_hp: Dict[int, float] = field(default_factory=dict)
    last_player_sp: Dict[int, float] = field(default_factory=dict)
    last_player_spd: Dict[int, float] = field(default_factory=dict)
    enemy_hp_at_turn_end_raw: Dict[Tuple[float, int], float] = field(default_factory=dict)
    v2_enemy_formation: Optional[Set[int]] = None
    avatar_names: Dict[int, str] = field(default_factory=dict)


class RosterAndSpawnTracker:
    """追踪关卡号、站位顺序、初始敌方、波次召唤与开局秘技削韧采样。"""

    def __init__(self) -> None:
        self.stage_id: int = 0
        self.seen_uids: List[int] = []
        self.seen_uid_set: Set[int] = set()
        self.initial_enemy_uids: List[int] = []
        self.seen_init_enemy_uids: Set[int] = set()
        self.spawn_events_raw: List[Tuple[int, str]] = []
        self.enemy_spawns: List[Tuple[float, int, str]] = []
        self.gluttony_locked_euids: Set[int] = set()
        self.gluttony_revived_euids: Set[int] = set()
        self.saw_first_init_enemy: bool = False
        self.in_aoe_heal_window: bool = False
        self.aoe_heal_slot_uids: List[int] = []
        self.inferred_slot_uids: List[int] = []
        self.robin_s_init_ad: float = 0.0
        self.first_skill_info: Optional[Tuple[int, int]] = None
        self.first_skill_done: bool = False
        self.first_skill_stance_obs: Dict[int, float] = {}
        self.init_enemy_first_stance: Dict[int, Tuple[int, int, float, int]] = {}
        self.init_stance_seen_euids: Set[int] = set()
        self.init_enemy_first_hp: Dict[int, float] = {}
        self.init_enemy_max_hp: Dict[int, float] = {}
        self.init_enemy_first_dmg: Dict[int, float] = {}
        self._pending_first_hp_euid: Optional[int] = None
        self.pre_skill_stance_obs: Dict[int, float] = {}
        self.pre_skill_stance_step: Dict[int, float] = {}
        self.pre_skill_dmg_attacker_uid: Optional[int] = None
        self.pre_skill_dmg_type: str = ""
        self.player_obs_speeds: Dict[int, List[float]] = {}
        self.observed_skill_ids: Dict[int, Set[int]] = {}
        self._seen_first_turn: bool = False
        self._cur_turn_owner_team: Optional[str] = None
        self._cur_turn_owner_uid: int = 0
        self._turn_ad_recorded_uids: Set[int] = set()
        self.schema_version: int = 2
        self.max_cycles: int = -1
        self.v2_lineup_uids: List[int] = []
        self.v2_maze_buff_ids: List[int] = []
        self.v2_maze_skill_uids: List[int] = []
        self.v2_team_snapshots: List[Mapping[str, Any]] = []
        self.v2_pre_battle_team: List[Dict[str, Any]] = []
        self.v2_relics_by_avatar: Dict[int, Mapping[str, Any]] = {}
        self.v2_enhanced_ids: Set[int] = set()
        self.v2_avatar_names: Dict[int, str] = {}
        self.v2_wave0_enemies: List[Mapping[str, Any]] = []
        self.v2_wave0_max_stance: Dict[int, float] = {}
        self.v2_pre_battle_stance: Dict[int, float] = {}
        self.v2_explicit_technique_uids: Optional[List[int]] = None
        self.v2_has_explicit_entry_element: bool = False
        self.v2_explicit_entry_element: Optional[str] = None
        self.v2_explicit_entry_toughness: Optional[float] = None
        self.v2_explicit_entry_actor_uid: Optional[int] = None

    def _record_seen_uid(self, uid: int) -> None:
        if uid and uid not in self.seen_uid_set:
            self.seen_uid_set.add(uid)
            self.seen_uids.append(uid)

    def _merge_maze_buff_ids(self, buff_ids: Any) -> None:
        for raw_id in buff_ids or ():
            bid = int(raw_id or 0)
            if bid > 0 and bid not in self.v2_maze_buff_ids:
                self.v2_maze_buff_ids.append(bid)

    def _record_v2_avatar_name(self, raw_uid: Any, raw_name: Any) -> None:
        try:
            u_i = int(raw_uid or 0)
        except (TypeError, ValueError):
            return
        nm = str(raw_name or "").strip()
        if u_i > 0 and nm and u_i not in self.v2_avatar_names:
            self.v2_avatar_names[u_i] = nm

    def _record_v2_enhanced_id(self, raw_uid: Any, raw_enh_id: Any) -> None:
        try:
            u_i = int(raw_uid or 0)
            ev_i = int(raw_enh_id or 0)
        except (TypeError, ValueError):
            return
        if u_i > 0 and ev_i > 0:
            self.v2_enhanced_ids.add(u_i)

    def on_set_battle_lineup(self, data: Mapping[str, Any]) -> None:
        avatars = [a for a in (data.get("avatars") or ()) if isinstance(a, Mapping)]
        if avatars:
            self.v2_lineup_uids = []
            for a in avatars:
                uid = int(a.get("id") or 0)
                self._record_v2_avatar_name(uid, a.get("name"))
                if uid > 0 and uid not in self.v2_lineup_uids:
                    self.v2_lineup_uids.append(uid)
                    self._record_seen_uid(uid)
        raw_enh = data.get("enhanced_ids")
        if isinstance(raw_enh, Mapping):
            for raw_u, raw_ev in raw_enh.items():
                self._record_v2_enhanced_id(raw_u, raw_ev)
        raw_rba = data.get("relics_by_avatar")
        if isinstance(raw_rba, Mapping):
            for raw_u, raw_rinfo in raw_rba.items():
                if not isinstance(raw_rinfo, Mapping):
                    continue
                try:
                    u_i = int(raw_u or 0)
                except (TypeError, ValueError):
                    continue
                if u_i > 0:
                    self.v2_relics_by_avatar[u_i] = dict(raw_rinfo)
        pb_team = [dict(t) for t in (data.get("team_pre_battle") or ()) if isinstance(t, Mapping)]
        if pb_team:
            pb_team.sort(key=lambda t: int(t.get("slot") or 0))
            self.v2_pre_battle_team = pb_team
            for t in pb_team:
                self._record_v2_avatar_name(t.get("uid"), t.get("name"))
                self._record_v2_enhanced_id(t.get("uid"), t.get("enhanced_id"))
            if not self.v2_lineup_uids:
                for t in pb_team:
                    uid = int(t.get("uid") or 0)
                    if uid > 0 and uid not in self.v2_lineup_uids:
                        self.v2_lineup_uids.append(uid)
                        self._record_seen_uid(uid)
        self._merge_maze_buff_ids(data.get("maze_buff_ids"))

    def on_wave0_initialize_enemy(self, data: Mapping[str, Any], sctx: StreamContext) -> None:
        enemy = data.get("enemy") or {}
        euid = int(enemy.get("uid") or 0)
        props = (enemy.get("base_stats") or {}).get("properties") or {}
        if euid:
            if euid not in self.seen_init_enemy_uids:
                self.seen_init_enemy_uids.add(euid)
                self.initial_enemy_uids.append(euid)
            if "CurrentHP" in props:
                sctx.last_enemy_hp[euid] = float(props["CurrentHP"])
                if euid not in self.init_enemy_first_hp:
                    self.init_enemy_first_hp[euid] = float(props["CurrentHP"])
            if "MaxStance" in props and float(props["MaxStance"]) > 0.0:
                self.v2_wave0_max_stance[euid] = float(props["MaxStance"])

    def on_battle_begin(self, data: Mapping[str, Any]) -> None:
        self.stage_id = int(data.get("stage_id") or 0)
        self.schema_version = max(self.schema_version, int(data.get("schema_version") or 2))
        if data.get("max_cycles") is not None:
            self.max_cycles = int(data["max_cycles"])
        self._merge_maze_buff_ids(data.get("maze_buff_ids"))
        team = [dict(t) for t in (data.get("team") or ()) if isinstance(t, Mapping)]
        if team:
            team.sort(key=lambda t: int(t.get("slot") or 0))
            self.v2_team_snapshots = team
            lineup_uids: List[int] = []
            for t in team:
                uid = int(t.get("uid") or 0)
                self._record_v2_avatar_name(uid, t.get("name"))
                self._record_v2_enhanced_id(uid, t.get("enhanced_id"))
                if uid > 0 and uid not in lineup_uids:
                    lineup_uids.append(uid)
                    self._record_seen_uid(uid)
            if lineup_uids:
                self.v2_lineup_uids = lineup_uids
        pb_team = [dict(t) for t in (data.get("pre_battle_team") or ()) if isinstance(t, Mapping)]
        if pb_team:
            pb_team.sort(key=lambda t: int(t.get("slot") or 0))
            self.v2_pre_battle_team = pb_team
            for t in pb_team:
                self._record_v2_avatar_name(t.get("uid"), t.get("name"))
                self._record_v2_enhanced_id(t.get("uid"), t.get("enhanced_id"))
        elif (
            not self.v2_pre_battle_team
            and team
            and any(isinstance(t.get("panel_stats"), Mapping) and bool(t.get("panel_stats")) for t in team)
        ):
            synth_pb: List[Dict[str, Any]] = []
            for t in team:
                entry: Dict[str, Any] = {}
                for k in (
                    "slot",
                    "uid",
                    "name",
                    "level",
                    "promotion",
                    "rank",
                    "enhanced_id",
                    "light_cone_id",
                    "light_cone_rank",
                    "panel_stats",
                    "relic_sets",
                    "relic_set_stats",
                    "relics",
                ):
                    if k in t:
                        entry[k] = t[k]
                synth_pb.append(entry)
            self.v2_pre_battle_team = synth_pb
        wave0 = [dict(w) for w in (data.get("wave0_enemies") or ()) if isinstance(w, Mapping)]
        if wave0:
            self.v2_wave0_enemies = wave0
            for w in wave0:
                euid = int(w.get("uid") or 0)
                if euid and euid not in self.seen_init_enemy_uids:
                    self.seen_init_enemy_uids.add(euid)
                    self.initial_enemy_uids.append(euid)
                props = ((w.get("base_stats") or {}).get("properties") or {})
                if euid and "MaxStance" in props and float(props["MaxStance"]) > 0.0:
                    self.v2_wave0_max_stance.setdefault(euid, float(props["MaxStance"]))
        if "technique_users" in data and isinstance(data["technique_users"], list):
            self.v2_explicit_technique_uids = [int(x) for x in data["technique_users"] if int(x or 0) > 0]
        if "entry_element" in data:
            self.v2_has_explicit_entry_element = True
            self.v2_explicit_entry_element = str(data["entry_element"]) if data["entry_element"] else None
        if "entry_toughness" in data and data["entry_toughness"] is not None:
            self.v2_explicit_entry_toughness = float(data["entry_toughness"])
        if "entry_actor_uid" in data and data["entry_actor_uid"] is not None:
            self.v2_explicit_entry_actor_uid = int(data["entry_actor_uid"])

    def on_initialize_enemy(self, data: Mapping[str, Any], sctx: StreamContext) -> None:
        self.saw_first_init_enemy = True
        enemy = data.get("enemy") or {}
        euid = int(enemy.get("uid") or 0)
        eid = int(enemy.get("id") or 0)
        ename = str(enemy.get("name") or "")
        props = (enemy.get("base_stats") or {}).get("properties") or {}
        if euid:
            sctx.enemy_hp_mirror_ghosts.discard(euid)
            sctx.enemy_direct_hit_euids.discard(euid)
        if euid and "CurrentHP" in props:
            sctx.last_enemy_hp[euid] = float(props["CurrentHP"])
        if euid and ename:
            self.spawn_events_raw.append((euid, ename))
        if eid and ename:
            self.enemy_spawns.append((round(sctx.cur_av, 2), eid, ename))

    def on_turn_begin_before_flush(self) -> None:
        if self.in_aoe_heal_window and len(self.aoe_heal_slot_uids) >= 2 and not self.inferred_slot_uids:
            self.inferred_slot_uids = list(self.aoe_heal_slot_uids)
        self.in_aoe_heal_window = False

    def on_turn_begin_after_flush(self, turn_owner: Any = None) -> None:
        self._seen_first_turn = True
        self._turn_ad_recorded_uids.clear()
        if isinstance(turn_owner, dict):
            self._cur_turn_owner_team = turn_owner.get("team")
            self._cur_turn_owner_uid = int(turn_owner.get("uid") or 0)
        else:
            self._cur_turn_owner_team = None
            self._cur_turn_owner_uid = 0
        if self.first_skill_info is not None and not self.first_skill_done:
            self.first_skill_done = True

    def on_player_use_skill(self, uid: int, sk_id: int) -> None:
        self._record_seen_uid(uid)
        if uid and sk_id > 0:
            self.observed_skill_ids.setdefault(uid, set()).add(int(sk_id))
        if not self.first_skill_done:
            if self.first_skill_info is None and sk_id > 0:
                self.first_skill_info = (sk_id, uid)
            elif self.first_skill_info is not None:
                self.first_skill_done = True
        sk_tgt_type, _ = _get_avatar_skill_target_info(sk_id)
        sk_eff = _get_avatar_skill_effects().get(sk_id, "")
        if (
            not self.inferred_slot_uids
            and sk_tgt_type in ("AllTeamMember", "AllTeamMemberWithUnselectable", "AllTeamMemberWithDead")
            and sk_eff in ("Restore", "Support", "Defence")
        ):
            self.in_aoe_heal_window = True
            self.aoe_heal_slot_uids = []
        else:
            self.in_aoe_heal_window = False

    def on_enemy_stat_change(
        self,
        uid: int,
        ptype: Any,
        val: float,
        cur_player_sk_info: Optional[Tuple[int, int, int]],
    ) -> None:
        if not self.saw_first_init_enemy and uid not in self.seen_init_enemy_uids:
            self.seen_init_enemy_uids.add(uid)
            self.initial_enemy_uids.append(uid)
        if (
            ptype == "CurrentStance"
            and self.first_skill_info is not None
            and not self.first_skill_done
            and val > 0.0
            and uid not in self.first_skill_stance_obs
        ):
            self.first_skill_stance_obs[uid] = val
        if (
            ptype == "CurrentStance"
            and not self.spawn_events_raw
            and self.first_skill_info is None
            and val > 0.0
        ):
            if uid not in self.pre_skill_stance_obs:
                self.pre_skill_stance_obs[uid] = val
            elif uid not in self.pre_skill_stance_step and self.pre_skill_stance_obs[uid] > val + 1e-4:
                self.pre_skill_stance_step[uid] = self.pre_skill_stance_obs[uid] - val
        if (
            ptype == "CurrentStance"
            and not self.spawn_events_raw
            and cur_player_sk_info is not None
            and uid not in self.init_stance_seen_euids
        ):
            self.init_stance_seen_euids.add(uid)
            self.init_enemy_first_stance[uid] = (
                cur_player_sk_info[0],
                cur_player_sk_info[1],
                val,
                cur_player_sk_info[2],
            )
        if (
            ptype == "CurrentHP"
            and not self.spawn_events_raw
            and not self.saw_first_init_enemy
            and uid not in self.init_enemy_first_hp
            and val > 0.0
        ):
            self.init_enemy_first_hp[uid] = val
            self._pending_first_hp_euid = uid
        if ptype == "MaxHP" and val > 0.0 and uid in self.seen_init_enemy_uids:
            prev_mhp = self.init_enemy_max_hp.get(uid)
            if prev_mhp is None or val < prev_mhp:
                self.init_enemy_max_hp[uid] = val
        if ptype == "MaxHP" and uid in self.gluttony_locked_euids:
            self.gluttony_revived_euids.add(uid)
        elif ptype == "CurrentHP" and abs(val - 1.0) < 0.01:
            self.gluttony_locked_euids.add(uid)

    def on_damage_for_init_hp(self, data: Mapping[str, Any]) -> None:
        atk = data.get("attacker") or {}
        if self.first_skill_info is None and self.pre_skill_dmg_attacker_uid is None and atk.get("team") == "Player":
            uid_i = int(atk.get("uid") or 0)
            if uid_i:
                self.pre_skill_dmg_attacker_uid = uid_i
                self.pre_skill_dmg_type = str(data.get("type") or "")
        if self._pending_first_hp_euid is None:
            return
        if atk.get("team") != "Player":
            return
        euid = self._pending_first_hp_euid
        self._pending_first_hp_euid = None
        if euid not in self.init_enemy_first_dmg:
            self.init_enemy_first_dmg[euid] = float(data.get("damage") or 0.0)

    def on_player_stat_change(self, uid: int, ptype: Any, val: float, char_db: CharacterDB) -> None:
        if uid == 1512 and ptype == "ActionDelay" and self.robin_s_init_ad <= 0.0 and val > 0.0:
            self.robin_s_init_ad = val
        if ptype == "ActionDelay" and val > 10.0:
            is_initial = not self._seen_first_turn
            is_post_turn_reset = (
                self._cur_turn_owner_team == "Player"
                and self._cur_turn_owner_uid == uid
                and val > 20.0
            )
            if (is_initial or is_post_turn_reset) and uid not in self._turn_ad_recorded_uids:
                self._turn_ad_recorded_uids.add(uid)
                obs_spd = round(10000.0 / val, 6)
                cands = self.player_obs_speeds.setdefault(uid, [])
                if len(cands) < 3 and all(abs(x - obs_spd) > 1e-5 for x in cands):
                    cands.append(obs_spd)
        self._record_seen_uid(uid)
        if (
            ptype == "CurrentHP"
            and self.in_aoe_heal_window
            and not self.inferred_slot_uids
            and (uid in self.v2_avatar_names or char_db.get(uid) is not None)
            and uid not in self.aoe_heal_slot_uids
        ):
            self.aoe_heal_slot_uids.append(uid)


class EnemyTurnTracker:
    """追踪敌方回合内的多动拆段、我方受击、插队暂停恢复与风行/减速标记。"""

    def __init__(self) -> None:
        self.cur_enemy_uid: Optional[int] = None
        self.prev_enemy_turn: Optional[Tuple[float, int]] = None
        self.windwalk_enemy_uids: Set[int] = set()
        self.windwalk_events: List[Tuple[float, int]] = []
        self.cur_hit_order: List[str] = []
        self.cur_hit_set: Set[str] = set()
        self.cur_hit_counts: Dict[str, int] = {}
        self.cur_hit_dmgs: Dict[str, float] = {}
        self.cur_clamped_hp_names: Set[str] = set()
        self.cur_small_hp_drops: Dict[str, List[float]] = {}
        self.cur_sub_hits: List[str] = []
        self.cur_sub_actions: List[List[str]] = []
        self.cur_sub_sp_gains: Dict[str, int] = {}
        self.cur_sub_first_memo: Optional[str] = None
        self.cur_sub_pending_sp_owner: Optional[str] = None
        self.cur_sub_action_details: List[Tuple[List[str], Dict[str, int], Optional[str], List[str], Optional[str], int]] = []
        self.cur_small_heal_uids: Set[int] = set()
        self.cur_sp_gain_counts: Dict[str, int] = {}
        self.cur_first_memo_owner: Optional[str] = None
        self.pending_first_sp_owner: Optional[str] = None
        self.last_enemy_hit_sp: float = 0.0
        self.paused_enemy_ctx: Optional[Dict[str, Any]] = None
        self.slow_hits: Set[Tuple[float, str]] = set()
        self.enemy_hits: List[EnemyHitRecord] = []
        self.cur_v2_hit_targets: List[str] = []
        self.cur_v2_selected_target: Optional[str] = None
        self.cur_v2_skill_id: int = 0
        self.cur_sub_v2_targets: List[str] = []
        self.cur_sub_v2_selected: Optional[str] = None
        self.cur_sub_v2_skill_id: int = 0
        self.has_v2_enemy_events: bool = False
        self.v2_enemy_friend_targets: List[Tuple[float, int, int, int]] = []

    def clear_paused(self) -> None:
        self.paused_enemy_ctx = None

    def reset_turn_state(self) -> None:
        self.cur_enemy_uid = None
        self.cur_hit_order = []
        self.cur_hit_set = set()
        self.cur_hit_counts = {}
        self.cur_hit_dmgs = {}
        self.cur_clamped_hp_names = set()
        self.cur_small_hp_drops = {}
        self.cur_sub_hits = []
        self.cur_sub_actions = []
        self.cur_sub_sp_gains = {}
        self.cur_sub_first_memo = None
        self.cur_sub_pending_sp_owner = None
        self.cur_sub_action_details = []
        self.cur_small_heal_uids = set()
        self.cur_sp_gain_counts = {}
        self.cur_first_memo_owner = None
        self.pending_first_sp_owner = None
        self.last_enemy_hit_sp = 0.0
        self.cur_v2_hit_targets = []
        self.cur_v2_selected_target = None
        self.cur_v2_skill_id = 0
        self.cur_sub_v2_targets = []
        self.cur_sub_v2_selected = None
        self.cur_sub_v2_skill_id = 0
        self.has_v2_enemy_events = False

    @staticmethod
    def _resolve_v2_player_target_name(
        ref: Any,
        char_db: CharacterDB,
        avatar_names: Optional[Mapping[int, str]] = None,
    ) -> Optional[str]:
        if not isinstance(ref, Mapping) or ref.get("team") != "Player":
            return None
        if bool(ref.get("is_servant")):
            from simulator.golden.models import SERVANT_NAMES

            sv_id = int(ref.get("servant_id") or 0)
            nm = str(ref.get("name") or SERVANT_NAMES.get(sv_id) or "")
            return nm or None
        uid = int(ref.get("uid") or 0)
        return _resolve_uid_name(uid, char_db, avatar_names=avatar_names) if uid > 0 else None

    def _record_confirmed_hit(self, name: str, dmg_delta: float) -> None:
        if self.pending_first_sp_owner is not None:
            if self.pending_first_sp_owner != name and self.cur_first_memo_owner is None:
                self.cur_first_memo_owner = self.pending_first_sp_owner
            self.pending_first_sp_owner = None
        if self.cur_sub_pending_sp_owner is not None:
            if self.cur_sub_pending_sp_owner != name and self.cur_sub_first_memo is None:
                self.cur_sub_first_memo = self.cur_sub_pending_sp_owner
            self.cur_sub_pending_sp_owner = None
        if name not in self.cur_hit_set:
            self.cur_hit_set.add(name)
            self.cur_hit_order.append(name)
        self.cur_sub_hits.append(name)
        self.cur_hit_counts[name] = self.cur_hit_counts.get(name, 0) + 1
        self.cur_hit_dmgs[name] = self.cur_hit_dmgs.get(name, 0.0) + dmg_delta

    def flush_sub_action(self) -> None:
        if self.cur_sub_hits or self.cur_sub_sp_gains or self.cur_sub_v2_targets or self.cur_sub_v2_selected is not None:
            if self.cur_sub_pending_sp_owner is not None and not self.cur_sub_hits and self.cur_sub_first_memo is None:
                self.cur_sub_first_memo = self.cur_sub_pending_sp_owner
            if self.cur_sub_hits:
                self.cur_sub_actions.append(list(self.cur_sub_hits))
            self.cur_sub_action_details.append((
                list(self.cur_sub_hits),
                dict(self.cur_sub_sp_gains),
                self.cur_sub_first_memo,
                list(self.cur_sub_v2_targets),
                self.cur_sub_v2_selected,
                self.cur_sub_v2_skill_id,
            ))
        self.cur_sub_hits = []
        self.cur_sub_sp_gains = {}
        self.cur_sub_first_memo = None
        self.cur_sub_pending_sp_owner = None
        self.cur_small_hp_drops = {}
        self.cur_sub_v2_targets = []
        self.cur_sub_v2_selected = None
        self.cur_sub_v2_skill_id = 0

    def flush_turn(self, cur_av: float) -> bool:
        """若存在活跃敌方回合则结算并记录 EnemyHitRecord；返回是否为敌方回合。"""
        had_enemy = self.cur_enemy_uid is not None
        if self.cur_enemy_uid is not None:
            if self.pending_first_sp_owner is not None and not self.cur_hit_order and self.cur_first_memo_owner is None:
                self.cur_first_memo_owner = self.pending_first_sp_owner
            self.pending_first_sp_owner = None
            self.flush_sub_action()
            eff_hit_order = list(self.cur_hit_order)
            # 敌方多动中若先放全体 AoE 再放单体点名（如 Skill02 + Skill01 [+ Skill04]），将单体目标放在首位供 target_provider 精准锁定
            if len(self.cur_sub_actions) >= 2 and len(set(self.cur_sub_actions[0])) >= 2:
                st_subs = [sub[0] for sub in self.cur_sub_actions[1:] if len(set(sub)) == 1]
                if st_subs:
                    st_tgt = st_subs[0]
                    if st_tgt in eff_hit_order:
                        eff_hit_order.remove(st_tgt)
                    eff_hit_order.insert(0, st_tgt)
            elif len(self.cur_sub_actions) == 1 and len(self.cur_hit_dmgs) >= 2 and not self.cur_clamped_hp_names:
                # 全体主/副双倍率技能（如锁定单人高倍率重击 + 其余低倍率波及）：将承伤显著最高者置首作为主目标
                sorted_dmgs = sorted(self.cur_hit_dmgs.items(), key=lambda kv: kv[1], reverse=True)
                if sorted_dmgs[1][1] > 0.0 and sorted_dmgs[0][1] > sorted_dmgs[1][1] * 1.8:
                    prim = sorted_dmgs[0][0]
                    if prim in eff_hit_order:
                        eff_hit_order.remove(prim)
                    eff_hit_order.insert(0, prim)
            sub_recs: List[EnemyHitRecord] = []
            if len(self.cur_sub_action_details) >= 2:
                had_pheal = len(self.cur_small_heal_uids) >= 2
                for sub_hits, sub_sp, sub_fm, sub_v2_tgts, sub_v2_sel, sub_v2_sk_id in self.cur_sub_action_details:
                    sub_order: List[str] = []
                    sub_seen: Set[str] = set()
                    sub_counts: Dict[str, int] = {}
                    for nm in sub_hits:
                        if nm not in sub_seen:
                            sub_seen.add(nm)
                            sub_order.append(nm)
                        sub_counts[nm] = sub_counts.get(nm, 0) + 1
                    sub_recs.append(
                        EnemyHitRecord(
                            av=round(cur_av, 2),
                            enemy_uid=self.cur_enemy_uid,
                            hit_allies=sub_order,
                            hit_counts=sub_counts,
                            had_hp_drop=bool(sub_hits),
                            had_passive_heal=had_pheal,
                            sp_gain_counts=dict(sub_sp),
                            first_memo_owner=sub_fm,
                            v2_hit_targets=list(sub_v2_tgts),
                            v2_selected_target=sub_v2_sel,
                            v2_skill_id=sub_v2_sk_id,
                        )
                    )
            self.enemy_hits.append(
                EnemyHitRecord(
                    av=round(cur_av, 2),
                    enemy_uid=self.cur_enemy_uid,
                    hit_allies=eff_hit_order,
                    hit_counts=dict(self.cur_hit_counts),
                    had_hp_drop=bool(self.cur_hit_order),
                    had_passive_heal=len(self.cur_small_heal_uids) >= 2,
                    sp_gain_counts=dict(self.cur_sp_gain_counts),
                    first_memo_owner=self.cur_first_memo_owner,
                    sub_records=sub_recs,
                    v2_hit_targets=list(self.cur_v2_hit_targets),
                    v2_selected_target=self.cur_v2_selected_target,
                    v2_skill_id=self.cur_v2_skill_id,
                )
            )
        self.reset_turn_state()
        return had_enemy

    def pause_if_active(self, cur_av: float) -> None:
        if self.cur_enemy_uid is not None:
            paused_sub_actions = list(self.cur_sub_actions)
            paused_sub_details = list(self.cur_sub_action_details)
            if self.cur_sub_hits or self.cur_sub_sp_gains or self.cur_sub_v2_targets or self.cur_sub_v2_selected is not None:
                sub_fm = (
                    self.cur_sub_pending_sp_owner
                    if (self.cur_sub_pending_sp_owner is not None and not self.cur_sub_hits and self.cur_sub_first_memo is None)
                    else self.cur_sub_first_memo
                )
                if self.cur_sub_hits:
                    paused_sub_actions.append(list(self.cur_sub_hits))
                paused_sub_details.append((
                    list(self.cur_sub_hits),
                    dict(self.cur_sub_sp_gains),
                    sub_fm,
                    list(self.cur_sub_v2_targets),
                    self.cur_sub_v2_selected,
                    self.cur_sub_v2_skill_id,
                ))
            snap: Dict[str, Any] = {
                "av": round(cur_av, 2),
                "euid": self.cur_enemy_uid,
                "hit_order": list(self.cur_hit_order),
                "hit_set": set(self.cur_hit_set),
                "hit_counts": dict(self.cur_hit_counts),
                "hit_dmgs": dict(self.cur_hit_dmgs),
                "clamped_hp_names": set(self.cur_clamped_hp_names),
                "sub_actions": paused_sub_actions,
                "sub_details": paused_sub_details,
                "small_heal": set(self.cur_small_heal_uids),
                "sp_gains": dict(self.cur_sp_gain_counts),
                "first_memo": self.cur_first_memo_owner,
                "last_sp": self.last_enemy_hit_sp,
                "v2_hit_targets": list(self.cur_v2_hit_targets),
                "v2_selected_target": self.cur_v2_selected_target,
                "v2_skill_id": self.cur_v2_skill_id,
                "has_v2_enemy_events": self.has_v2_enemy_events,
            }
            self.flush_turn(cur_av)
            snap["rec_idx"] = len(self.enemy_hits) - 1
            self.paused_enemy_ctx = snap

    def _maybe_resume_paused(self, uid: int, cur_av: float) -> None:
        if (
            self.cur_enemy_uid is None
            and self.paused_enemy_ctx is not None
            and self.paused_enemy_ctx["euid"] == uid
            and abs(round(cur_av, 2) - self.paused_enemy_ctx["av"]) < 0.05
            and self.paused_enemy_ctx["rec_idx"] == len(self.enemy_hits) - 1
        ):
            self.enemy_hits.pop()
            ctx = self.paused_enemy_ctx
            self.cur_enemy_uid = ctx["euid"]
            self.cur_hit_order = list(ctx["hit_order"])
            self.cur_hit_set = set(ctx["hit_set"])
            self.cur_hit_counts = dict(ctx["hit_counts"])
            self.cur_hit_dmgs = dict(ctx.get("hit_dmgs") or {})
            self.cur_clamped_hp_names = set(ctx.get("clamped_hp_names") or ())
            self.cur_sub_actions = list(ctx["sub_actions"])
            self.cur_sub_action_details = list(ctx.get("sub_details") or [])
            self.cur_sub_hits = []
            self.cur_sub_sp_gains = {}
            self.cur_sub_first_memo = None
            self.cur_sub_pending_sp_owner = None
            self.cur_small_hp_drops = {}
            self.cur_small_heal_uids = set(ctx["small_heal"])
            self.cur_sp_gain_counts = dict(ctx["sp_gains"])
            self.cur_first_memo_owner = ctx["first_memo"]
            self.last_enemy_hit_sp = float(ctx["last_sp"])
            self.cur_v2_hit_targets = list(ctx.get("v2_hit_targets") or [])
            self.cur_v2_selected_target = ctx.get("v2_selected_target")
            self.cur_v2_skill_id = int(ctx.get("v2_skill_id") or 0)
            self.cur_sub_v2_targets = []
            self.cur_sub_v2_selected = None
            self.cur_sub_v2_skill_id = 0
            self.has_v2_enemy_events = bool(ctx.get("has_v2_enemy_events", False))
            self.paused_enemy_ctx = None

    def on_turn_begin_owner(self, owner: Any, cur_av: float) -> Optional[str]:
        if isinstance(owner, dict):
            team = owner.get("team")
            if team == "Enemy":
                euid = int(owner.get("uid") or 0)
                self.cur_enemy_uid = euid
                if (
                    self.prev_enemy_turn is not None
                    and abs(self.prev_enemy_turn[0] - cur_av) < 0.05
                    and self.prev_enemy_turn[1] == euid
                ):
                    self.windwalk_enemy_uids.add(euid)
                    self.windwalk_events.append((round(cur_av, 2), euid))
                self.prev_enemy_turn = (cur_av, euid)
            else:
                self.prev_enemy_turn = None
            return team
        self.prev_enemy_turn = None
        return None

    def on_v2_enemy_use_skill(
        self,
        euid: int,
        data: Mapping[str, Any],
        cur_av: float,
        char_db: CharacterDB,
        avatar_names: Optional[Mapping[int, str]] = None,
    ) -> None:
        if euid <= 0:
            return
        self._maybe_resume_paused(euid, cur_av)
        if self.cur_enemy_uid != euid:
            return
        v2_sel = data.get("selected_target")
        v2_tgts = data.get("targets") or ()
        if v2_sel is None and not v2_tgts:
            return
        if self.cur_sub_hits or self.cur_sub_v2_targets or self.cur_sub_v2_selected is not None:
            self.flush_sub_action()
        self.has_v2_enemy_events = True
        sk_id = int((data.get("skill") or {}).get("skill_config_id") or 0)
        sel_name = self._resolve_v2_player_target_name(v2_sel, char_db, avatar_names=avatar_names)
        if sel_name:
            self.cur_sub_v2_selected = sel_name
            if self.cur_v2_selected_target is None:
                self.cur_v2_selected_target = sel_name
            if sk_id > 0:
                self.cur_sub_v2_skill_id = sk_id
                if self.cur_v2_skill_id == 0:
                    self.cur_v2_skill_id = sk_id
        elif isinstance(v2_sel, Mapping) and v2_sel.get("team") == "Enemy":
            tgt_euid = int(v2_sel.get("uid") or 0)
            if tgt_euid > 0:
                self.v2_enemy_friend_targets.append((round(cur_av, 2), euid, sk_id, tgt_euid))
        elif sk_id > 0:
            self.cur_sub_v2_skill_id = sk_id
            if self.cur_v2_skill_id == 0:
                self.cur_v2_skill_id = sk_id

    def on_v2_enemy_damage(
        self,
        data: Mapping[str, Any],
        cur_av: float,
        char_db: CharacterDB,
        avatar_names: Optional[Mapping[int, str]] = None,
    ) -> None:
        atk = data.get("attacker") or {}
        euid = int(atk.get("uid") or 0)
        if euid <= 0:
            return
        self._maybe_resume_paused(euid, cur_av)
        if self.cur_enemy_uid != euid:
            return
        dmg_type = str(data.get("type") or "")
        if dmg_type in ("DoT", "Break"):
            return
        tgt = data.get("target") or {}
        tname = self._resolve_v2_player_target_name(tgt, char_db, avatar_names=avatar_names)
        if not tname:
            return
        self.has_v2_enemy_events = True
        self.cur_v2_hit_targets.append(tname)
        self.cur_sub_v2_targets.append(tname)
        if not bool(tgt.get("is_servant")):
            if tname not in self.cur_hit_set:
                self.cur_hit_set.add(tname)
                self.cur_hit_order.append(tname)
            if tname not in self.cur_sub_hits:
                self.cur_sub_hits.append(tname)
            if tname not in self.cur_hit_counts:
                self.cur_hit_counts[tname] = 1
        else:
            suid = int(tgt.get("summoner_uid") or 0)
            master_name = _resolve_uid_name(suid, char_db, avatar_names=avatar_names) if suid > 0 else None
            if master_name:
                if not self.cur_hit_order and self.cur_first_memo_owner is None:
                    self.cur_first_memo_owner = master_name
                if not self.cur_sub_hits and self.cur_sub_first_memo is None:
                    self.cur_sub_first_memo = master_name

    def on_enemy_sp_change(self, uid: int, val: float, cur_av: float) -> None:
        if val <= 1e-6:
            self._maybe_resume_paused(uid, cur_av)
        if self.has_v2_enemy_events:
            return
        if self.cur_enemy_uid is not None and uid == self.cur_enemy_uid:
            if self.pending_first_sp_owner is not None and not self.cur_hit_order and self.cur_first_memo_owner is None:
                self.cur_first_memo_owner = self.pending_first_sp_owner
            self.pending_first_sp_owner = None
            if val <= 1e-6:
                self.flush_sub_action()
        self.last_enemy_hit_sp = val if val > 0.0 else 0.0

    def on_player_sp_change(self, val: float, prev_sp: Optional[float], cname: str) -> bool:
        if self.has_v2_enemy_events:
            return False
        is_enemy_hit_sp = (
            self.cur_enemy_uid is not None
            and 0.2 < val < 35.0
            and self.last_enemy_hit_sp > 0.0
            and 0.99 <= (val / self.last_enemy_hit_sp) <= 1.60
            and not (prev_sp is not None and abs((val - prev_sp) - 3.0) < 1e-3)
        )
        if is_enemy_hit_sp:
            small_drops = self.cur_small_hp_drops.get(cname)
            if small_drops:
                drop_delta = small_drops.pop(0)
                self._record_confirmed_hit(cname, drop_delta)
            else:
                if not self.cur_hit_order and self.cur_first_memo_owner is None and self.pending_first_sp_owner is None:
                    self.pending_first_sp_owner = cname
                if not self.cur_sub_hits and self.cur_sub_first_memo is None and self.cur_sub_pending_sp_owner is None:
                    self.cur_sub_pending_sp_owner = cname
            self.cur_sp_gain_counts[cname] = self.cur_sp_gain_counts.get(cname, 0) + 1
            self.cur_sub_sp_gains[cname] = self.cur_sub_sp_gains.get(cname, 0) + 1
        return is_enemy_hit_sp

    def on_player_speed_change(
        self,
        uid: int,
        val: float,
        prev_spd: Optional[float],
        cur_av: float,
        char_db: CharacterDB,
        avatar_names: Optional[Mapping[int, str]] = None,
    ) -> None:
        if self.cur_enemy_uid is not None and prev_spd is not None and val < prev_spd - 1.0:
            self.slow_hits.add((round(cur_av, 2), _resolve_uid_name(uid, char_db, avatar_names=avatar_names)))

    def on_player_hp_change(
        self,
        uid: int,
        val: float,
        prev: Optional[float],
        char_db: CharacterDB,
        avatar_names: Optional[Mapping[int, str]] = None,
    ) -> None:
        if self.has_v2_enemy_events:
            return
        if prev is None:
            if val > 550.0:
                name = _resolve_uid_name(uid, char_db, avatar_names=avatar_names)
                if name not in self.cur_hit_set:
                    self.cur_hit_set.add(name)
                    self.cur_hit_order.append(name)
                self.cur_sub_hits.append(name)
                self.cur_hit_counts[name] = self.cur_hit_counts.get(name, 0) + 1
        elif 120.0 <= val <= 550.0 and val < prev * 0.35:
            self.cur_small_heal_uids.add(uid)
            self.flush_sub_action()
        elif val < prev - 1e-3 and (prev - val) < prev * 0.60:
            delta = prev - val
            # 过滤敌方回合结束时的 1% 伴生微伤/DoT，避免误将未受直接攻击的队友计入受击/扩散目标
            if delta >= 200.0 or delta >= prev * 0.02:
                name = _resolve_uid_name(uid, char_db, avatar_names=avatar_names)
                self._record_confirmed_hit(name, delta)
            elif delta >= 10.0:
                name = _resolve_uid_name(uid, char_db, avatar_names=avatar_names)
                self.cur_small_hp_drops.setdefault(name, []).append(delta)
        elif abs(val - 1.0) <= 1e-2:
            name = _resolve_uid_name(uid, char_db, avatar_names=avatar_names)
            self.cur_clamped_hp_names.add(name)
            self.cur_small_hp_drops.setdefault(name, []).append(max(1.0, prev - val))
        elif val < prev - 1e-3:
            name = _resolve_uid_name(uid, char_db, avatar_names=avatar_names)
            self.cur_small_hp_drops.setdefault(name, []).append(prev - val)


class AhaTurnTracker:
    """追踪无归属回合（阿哈回合）内我方微伤、受击回能与敌方扣血/致命标志。"""

    def __init__(self) -> None:
        self.cur_none_had_skill: bool = False
        self.cur_none_enemy_dmgs: List[Tuple[int, float]] = []
        self.cur_none_last_drop_euid: Optional[int] = None
        self.cur_none_lethal_euids: Set[int] = set()
        self.cur_none_ally_chips: List[str] = []
        self.cur_none_ally_sp_counts: Dict[str, int] = {}
        self.cur_none_pending_hp_chip_uid: Optional[int] = None
        self.aha_turns: List[AhaTurnRecord] = []

    def reset_turn_state(self) -> None:
        self.cur_none_had_skill = False
        self.cur_none_enemy_dmgs = []
        self.cur_none_last_drop_euid = None
        self.cur_none_lethal_euids = set()
        self.cur_none_ally_chips = []
        self.cur_none_ally_sp_counts = {}
        self.cur_none_pending_hp_chip_uid = None

    def is_active(self, cur_turn_owner_team: Optional[str]) -> bool:
        return cur_turn_owner_team is None and not self.cur_none_had_skill

    def on_event_header(self, ev: Any, data: Mapping[str, Any]) -> None:
        if not (
            ev == "OnStatChange"
            and (data.get("entity") or {}).get("team") == "Enemy"
            and (data.get("property") or {}).get("type") == "CurrentHP"
        ):
            self.cur_none_last_drop_euid = None

    def flush_turn(self, cur_av: float, cur_turn_owner_team: Optional[str]) -> None:
        if cur_turn_owner_team is None and not self.cur_none_had_skill and self.cur_none_ally_chips:
            # 真实阿哈回合必含我方伴生微伤（过滤无我方微伤的 Boss 紫色球体/破盾扣血等系统回合）
            filtered_dmgs = [(u, d) for u, d in self.cur_none_enemy_dmgs if d < 500_000.0]
            self.aha_turns.append(
                AhaTurnRecord(
                    av=round(cur_av, 6),
                    enemy_damages=filtered_dmgs,
                    ally_chip_hits=list(self.cur_none_ally_chips),
                    ally_sp_gain_counts=dict(self.cur_none_ally_sp_counts),
                    lethal_enemy_uids=set(self.cur_none_lethal_euids),
                )
            )
        self.reset_turn_state()

    def on_enemy_hp_change(self, uid: int, val: float, prev: float) -> None:
        if val < prev - 1.0:
            self.cur_none_enemy_dmgs.append((uid, prev - val))
            self.cur_none_last_drop_euid = uid
            if val <= 1e-3:
                self.cur_none_lethal_euids.add(uid)
        elif abs(val - prev) <= 1.0 and val > 1e-3:
            if self.cur_none_last_drop_euid == uid and abs(val - prev) <= 1e-3:
                # 紧随扣血之后同 UID 相同数值的 CurrentHP 广播是贪饕 DirtyHPRatio 同步回声，非护盾吸收命中
                self.cur_none_last_drop_euid = None
            else:
                self.cur_none_enemy_dmgs.append((uid, 0.0))
                self.cur_none_last_drop_euid = None
        else:
            self.cur_none_last_drop_euid = None

    def on_player_sp_change(self, uid: int, val: float, prev_sp: Optional[float], cname: str) -> None:
        sp_delta = (val - prev_sp) if prev_sp is not None else val
        if self.cur_none_pending_hp_chip_uid == uid:
            self.cur_none_ally_sp_counts[cname] = self.cur_none_ally_sp_counts.get(cname, 0) + 1
            self.cur_none_pending_hp_chip_uid = None
        elif (1.8 <= sp_delta <= 2.9) or (prev_sp is not None and val >= 100.0 and abs(val - prev_sp) < 1e-4 and val > 0.0):
            self.cur_none_ally_sp_counts[cname] = self.cur_none_ally_sp_counts.get(cname, 0) + 1

    def on_player_hp_change(
        self,
        uid: int,
        val: float,
        prev: float,
        char_db: CharacterDB,
        avatar_names: Optional[Mapping[int, str]] = None,
    ) -> None:
        # 阿哈回合我方伴生微伤（通常 0.1~5.0 点 HP）
        delta = prev - val
        if 0.05 <= delta <= 10.0:
            self.cur_none_ally_chips.append(_resolve_uid_name(uid, char_db, avatar_names=avatar_names))
            self.cur_none_pending_hp_chip_uid = uid


class PlayerTargetTracker:
    """追踪玩家/忆灵目标选择、队友单点大招目标、高血量并列选择与量子纠缠抵抗。"""

    def __init__(self) -> None:
        self.pending_ally_ult_caster: Optional[str] = None
        self.pending_ally_ult_sid: int = 0
        self.pending_ally_ult_uid: int = 0
        self.pending_ally_ult_sp_fallback: Optional[str] = None
        self.ally_ult_targets: Dict[str, List[str]] = {}
        self.enemy_retarget_picks: List[Tuple[float, int, int]] = []
        self.servant_retarget_indices: Set[int] = set()
        self.elation_rt_diags: List[Tuple[float, int, str, str]] = []
        self.ally_retarget_picks: List[Tuple[float, int, int]] = []
        self._turn_start_ally_sp_owner: int = 0
        self._in_neutral_turn: bool = False
        self._neutral_last_player_hp_uid: int = 0
        self._neutral_last_hit_player_uid: int = 0
        self._neutral_last_enemy_burst_ts_ms: Optional[float] = None
        self.random_config_draws: List[Tuple[float, int, int]] = []
        self.battle_event_actions_raw: List[Tuple[float, int, int, Optional[int]]] = []
        self._pending_gluttony_20042_shoot: Optional[Tuple[float, int]] = None
        self.random_chance_triggers: List[Tuple[float, int]] = []
        self._seen_turn_begin: bool = False
        self._cur_use_skill_uid: int = 0
        self._pending_hit_had_stance: bool = False
        self._pending_hit_had_break: bool = False
        self._last_special_sp_by_uid: Dict[int, float] = {}
        self._pending_insert_extra_ssp: Optional[Tuple[int, Optional[float]]] = None
        self._active_elation_insert: Optional[List[Any]] = None
        self._wave_entry_insert_uids: Set[int] = set()
        self._in_wave_entry_window: bool = False
        self._wave_entry_inserts: List[Tuple[float, int, int]] = []
        self._last_special_sp: Optional[float] = None
        self._bp_draw_caster_uid: int = 0
        self._bp_draw_av: float = 0.0
        self._bp_draw_cap_carry: int = 0
        self.pending_tie_highest_hp_euid: Optional[int] = None

        self.pending_player_atk: Optional[Tuple[float, str]] = None
        self.pending_player_hit_euids: List[int] = []
        self.pending_player_dmg_confirmed_euids: List[int] = []
        self.pending_player_sp_euids: List[int] = []
        self.pending_player_hit_dmgs: Dict[int, float] = {}
        self.pending_player_hit_dmgs_min: Dict[int, float] = {}
        self.pending_hit_hp_euids: List[int] = []
        self.pending_hit_direct_euid: Optional[int] = None
        self.pending_hit_sp_euid: Optional[int] = None
        self.last_player_hit_euid: Optional[int] = None
        self._pre_turn_hit_euid: Optional[int] = None
        self._pre_turn_fua_seen_euids: Dict[int, Set[int]] = {}
        self.pending_player_primary_dmg_hits: int = 0
        self.pending_player_is_servant: bool = False
        self.pending_player_skill_uid: int = 0
        self.pending_player_skill_id: int = 0
        self.pending_player_skill_type: str = ""
        self.pending_v2_selected_euid: Optional[int] = None
        self.pending_player_primary_euids: List[int] = []
        self.pending_player_elation_hits: List[Tuple[int, int, Optional[float], FrozenSet[int], float, bool, bool]] = []
        self.pending_player_atk_records: List[PlayerAttackRecord] = []

        self.cur_player_sk_info: Optional[Tuple[int, int, int]] = None
        self.cur_player_atk_seq: int = 0
        self.skill_atk_dmgs: Dict[int, Dict[int, float]] = {}

        self.av_elems_map = _get_avatar_damage_types()
        self.last_stance_zero_euid: Optional[int] = None
        self.pending_q_break: Optional[Tuple[float, int, int]] = None
        self.quantum_entangle_resists_raw: Set[Tuple[float, int]] = set()
        self.neutral_enemy_hp_hits: List[Tuple[float, int]] = []
        self._pending_neutral_enemy_hps: List[Tuple[float, int]] = []
        self._last_enemy_max_hp_uid: int = 0

    def _clear_pending_ally_ult(self) -> None:
        self.pending_ally_ult_caster = None
        self.pending_ally_ult_sid = 0
        self.pending_ally_ult_uid = 0
        self.pending_ally_ult_sp_fallback = None

    def flush_pending_player_atk(self) -> None:
        if self.cur_player_sk_info is not None and self.pending_player_hit_dmgs:
            self.skill_atk_dmgs.setdefault(self.cur_player_sk_info[2], {}).update(self.pending_player_hit_dmgs)
        if self.pending_player_atk is not None:
            if self.pending_player_elation_hits:
                av_key = self.pending_player_atk[0]
                pri = self.pending_player_primary_euids or self.pending_player_sp_euids
                hits = self.pending_player_elation_hits

                def _matches_aoe_wave_strict(idx: int, max_gap_ms: float = 4.0) -> int:
                    alive_s = hits[idx][3]
                    k = len(alive_s)
                    if k < 2 or idx + k > len(hits):
                        return 0
                    seg = hits[idx:idx + k]
                    if len({h[0] for h in seg}) != 1:
                        return 0
                    if {h[1] for h in seg} != alive_s:
                        return 0
                    for j in range(k - 1):
                        t0, t1 = seg[j][2], seg[j + 1][2]
                        step_max = 150.0 if seg[j + 1][6] else max_gap_ms
                        if t0 is None or t1 is None or not (0.0 <= t1 - t0 <= step_max):
                            return 0
                    return k

                cur_sk_eff = (
                    _get_servant_skill_effects().get(self.pending_player_skill_id, "")
                    if self.pending_player_is_servant
                    else _get_avatar_skill_effects().get(self.pending_player_skill_id, "")
                )

                def _matches_aoe_wave(idx: int) -> int:
                    k = _matches_aoe_wave_strict(idx, 4.0)
                    if k >= 2:
                        return k
                    is_foreign = (
                        self.pending_player_skill_uid > 0
                        and hits[idx][0] != self.pending_player_skill_uid
                    )
                    if idx == 0 and not is_foreign and cur_sk_eff != "Bounce":
                        k_open = _matches_aoe_wave_strict(0, 150.0)
                        if k_open >= 2:
                            return k_open
                    # Frame hitches (~10-40ms) can split one simultaneous multi-target wave;
                    # accept <= 50ms only when corroborated by an adjacent strict AoE wave
                    # with identical target order and matching per-target damage scale.
                    k_ext = _matches_aoe_wave_strict(idx, 50.0)
                    if k_ext < 2:
                        return 0
                    seg = hits[idx:idx + k_ext]
                    seg_tgts = [h[1] for h in seg]
                    for adj_idx in (idx - k_ext, idx + k_ext):
                        if 0 <= adj_idx and adj_idx + k_ext <= len(hits) and _matches_aoe_wave_strict(adj_idx, 4.0) == k_ext:
                            adj = hits[adj_idx:adj_idx + k_ext]
                            if [h[1] for h in adj] == seg_tgts and all(
                                adj[j][4] > 0.0 and 0.70 * adj[j][4] <= seg[j][4] <= 1.35 * adj[j][4]
                                for j in range(k_ext)
                            ):
                                return k_ext
                    return 0

                def _contiguous_run_bounds(idx: int) -> Tuple[int, int]:
                    a_u = hits[idx][0]
                    s_flag = hits[idx][5]
                    rs = idx
                    while rs > 0 and hits[rs - 1][0] == a_u and hits[rs - 1][5] == s_flag:
                        t0, t1 = hits[rs - 1][2], hits[rs][2]
                        if t0 is None or t1 is None or not (0.0 <= t1 - t0 <= 4.0):
                            break
                        rs -= 1
                    re = idx
                    while re + 1 < len(hits) and hits[re + 1][0] == a_u and hits[re + 1][5] == s_flag:
                        t0, t1 = hits[re][2], hits[re + 1][2]
                        if t0 is None or t1 is None or not (0.0 <= t1 - t0 <= 4.0):
                            break
                        re += 1
                    return rs, re

                def _is_multi_wave_aoe_run(rs: int, re: int) -> bool:
                    waves = 0
                    pos = rs
                    while pos <= re:
                        a_set = hits[pos][3]
                        p_cur = [e for e in pri if e in a_set] if a_set else list(pri)
                        n_c = len(p_cur)
                        if (
                            n_c >= 2
                            and pos + n_c <= re + 1
                            and [h[1] for h in hits[pos:pos + n_c]] == p_cur
                            and len({h[0] for h in hits[pos:pos + n_c]}) == 1
                        ):
                            waves += 1
                            pos += n_c
                        else:
                            break
                    return waves >= 2 and pos >= re - 1

                def _matches_pri_wave_time(idx: int, pri_cur: List[int]) -> bool:
                    n_c = len(pri_cur)
                    seg = hits[idx:idx + n_c]
                    if all(h[2] is None for h in seg):
                        return n_c == len(pri)
                    if any(h[2] is None for h in seg):
                        return False
                    if all(0.0 <= seg[j + 1][2] - seg[j][2] <= 4.0 for j in range(n_c - 1)):
                        return True
                    # Opening Blast/AoE primary wave (idx == 0) can incur >50ms between hits
                    # when an enemy suffers Weakness Break mid-wave (e.g. ~60ms break resolve).
                    if (
                        idx == 0
                        and n_c == len(pri)
                        and cur_sk_eff != "Bounce"
                        and all(0.0 <= seg[j + 1][2] - seg[j][2] <= 150.0 for j in range(n_c - 1))
                    ):
                        return True
                    # Frame hitches (~10-40ms) can split one simultaneous multi-target wave;
                    # accept <= 50ms only when corroborated by an adjacent strict wave.
                    if not all(0.0 <= seg[j + 1][2] - seg[j][2] <= 50.0 for j in range(n_c - 1)):
                        return False
                    for adj_idx in (idx - n_c, idx + n_c):
                        if 0 <= adj_idx and adj_idx + n_c <= len(hits):
                            adj = hits[adj_idx:adj_idx + n_c]
                            if (
                                len({h[0] for h in adj}) == 1
                                and adj[0][0] == seg[0][0]
                                and [h[1] for h in adj] == pri_cur
                                and all(
                                    adj[j][2] is not None
                                    and adj[j + 1][2] is not None
                                    and 0.0 <= adj[j + 1][2] - adj[j][2] <= 4.0
                                    for j in range(n_c - 1)
                                )
                                and all(
                                    adj[j][4] > 0.0 and 0.70 * adj[j][4] <= seg[j][4] <= 1.35 * adj[j][4]
                                    for j in range(n_c)
                                )
                            ):
                                return True
                    return False

                def _skip_split_echoes(next_idx: int, wave_seg: List[Any]) -> int:
                    zero_cnt = sum(1 for h in wave_seg if h[4] <= 1e-6)
                    if zero_cnt <= 0:
                        return 0
                    wave_atk = wave_seg[0][0]
                    wave_tgts = {h[1] for h in wave_seg}
                    last_t = wave_seg[-1][2]
                    skipped = 0
                    while skipped < zero_cnt and next_idx + skipped < len(hits):
                        cand = hits[next_idx + skipped]
                        if cand[0] != wave_atk or cand[1] not in wave_tgts or cand[4] <= 1e-6:
                            break
                        if last_t is not None and cand[2] is not None and not (0.0 <= cand[2] - last_t <= 50.0):
                            break
                        last_t = cand[2]
                        skipped += 1
                    return skipped

                rt_skips: List[str] = []
                rt_kept = 0
                solo_seen_attackers: Set[int] = set()
                i = 0
                while i < len(hits):
                    is_foreign_atk = (
                        self.pending_player_skill_uid > 0
                        and hits[i][0] != self.pending_player_skill_uid
                    )
                    if not is_foreign_atk and len(pri) >= 2 and cur_sk_eff != "Bounce":
                        alive_s = hits[i][3]
                        pri_cur = [e for e in pri if e in alive_s] if alive_s else pri
                        n_pri = len(pri_cur)
                        if (
                            n_pri >= 2
                            and i + n_pri <= len(hits)
                            and [h[1] for h in hits[i:i + n_pri]] == pri_cur
                            and len({h[0] for h in hits[i:i + n_pri]}) == 1
                            and _matches_pri_wave_time(i, pri_cur)
                        ):
                            skip_pri = True
                            if self.pending_player_skill_type == "ElationDamage":
                                rs, re = _contiguous_run_bounds(i)
                                prev_d = hits[i - 1][4] if i > 0 else 0.0
                                wave_ds = [h[4] for h in hits[i:i + n_pri] if h[4] > 0.0]
                                is_tail_aoe = (
                                    i + n_pri == len(hits)
                                    and (
                                        n_pri >= 3
                                        or (prev_d > 0.0 and wave_ds and prev_d < 0.75 * max(wave_ds))
                                    )
                                )
                                a_atk = hits[i][0]
                                if (
                                    a_atk in solo_seen_attackers
                                    or (re - rs + 1 >= n_pri + 2 and (i != rs or i != 0))
                                ) and not is_tail_aoe:
                                    skip_pri = False
                            else:
                                rs, re = _contiguous_run_bounds(i)
                                if re - rs + 1 >= n_pri + 2 and (i != rs or i != 0) and not _is_multi_wave_aoe_run(rs, re):
                                    skip_pri = False
                            if skip_pri:
                                sp_skip = _skip_split_echoes(i + n_pri, hits[i:i + n_pri])
                                rt_skips.append(f"pri@{i}:{n_pri}+{sp_skip}")
                                i += n_pri + sp_skip
                                continue
                    if is_foreign_atk or (cur_sk_eff != "Bounce" and (len(pri) < 2 or cur_sk_eff == "AoEAttack")):
                        k_aoe = _matches_aoe_wave(i)
                        if k_aoe >= 2:
                            a_atk = hits[i][0]
                            if a_atk in solo_seen_attackers:
                                is_tail = False
                                if i + k_aoe == len(hits):
                                    prev_d = hits[i - 1][4] if i > 0 else 0.0
                                    wave_ds = [h[4] for h in hits[i:i + k_aoe] if h[4] > 0.0]
                                    is_tail = k_aoe >= 3 or (prev_d > 0.0 and wave_ds and prev_d < 0.75 * max(wave_ds))
                                if not is_tail:
                                    k_aoe = 0
                            if k_aoe >= 2:
                                rs, re = _contiguous_run_bounds(i)
                                run_len = re - rs + 1
                                if run_len >= k_aoe + 2:
                                    if i != rs or (i > 0 and hits[i - 1][0] == a_atk):
                                        k_aoe = 0
                                else:
                                    k_next = _matches_aoe_wave(i + 1) if i + 1 < len(hits) else 0
                                    if k_next >= 2:
                                        next_dmgs = [h[4] for h in hits[i + 1:i + 1 + k_next] if h[4] > 0.0]
                                        cur_dmg = hits[i][4]
                                        if next_dmgs and (cur_dmg < 0.75 * min(next_dmgs) or cur_dmg > 1.85 * max(next_dmgs)):
                                            k_aoe = 0
                            if k_aoe >= 2:
                                sp_skip = _skip_split_echoes(i + k_aoe, hits[i:i + k_aoe])
                                rt_skips.append(f"aoe@{i}:{k_aoe}+{sp_skip}")
                                i += k_aoe + sp_skip
                                continue
                    a_uid, e_uid = hits[i][0], hits[i][1]
                    solo_seen_attackers.add(a_uid)
                    if hits[i][3] and len(hits[i][3]) >= 2:
                        if self.pending_player_skill_type == "Servant":
                            self.servant_retarget_indices.add(len(self.enemy_retarget_picks))
                        self.enemy_retarget_picks.append((av_key, a_uid, e_uid))
                        rt_kept += 1
                    else:
                        rt_skips.append(f"solo@{i}:{len(hits[i][3])}")
                    i += 1
                if hits:
                    diag = (
                        f"eff={cur_sk_eff or '-'} pri={pri} hits={len(hits)} kept={rt_kept} skips={rt_skips}"
                    )
                    if not hasattr(self, "elation_rt_diags"):
                        self.elation_rt_diags: List[Tuple[float, int, str, str]] = []
                    self.elation_rt_diags.append(
                        (av_key, self.pending_player_skill_id, self.pending_player_skill_type, diag)
                    )
            self.pending_player_atk_records.append(
                PlayerAttackRecord(
                    atk_key=self.pending_player_atk,
                    is_servant=self.pending_player_is_servant,
                    skill_id=self.pending_player_skill_id,
                    skill_type=self.pending_player_skill_type,
                    primary_dmg_hits=self.pending_player_primary_dmg_hits,
                    hit_euids=list(self.pending_player_hit_euids),
                    dmg_confirmed_euids=list(self.pending_player_dmg_confirmed_euids),
                    hit_dmgs=dict(self.pending_player_hit_dmgs),
                    sp_euids=list(self.pending_player_sp_euids),
                    hit_dmgs_min=dict(self.pending_player_hit_dmgs_min),
                    v2_selected_euid=self.pending_v2_selected_euid,
                )
            )
        self.pending_player_atk = None
        self.pending_player_hit_euids = []
        self.pending_player_dmg_confirmed_euids = []
        self.pending_player_sp_euids = []
        self.pending_player_hit_dmgs = {}
        self.pending_player_hit_dmgs_min = {}
        self.pending_hit_hp_euids.clear()
        self.pending_hit_direct_euid = None
        self.pending_hit_sp_euid = None
        self.last_player_hit_euid = None
        self.pending_player_primary_dmg_hits = 0
        self.pending_player_is_servant = False
        self.pending_player_skill_uid = 0
        self.pending_player_skill_id = 0
        self.pending_player_skill_type = ""
        self.pending_v2_selected_euid = None
        self.pending_player_primary_euids = []
        self.pending_player_elation_hits = []
        self._pending_hit_had_break = False

    def flush_pending_q_break(self) -> None:
        if self.pending_q_break is not None:
            q_av, q_euid, q_cnt = self.pending_q_break
            if q_cnt == 1:
                self.quantum_entangle_resists_raw.add((q_av, q_euid))
            self.pending_q_break = None

    def flush_bp_draw_carry(self) -> None:
        if self._bp_draw_caster_uid and self._bp_draw_cap_carry in (1, 2, 14):
            self.random_config_draws.append(
                (self._bp_draw_av, self._bp_draw_caster_uid, 0 if self._bp_draw_cap_carry >= 2 else 1)
            )
        self._bp_draw_cap_carry = 0

    def flush_active_elation_insert(self) -> None:
        if self._active_elation_insert is not None:
            av_k, a_uid, _last_t, branch = self._active_elation_insert
            if self._in_wave_entry_window:
                self._wave_entry_inserts.append((av_k, a_uid, branch))
            else:
                self.random_chance_triggers.append((av_k, a_uid))
                self.random_config_draws.append((av_k, a_uid, branch))
            self._active_elation_insert = None

    def _commit_wave_entry_inserts(self) -> None:
        if not self._in_wave_entry_window:
            return
        self._in_wave_entry_window = False
        if not self._wave_entry_inserts:
            return
        drop_indices: Set[int] = set()
        for uid in sorted(self._wave_entry_insert_uids):
            cand = [idx for idx, (_, a_u, _) in enumerate(self._wave_entry_inserts) if a_u == uid]
            if not cand:
                continue
            cand_b2 = [idx for idx in cand if self._wave_entry_inserts[idx][2] == 2]
            drop_indices.add(cand_b2[-1] if cand_b2 else cand[-1])
        for idx, (av_k, a_uid, branch) in enumerate(self._wave_entry_inserts):
            if idx in drop_indices:
                continue
            self.random_chance_triggers.append((av_k, a_uid))
            self.random_config_draws.append((av_k, a_uid, branch))
        self._wave_entry_inserts.clear()

    def on_update_wave(self) -> None:
        self.flush_pending_player_atk()
        self.flush_active_elation_insert()
        self._commit_wave_entry_inserts()
        self._in_wave_entry_window = True
        self._cur_use_skill_uid = 0
        self._pending_hit_had_stance = False

    def on_player_special_sp_change(
        self,
        uid: int,
        ptype: Any,
        val: float,
        cur_av: float,
        t_ms: Optional[float] = None,
    ) -> None:
        if ptype == "CurrentSpecialSP":
            prev_u = self._last_special_sp_by_uid.get(uid)
            delta_u = round(val - prev_u) if prev_u is not None else 0
            self._last_special_sp_by_uid[uid] = val
            self._last_special_sp = val
            if delta_u == 3 and uid != self._bp_draw_caster_uid:
                self._pending_insert_extra_ssp = (uid, t_ms)
            if self._bp_draw_caster_uid and delta_u > 0:
                if val < 59.999:
                    if delta_u in (1, 2, 14):
                        self.random_config_draws.append(
                            (round(cur_av, 2), self._bp_draw_caster_uid, 0 if delta_u >= 2 else 1)
                        )
                else:
                    self._bp_draw_cap_carry += delta_u
                    self._bp_draw_av = round(cur_av, 2)
        elif ptype == "CurExtraSpecialSP":
            extra = round(val)
            if extra == 3 and uid != self._bp_draw_caster_uid:
                self._pending_insert_extra_ssp = (uid, t_ms)
            if self._bp_draw_caster_uid and extra > 0:
                tot = self._bp_draw_cap_carry + extra
                self._bp_draw_cap_carry = 0
                if tot in (1, 2, 14):
                    self.random_config_draws.append(
                        (round(cur_av, 2), self._bp_draw_caster_uid, 0 if tot >= 2 else 1)
                    )
        elif ptype == "CurrentSP" and uid == self._bp_draw_caster_uid and val <= 1e-6:
            self.flush_bp_draw_carry()

    def flush_pending_gluttony_shoot(self) -> None:
        if self._pending_gluttony_20042_shoot is not None:
            av_p, euid_p = self._pending_gluttony_20042_shoot
            self._pending_gluttony_20042_shoot = None
            if euid_p > 0:
                self.random_config_draws.append((av_p, euid_p, 1))

    def on_turn_begin_after_owner(self, turn_owner: Optional[Mapping[str, Any]] = None) -> None:
        self.flush_bp_draw_carry()
        self.flush_active_elation_insert()
        self.flush_pending_neutral_enemy_hp()
        self.flush_pending_gluttony_shoot()
        self._last_enemy_max_hp_uid = 0
        self._commit_wave_entry_inserts()
        self._bp_draw_caster_uid = 0
        self._seen_turn_begin = True
        self._cur_use_skill_uid = 0
        self._pending_hit_had_stance = False
        self._pre_turn_fua_seen_euids.clear()
        if (
            isinstance(turn_owner, Mapping)
            and turn_owner.get("team") == "Player"
            and int(turn_owner.get("uid") or 0) > 0
        ):
            self._turn_start_ally_sp_owner = int(turn_owner.get("uid") or 0)
            self._in_neutral_turn = False
        else:
            self._turn_start_ally_sp_owner = 0
            self._in_neutral_turn = turn_owner is None
        self._neutral_last_player_hp_uid = 0
        self._neutral_last_hit_player_uid = 0
        self._neutral_last_enemy_burst_ts_ms = None
        if self.pending_ally_ult_caster is not None and self.pending_ally_ult_sp_fallback is not None:
            self.ally_ult_targets.setdefault(self.pending_ally_ult_caster, []).append(
                self.pending_ally_ult_sp_fallback
            )
        self._clear_pending_ally_ult()

    def on_player_sp_retarget_and_neutral(
        self,
        uid: int,
        val: float,
        prev_sp: Optional[float],
        cur_av: float,
    ) -> None:
        if val < -1.0:
            self._turn_start_ally_sp_owner = 0
        elif (
            self._turn_start_ally_sp_owner > 0
            and uid != self._turn_start_ally_sp_owner
            and val > 0.0
            and (prev_sp is None or val > prev_sp + 4.0)
        ):
            self.ally_retarget_picks.append((round(cur_av, 2), self._turn_start_ally_sp_owner, uid))
            self._turn_start_ally_sp_owner = 0
        if (
            self._in_neutral_turn
            and uid == self._neutral_last_player_hp_uid
            and prev_sp is not None
            and 0.0 < (val - prev_sp) <= 5.0
        ):
            av_k = round(cur_av, 2)
            self.random_config_draws.append((av_k, 70001, 0))
            self.ally_retarget_picks.append((av_k, 70001, uid))
            self._neutral_last_player_hp_uid = 0

    def on_player_hp_neutral(self, uid: int, val: float, prev: Optional[float]) -> None:
        if self._in_neutral_turn:
            if prev is not None and abs(val - prev) <= 1e-3:
                self._neutral_last_player_hp_uid = uid
                self._neutral_last_enemy_burst_ts_ms = None
            if prev is None or val <= prev + 1e-3:
                self._neutral_last_hit_player_uid = uid

    def flush_pending_neutral_enemy_hp(self) -> None:
        if self._pending_neutral_enemy_hps:
            self.neutral_enemy_hp_hits.extend(self._pending_neutral_enemy_hps)
            self._pending_neutral_enemy_hps.clear()

    def on_enemy_max_hp_change(self, uid: int) -> None:
        self._last_enemy_max_hp_uid = uid

    def on_enemy_hp_change_for_neutral(
        self,
        cur_av: float,
        uid: int,
        val: float,
        prev: Optional[float],
        *,
        in_enemy_turn: bool,
    ) -> None:
        if uid == self._last_enemy_max_hp_uid:
            self._last_enemy_max_hp_uid = 0
            return
        self._last_enemy_max_hp_uid = 0
        if not in_enemy_turn and prev is not None and (val < prev - 1.0 or (prev > 1e-3 and val <= 1e-3)):
            self._pending_neutral_enemy_hps.append((round(cur_av, 2), uid))

    def on_enemy_hp_neutral(
        self,
        val: float,
        prev: Optional[float],
        cur_av: float,
        t_ms: Optional[float],
    ) -> None:
        if self._in_neutral_turn and prev is not None and abs(val - prev) <= 1e-3:
            if (
                self._neutral_last_enemy_burst_ts_ms is None
                or (t_ms is not None and (t_ms - self._neutral_last_enemy_burst_ts_ms) >= 15.0)
            ):
                self.random_config_draws.append((round(cur_av, 2), 70001, 1))
            self._neutral_last_enemy_burst_ts_ms = t_ms

    def on_player_use_skill(
        self,
        cur_av: float,
        uid: int,
        cname: str,
        sk_type: str,
        sk_id: int,
        *,
        v2_selected_target: Any = None,
        v2_targets: Any = None,
        char_db: Optional[CharacterDB] = None,
        avatar_names: Optional[Mapping[int, str]] = None,
    ) -> None:
        self.flush_bp_draw_carry()
        self.flush_active_elation_insert()
        self._commit_wave_entry_inserts()
        self.flush_pending_neutral_enemy_hp()
        self.flush_pending_gluttony_shoot()
        self._last_enemy_max_hp_uid = 0
        self._turn_start_ally_sp_owner = 0
        self._in_neutral_turn = False
        self._neutral_last_hit_player_uid = 0
        self._cur_use_skill_uid = uid
        self._pending_hit_had_stance = False
        self._pending_hit_had_break = False
        self._pending_insert_extra_ssp = None
        self._pre_turn_fua_seen_euids.clear()
        if uid == 0 and sk_id >= 1000000:
            sel_euid: Optional[int] = None
            if isinstance(v2_selected_target, Mapping) and v2_selected_target.get("team") == "Enemy":
                cand_u = int(v2_selected_target.get("uid") or 0)
                if cand_u > 0:
                    sel_euid = cand_u
            if sk_type != "Unknown" or sel_euid is not None:
                self.battle_event_actions_raw.append((round(cur_av, 2), sk_id // 100, sk_id, sel_euid))
            if sk_id == 2004201 and sel_euid:
                self._pending_gluttony_20042_shoot = (round(cur_av, 2), sel_euid)
            return
        if sk_type == "BPSkill":
            self._bp_draw_caster_uid = uid
            self._bp_draw_av = round(cur_av, 2)
        else:
            self._bp_draw_caster_uid = 0
        if sk_id > 0 and uid > 0 and sk_type in ("Normal", "BPSkill", "Ultra", "Servant"):
            sk_key = _get_avatar_skill_trigger_keys().get(sk_id, "")
            if sk_key in ("Skill12", "Skill13", "Skill14"):
                self.random_config_draws.append(
                    (round(cur_av, 2), uid, {"Skill12": 0, "Skill13": 1, "Skill14": 2}[sk_key])
                )
            self.cur_player_atk_seq += 1
            self.cur_player_sk_info = (sk_id, uid, self.cur_player_atk_seq)
        if sk_type == "Ultra":
            self.pending_ally_ult_caster = cname
            self.pending_ally_ult_sid = sk_id
            self.pending_ally_ult_uid = uid
            self.pending_ally_ult_sp_fallback = None
            if _get_avatar_skill_target_info(sk_id)[0] == "FriendSelect":
                sel_player_ref = (
                    v2_selected_target
                    if isinstance(v2_selected_target, Mapping) and v2_selected_target.get("team") == "Player"
                    else next(
                        (
                            t
                            for t in (v2_targets or ())
                            if isinstance(t, Mapping) and t.get("team") == "Player"
                        ),
                        None,
                    )
                )
                if sel_player_ref is not None:
                    tgt_uid = (
                        int(sel_player_ref.get("summoner_uid") or sel_player_ref.get("uid") or 0)
                        if bool(sel_player_ref.get("is_servant"))
                        else int(sel_player_ref.get("uid") or 0)
                    )
                    if tgt_uid > 0:
                        if (avatar_names and tgt_uid in avatar_names) or char_db is not None:
                            tgt_name = _resolve_uid_name(tgt_uid, char_db, avatar_names=avatar_names)
                        else:
                            tgt_name = str(sel_player_ref.get("name") or f"UID_{tgt_uid}")
                        self.ally_ult_targets.setdefault(cname, []).append(tgt_name)
                        self._clear_pending_ally_ult()
        if sk_type in ("Normal", "BPSkill", "Ultra", "Servant", "ElationDamage"):
            # 忆灵技（Servant）的施法者 UID 是召唤师本体，主目标仍需按官方日志锁定
            self.pending_player_atk = (round(cur_av, 2), cname)
            self.pending_player_is_servant = sk_type == "Servant"
            self.pending_player_skill_uid = uid
            self.pending_player_skill_id = sk_id
            self.pending_player_skill_type = sk_type
            v2_euid: Optional[int] = None
            if isinstance(v2_selected_target, Mapping) and v2_selected_target.get("team") == "Enemy":
                cand_euid = int(v2_selected_target.get("uid") or 0)
                if cand_euid > 0:
                    v2_euid = cand_euid
            self.pending_v2_selected_euid = v2_euid

    def on_any_damage_for_random_config(
        self,
        data: Mapping[str, Any],
        cur_av: float,
    ) -> None:
        """从所有 OnDamage 事件（含 Enemy/BattleEvent）提取 RandomConfig 真值分支。"""
        atk_ent = data.get("attacker") or {}
        ab_name_dmg = str(data.get("ability_name") or "")
        tgt_ent_dmg = data.get("target") or {}
        if ab_name_dmg == "Monster_W5_Gluttony_00_Skill06_Phase02":
            a_euid = int(atk_ent.get("uid") or 0)
            if a_euid > 0:
                self.random_config_draws.append(
                    (round(cur_av, 2), a_euid, 0 if tgt_ent_dmg.get("team") == "Player" else 1)
                )
        elif ab_name_dmg == "BattleEvent_Monster_W5_Gluttony_00_Part2_SelectShoot":
            t_euid = int(tgt_ent_dmg.get("uid") or 0)
            if t_euid > 0:
                self.random_config_draws.append((round(cur_av, 2), t_euid, 0))
            self._pending_gluttony_20042_shoot = None

    def on_damage(
        self,
        data: Mapping[str, Any],
        cur_av: float,
        t_ms: Optional[float] = None,
        last_enemy_hp: Optional[Mapping[int, float]] = None,
        *,
        sctx: Optional[StreamContext] = None,
    ) -> None:
        self._pending_neutral_enemy_hps.clear()
        dtype = str(data.get("type") or "")
        hit_had_stance = self._pending_hit_had_stance
        if dtype != "Break":
            self._pending_hit_had_stance = False
        hit_had_break = self._pending_hit_had_break
        if dtype == "Break":
            self._pending_hit_had_break = True
        elif dtype not in ("Additional", "True"):
            self._pending_hit_had_break = False
        if dtype in ("Ultimate", "Ultra") and self.pending_ally_ult_caster is not None:
            self._clear_pending_ally_ult()
        atk_ent = data.get("attacker") or {}
        if not self._seen_turn_begin and atk_ent.get("team") == "Player":
            a_uid_wave0 = int(atk_ent.get("uid") or 0)
            if dtype == "Elation" and hit_had_stance and a_uid_wave0 > 0 and a_uid_wave0 != self._cur_use_skill_uid:
                self._wave_entry_insert_uids.add(a_uid_wave0)
        if self._seen_turn_begin and atk_ent.get("team") == "Player":
            a_uid_ins = int(atk_ent.get("uid") or 0)
            ab_name_ins = str(data.get("ability_name") or "")
            v2_item_branch: Optional[int] = None
            if ab_name_ins.endswith("_Item1_Phase02"):
                v2_item_branch = 0
            elif ab_name_ins.endswith("_Item2_Phase02"):
                v2_item_branch = 1
            elif ab_name_ins.endswith("_Item3_Phase02"):
                v2_item_branch = 2
            if v2_item_branch is not None and dtype == "Elation" and a_uid_ins > 0 and a_uid_ins != self._cur_use_skill_uid:
                av_ins = round(cur_av, 2)
                if (
                    self._active_elation_insert is not None
                    and self._active_elation_insert[1] == a_uid_ins
                    and self._active_elation_insert[3] == v2_item_branch
                    and abs(self._active_elation_insert[0] - av_ins) <= 0.05
                    and t_ms is not None
                    and self._active_elation_insert[2] is not None
                    and 0.0 <= t_ms - self._active_elation_insert[2] <= 250.0
                ):
                    self._active_elation_insert[2] = t_ms
                else:
                    self.flush_active_elation_insert()
                    self._active_elation_insert = [av_ins, a_uid_ins, t_ms, v2_item_branch]
            elif not ab_name_ins and dtype == "True" and self._active_elation_insert is not None and self._active_elation_insert[1] == a_uid_ins:
                self._active_elation_insert[3] = 0
            elif not ab_name_ins and dtype == "Elation" and hit_had_stance and a_uid_ins > 0 and a_uid_ins != self._cur_use_skill_uid:
                av_ins = round(cur_av, 2)
                if (
                    self._active_elation_insert is not None
                    and self._active_elation_insert[1] == a_uid_ins
                    and abs(self._active_elation_insert[0] - av_ins) <= 0.05
                    and t_ms is not None
                    and self._active_elation_insert[2] is not None
                    and 0.0 <= t_ms - self._active_elation_insert[2] <= 250.0
                ):
                    self._active_elation_insert[2] = t_ms
                else:
                    self.flush_active_elation_insert()
                    init_branch = 1
                    if self._pending_insert_extra_ssp is not None:
                        sp_uid, sp_t = self._pending_insert_extra_ssp
                        if sp_uid == a_uid_ins and (sp_t is None or t_ms is None or 0.0 <= t_ms - sp_t <= 150.0):
                            init_branch = 2
                            self._pending_insert_extra_ssp = None
                    self._active_elation_insert = [av_ins, a_uid_ins, t_ms, init_branch]
        if self.pending_player_atk is not None:
            if dtype in ("Basic", "Normal", "Skill", "BPSkill", "Ultimate", "Ultra"):
                self.pending_player_primary_dmg_hits += 1
        if dtype in ("Basic", "Normal", "Skill", "BPSkill", "Ultimate", "Ultra"):
            self.flush_bp_draw_carry()
            self._bp_draw_caster_uid = 0
        if self.pending_player_atk is not None:
            ghosts: FrozenSet[int] = frozenset(sctx.enemy_hp_mirror_ghosts) if sctx is not None else frozenset()
            if sctx is not None and len(self.pending_hit_hp_euids) >= 2 and last_enemy_hp:
                ref_u = self.pending_hit_direct_euid
                if ref_u is None:
                    active_cands = [
                        u for u in self.pending_hit_hp_euids
                        if u not in ghosts
                        and (u not in sctx.enemy_inactive_benched_euids or u in sctx.enemy_direct_hit_euids)
                    ]
                    if len(active_cands) == 1:
                        ref_u = active_cands[0]
                if ref_u is not None and ref_u in last_enemy_hp:
                    ref_hp = last_enemy_hp[ref_u]
                    for sib in self.pending_hit_hp_euids:
                        if (
                            sib != ref_u
                            and sib in sctx.enemy_inactive_benched_euids
                            and sib not in sctx.enemy_direct_hit_euids
                            and abs(last_enemy_hp.get(sib, -1.0) - ref_hp) <= 1.0
                        ):
                            sctx.enemy_hp_mirror_ghosts.add(sib)
                    ghosts = frozenset(sctx.enemy_hp_mirror_ghosts)

            v2_tgt = data.get("target") or {}
            v2_tgt_euid: Optional[int] = None
            if v2_tgt.get("team") == "Enemy":
                _tu = int(v2_tgt.get("uid") or 0)
                if _tu > 0:
                    v2_tgt_euid = _tu
            non_ghost_euids = [u for u in self.pending_hit_hp_euids if u not in ghosts] if ghosts else self.pending_hit_hp_euids
            confirmed_euid = (
                v2_tgt_euid
                if v2_tgt_euid is not None
                else (
                    self.pending_hit_direct_euid
                    if self.pending_hit_direct_euid is not None
                    else (
                        non_ghost_euids[0]
                        if len(non_ghost_euids) == 1
                        else (self.pending_hit_hp_euids[0] if len(self.pending_hit_hp_euids) == 1 else None)
                    )
                )
            )
            if confirmed_euid is not None:
                if sctx is not None:
                    sctx.enemy_hp_mirror_ghosts.discard(confirmed_euid)
                    if (
                        v2_tgt_euid == confirmed_euid
                        or self.pending_hit_direct_euid == confirmed_euid
                        or len(non_ghost_euids) == 1
                    ):
                        sctx.enemy_direct_hit_euids.add(confirmed_euid)
                    ghosts = frozenset(sctx.enemy_hp_mirror_ghosts)
                if (
                    dtype in ("Basic", "Normal", "Skill", "BPSkill", "Ultimate", "Ultra")
                    and confirmed_euid not in self.pending_player_primary_euids
                ):
                    self.pending_player_primary_euids.append(confirmed_euid)
                is_active_bounce = (
                    dtype in ("Basic", "Normal", "Skill", "BPSkill", "Ultimate", "Ultra")
                    and _get_avatar_skill_effects().get(self.pending_player_skill_id, "") == "Bounce"
                    and (
                        self.pending_player_primary_dmg_hits >= 2
                        or _get_avatar_skill_target_info(self.pending_player_skill_id)[0] != "EnemySelect"
                    )
                )
                if (
                    atk_ent.get("team") == "Player"
                    and (
                        dtype in ("Elation", "Follow-Up")
                        or (dtype == "Servant" and self.pending_player_skill_id in _get_servant_bounce_skill_ids())
                        or is_active_bounce
                    )
                ):
                    form_set = sctx.v2_enemy_formation if sctx is not None else None
                    alive_set: FrozenSet[int] = frozenset(
                        {
                            u
                            for u, hp in (last_enemy_hp or {}).items()
                            if hp > 0.0 and u not in ghosts and (form_set is None or u in form_set)
                        }
                        | {confirmed_euid}
                    )
                    self.pending_player_elation_hits.append(
                        (
                            int(atk_ent.get("uid") or 0),
                            confirmed_euid,
                            t_ms,
                            alive_set,
                            float(data.get("damage") or 0.0),
                            self.pending_hit_direct_euid is not None,
                            hit_had_break,
                        )
                    )
            if confirmed_euid is not None and dtype not in ("Break", "Additional", "True"):
                self.pending_player_dmg_confirmed_euids.append(confirmed_euid)
                if (
                    dtype == "Follow-Up"
                    and atk_ent.get("team") == "Player"
                    and int(atk_ent.get("uid") or 0) in _get_avatar_bounce_insert_uids()
                ):
                    self.enemy_retarget_picks.append((round(cur_av, 2), int(atk_ent.get("uid") or 0), confirmed_euid))
                if (
                    self.pending_hit_sp_euid is not None
                    and dtype != "Follow-Up"
                    and self.pending_hit_sp_euid not in self.pending_player_sp_euids
                ):
                    self.pending_player_sp_euids.append(self.pending_hit_sp_euid)
                dmg_val = float(data.get("damage") or 0.0)
                if dmg_val > self.pending_player_hit_dmgs.get(confirmed_euid, 0.0):
                    self.pending_player_hit_dmgs[confirmed_euid] = dmg_val
                if dmg_val > 0.0 and (
                    confirmed_euid not in self.pending_player_hit_dmgs_min
                    or dmg_val < self.pending_player_hit_dmgs_min[confirmed_euid]
                ):
                    self.pending_player_hit_dmgs_min[confirmed_euid] = dmg_val
            if dtype != "Break":
                self.pending_hit_hp_euids.clear()
                self.pending_hit_direct_euid = None
                self.pending_hit_sp_euid = None
                self.last_player_hit_euid = None
        elif (
            dtype == "Follow-Up"
            and atk_ent.get("team") == "Player"
            and self._pre_turn_hit_euid is not None
        ):
            a_uid_fua = int(atk_ent.get("uid") or 0)
            hit_euid = self._pre_turn_hit_euid
            self._pre_turn_hit_euid = None
            if a_uid_fua in _get_avatar_bounce_insert_uids():
                self.enemy_retarget_picks.append((round(cur_av, 2), a_uid_fua, hit_euid))
            elif a_uid_fua > 0:
                seen_set = self._pre_turn_fua_seen_euids.setdefault(a_uid_fua, set())
                if hit_euid in seen_set and len(seen_set) >= 2:
                    self.enemy_retarget_picks.append((round(cur_av, 2), a_uid_fua, hit_euid))
                else:
                    seen_set.add(hit_euid)
        if dtype in ("Additional", "True"):
            self.flush_pending_q_break()
        elif dtype == "Break" and atk_ent.get("team") == "Player":
            self.flush_pending_q_break()
            atk_uid = int(atk_ent.get("uid") or 0)
            if self.av_elems_map.get(atk_uid) == "Quantum" and self.last_stance_zero_euid is not None:
                self.pending_q_break = (round(cur_av, 2), self.last_stance_zero_euid, 0)
                self.last_stance_zero_euid = None
        atk_uid_add = int(atk_ent.get("uid") or 0)
        if (
            atk_ent.get("team") == "Player"
            and atk_uid_add > 0
            and dtype == "Additional"
            and self.pending_tie_highest_hp_euid is not None
        ):
            pick_item = (round(cur_av, 2), atk_uid_add, self.pending_tie_highest_hp_euid)
            if pick_item not in self.enemy_retarget_picks:
                self.enemy_retarget_picks.append(pick_item)
            self.pending_tie_highest_hp_euid = None

    def on_action_delay_zero(self, ptype: Any, val: float) -> None:
        if ptype == "ActionDelay" and abs(val) <= 1e-6:
            self.flush_pending_q_break()

    def on_enemy_stance_and_delay(self, uid: int, ptype: Any, val: float) -> None:
        if ptype == "CurrentStance" and val <= 1e-6:
            self.flush_pending_q_break()
            self.last_stance_zero_euid = uid
        elif (
            ptype == "ActionDelay"
            and self.pending_q_break is not None
            and uid == self.pending_q_break[1]
            and 0.0 < val < 100.0
        ):
            self.pending_q_break = (self.pending_q_break[0], self.pending_q_break[1], self.pending_q_break[2] + 1)
        if ptype == "CurrentStance":
            self._pending_hit_had_stance = True
            if self.pending_player_atk is not None and self.pending_hit_hp_euids:
                self.pending_hit_direct_euid = uid

    def on_enemy_sp_hit(self, uid: int, val: float, cur_av: float = 0.0) -> None:
        if self.pending_player_atk is not None and self.pending_hit_hp_euids and val > 0.0:
            self.pending_hit_direct_euid = uid
            self.pending_hit_sp_euid = uid
        elif (
            self._in_neutral_turn
            and self.pending_player_atk is None
            and val > 0.0
            and self._neutral_last_hit_player_uid > 0
        ):
            self.ally_retarget_picks.append((round(cur_av, 2), uid, self._neutral_last_hit_player_uid))
            self._neutral_last_hit_player_uid = 0

    @staticmethod
    def _is_enemy_hp_drop(val: float, prev: Optional[float]) -> bool:
        return prev is not None and (val < prev - 1.0 or (prev > 1e-3 and val <= 1e-3))

    def update_tie_highest_hp(
        self,
        uid: int,
        val: float,
        prev: Optional[float],
        last_enemy_hp: Mapping[int, float],
    ) -> None:
        if prev is not None and self._is_enemy_hp_drop(val, prev) and last_enemy_hp:
            max_cur = max(last_enemy_hp.values())
            if prev >= max_cur - 1.0 and sum(1 for v in last_enemy_hp.values() if abs(v - prev) < 1.0) >= 2:
                self.pending_tie_highest_hp_euid = uid
            else:
                self.pending_tie_highest_hp_euid = None

    def try_record_enemy_hp_hit(self, uid: int, val: float, prev: Optional[float]) -> bool:
        hp_drop = self._is_enemy_hp_drop(val, prev)
        hp_locked_hit = prev is not None and abs(val - prev) <= 1.0 and val > 1e-3
        if self.pending_player_atk is not None and (
            prev is None
            or hp_drop
            or hp_locked_hit
        ):
            self.pending_player_hit_euids.append(uid)
            if uid not in self.pending_hit_hp_euids:
                self.pending_hit_hp_euids.append(uid)
            self.last_player_hit_euid = uid
            if hp_drop and len(self.pending_hit_hp_euids) == 1 and uid not in self.pending_player_hit_dmgs:
                self.pending_player_hit_dmgs[uid] = prev - val
            return True
        if self.pending_player_atk is None and (prev is None or hp_drop or hp_locked_hit):
            self._pre_turn_hit_euid = uid
        return False

    def record_enemy_retarget_pick(self, cur_av: float, cur_enemy_uid: int, dead_uid: int) -> None:
        self.enemy_retarget_picks.append((round(cur_av, 2), cur_enemy_uid, dead_uid))

    def on_player_stat_change_ult(
        self,
        uid: int,
        ptype: Any,
        val: float,
        char_db: CharacterDB,
        avatar_names: Optional[Mapping[int, str]] = None,
    ) -> None:
        if self.pending_ally_ult_caster is not None:
            if ptype == "ActionDelay" and val < -1.0:
                tgt_name = _resolve_uid_name(uid, char_db, avatar_names=avatar_names)
                self.ally_ult_targets.setdefault(self.pending_ally_ult_caster, []).append(tgt_name)
                self._clear_pending_ally_ult()
            elif (
                self.pending_ally_ult_sp_fallback is None
                and _get_avatar_skill_target_info(self.pending_ally_ult_sid)[0] == "FriendSelect"
                and _get_avatar_skill_effects().get(self.pending_ally_ult_sid, "") in ("Support", "Restore", "Defence")
                and ptype == "CurrentSP"
                and uid != self.pending_ally_ult_uid
                and val > 0.0
            ):
                self.pending_ally_ult_sp_fallback = _resolve_uid_name(uid, char_db, avatar_names=avatar_names)
