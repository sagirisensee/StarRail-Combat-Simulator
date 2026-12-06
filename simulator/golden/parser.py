# coding: utf-8
"""Golden Trace 日志解析器、模拟器事件记录器与时间线/目标提取器。"""

from __future__ import annotations

import bisect
import collections
from datetime import datetime
import json
import pathlib
from typing import Any, Dict, FrozenSet, List, Mapping, Optional, Sequence, Set, Tuple

from simulator.actions import ActionKind
from simulator.golden.models import (
    KNOWN_AVATAR_NAMES,
    SKILL_TYPE_BY_KIND,
    SPIRIT_TRAJECTORY_SKILLS,
    BattleSequence,
    DamageHit,
    Decision,
    SkillCast,
    TimelineItem,
    TrajectoryCast,
    TurnRecord,
    _DECISION_KIND_BY_TYPE,
    _golden_actor_display,
)

_FRIEND_SELECT_ULTRA_SKILL_IDS: Optional[FrozenSet[int]] = None
_COMMON_ULTRA_SKILL_IDS: Optional[FrozenSet[int]] = None


def _collect_avatar_names_from_event(
    ev: Optional[str],
    data: Mapping[str, Any],
    out: Dict[int, str],
) -> None:
    """从 OnSetBattleLineup / OnBattleBegin 事件中提取 {uid: name}，保留首次出现的非空名称。"""
    if ev == "OnSetBattleLineup":
        for a in data.get("avatars") or ():
            if not isinstance(a, Mapping):
                continue
            uid = int(a.get("id") or 0)
            name = str(a.get("name") or "").strip()
            if uid > 0 and name and uid not in out:
                out[uid] = name
        for pb in data.get("team_pre_battle") or ():
            if not isinstance(pb, Mapping):
                continue
            uid = int(pb.get("uid") or 0)
            name = str(pb.get("name") or "").strip()
            if uid > 0 and name and uid not in out:
                out[uid] = name
    elif ev == "OnBattleBegin":
        for key in ("pre_battle_team", "team"):
            for m in data.get(key) or ():
                if not isinstance(m, Mapping):
                    continue
                uid = int(m.get("uid") or 0)
                name = str(m.get("name") or "").strip()
                if uid > 0 and name and uid not in out:
                    out[uid] = name


def _extract_log_avatar_names(events: Sequence[Mapping[str, Any]]) -> Dict[int, str]:
    """从整份事件流提取 {uid: name}（不依赖 character_db_export.json）。"""
    out: Dict[int, str] = {}
    for e in events:
        ev = e.get("event")
        if ev in ("OnSetBattleLineup", "OnBattleBegin"):
            _collect_avatar_names_from_event(ev, e.get("data") or {}, out)
    return out


def _get_common_ultra_skill_ids() -> FrozenSet[int]:
    """收集官方 ConfigCommonSkillPool 中 SkillType == 'Ultra' 的共通技能 SkillID。"""
    global _COMMON_ULTRA_SKILL_IDS
    if _COMMON_ULTRA_SKILL_IDS is not None:
        return _COMMON_ULTRA_SKILL_IDS
    sids: Set[int] = set()
    pool_dir = (
        pathlib.Path(__file__).resolve().parent.parent.parent
        / "data"
        / "TurnBasedGameData"
        / "Config"
        / "ConfigCommonSkillPool"
    )
    if pool_dir.is_dir():
        for fp in pool_dir.glob("*.json"):
            try:
                doc = json.loads(fp.read_text(encoding="utf-8"))
            except Exception:
                continue
            for pool in doc.get("PoolList") or ():
                if not isinstance(pool, dict):
                    continue
                for sk in pool.get("SkillList") or ():
                    if not isinstance(sk, dict):
                        continue
                    cfg = sk.get("Config") or {}
                    if isinstance(cfg, dict) and cfg.get("SkillType") == "Ultra":
                        sid = int(sk.get("SkillID") or 0)
                        if sid > 0:
                            sids.add(sid)
    _COMMON_ULTRA_SKILL_IDS = frozenset(sids)
    return _COMMON_ULTRA_SKILL_IDS


_FRIEND_SELECT_SKILL_IDS: Optional[FrozenSet[int]] = None
_ENEMY_SELECT_ULTRA_SKILL_IDS: Optional[FrozenSet[int]] = None


def _get_friend_select_skill_ids(*, ultra_only: bool = False) -> FrozenSet[int]:
    """收集官方配置中以单名我方为目标 (FriendSelect) 的技能 SkillID（可限制仅 Ultra）。"""
    global _FRIEND_SELECT_SKILL_IDS, _FRIEND_SELECT_ULTRA_SKILL_IDS, _ENEMY_SELECT_ULTRA_SKILL_IDS
    cached = _FRIEND_SELECT_ULTRA_SKILL_IDS if ultra_only else _FRIEND_SELECT_SKILL_IDS
    if cached is not None:
        return cached
    sids: Set[int] = set()
    ultra_sids: Set[int] = set()
    enemy_ultra_sids: Set[int] = set()
    try:
        from simulator.vm.loader import GameDataLoader

        loader = GameDataLoader()
        loader._ensure_avatars()
        loader._ensure_enhanced_avatars()
        loader._ensure_avatar_skills()
        assert loader._avatars is not None and loader._avatar_skills is not None
        seen_configs: Set[Tuple[int, bool]] = {(int(aid), False) for aid in loader._avatars}
        if loader._enhanced_avatars:
            seen_configs.update((int(aid), True) for aid in loader._enhanced_avatars)
        for aid, enh in seen_configs:
            av = loader.get_avatar_config(aid, enhanced=enh)
            json_path = av.get("JsonPath")
            if not json_path:
                continue
            try:
                cfg = loader._read_json(json_path)
            except OSError:
                continue
            all_triggers: Set[str] = set()
            ultra_triggers: Set[str] = set()
            enemy_ultra_triggers: Set[str] = set()
            for sk in (cfg.get("SkillList") or ()):
                if isinstance(sk, dict) and isinstance(sk.get("TargetInfo"), dict):
                    ttype = sk["TargetInfo"].get("TargetType")
                    tname = str(sk.get("Name") or "")
                    if not tname:
                        continue
                    if ttype == "FriendSelect":
                        all_triggers.add(tname)
                        if sk.get("SkillType") == "Ultra":
                            ultra_triggers.add(tname)
                    elif ttype == "EnemySelect" and sk.get("SkillType") == "Ultra":
                        enemy_ultra_triggers.add(tname)
            if not all_triggers and not enemy_ultra_triggers:
                continue
            for raw_sid in (av.get("SkillList") or ()):
                sid = int(raw_sid)
                row = loader._avatar_skills.get((sid, 1))
                if not row:
                    continue
                tkey = str(row.get("SkillTriggerKey") or "")
                if tkey in all_triggers:
                    sids.add(sid)
                if tkey in ultra_triggers:
                    ultra_sids.add(sid)
                if tkey in enemy_ultra_triggers:
                    enemy_ultra_sids.add(sid)
        loader._ensure_servants()
        loader._ensure_servant_skills()
        if loader._servants and loader._servant_skills:
            for _svid, sv in loader._servants.items():
                sv_json_path = sv.get("Config")
                if not sv_json_path:
                    continue
                try:
                    sv_cfg = loader._read_json(sv_json_path)
                except OSError:
                    continue
                sv_triggers: Set[str] = set()
                for sk in (sv_cfg.get("SkillList") or ()):
                    if (
                        isinstance(sk, dict)
                        and isinstance(sk.get("TargetInfo"), dict)
                        and sk["TargetInfo"].get("TargetType") == "FriendSelect"
                    ):
                        tname = str(sk.get("Name") or "")
                        if tname:
                            sv_triggers.add(tname)
                if not sv_triggers:
                    continue
                for raw_sid in (sv.get("SkillIDList") or ()):
                    sid = int(raw_sid)
                    row = loader._servant_skills.get((sid, 1))
                    if row and str(row.get("SkillTriggerKey") or "") in sv_triggers:
                        sids.add(sid)
    except Exception:
        pass
    if not ultra_sids:
        ultra_sids.add(151203)
    if not sids:
        sids.update(ultra_sids)
    _FRIEND_SELECT_SKILL_IDS = frozenset(sids)
    _FRIEND_SELECT_ULTRA_SKILL_IDS = frozenset(ultra_sids)
    _ENEMY_SELECT_ULTRA_SKILL_IDS = frozenset(enemy_ultra_sids)
    return _FRIEND_SELECT_ULTRA_SKILL_IDS if ultra_only else _FRIEND_SELECT_SKILL_IDS


def _get_friend_select_ultra_skill_ids() -> FrozenSet[int]:
    """收集官方配置中以单名我方为目标 (FriendSelect) 的终结技 SkillID。"""
    return _get_friend_select_skill_ids(ultra_only=True)


def _get_enemy_select_ultra_skill_ids() -> FrozenSet[int]:
    """收集官方配置中以单名敌方为目标 (EnemySelect) 的终结技 SkillID。"""
    if _ENEMY_SELECT_ULTRA_SKILL_IDS is None:
        _get_friend_select_skill_ids()
    return _ENEMY_SELECT_ULTRA_SKILL_IDS or frozenset()


def _parse_event_time_ms(ev: Mapping[str, Any]) -> Optional[float]:
    ts = ev.get("time")
    if not ts or not isinstance(ts, str):
        return None
    try:
        return datetime.fromisoformat(ts).timestamp() * 1000.0
    except ValueError:
        return None


def _infer_friend_select_target_uid(
    events: List[Dict[str, Any]],
    skill_idx: int,
    caster_uid: Any,
) -> Optional[int]:
    """从 OnUseSkill 后的属性变化窗口中推断单名我方 (FriendSelect) 技能目标 UID。"""
    self_delay_uid: Optional[int] = None
    sp_fallback_uid: Optional[int] = None
    post_stats: List[Tuple[int, str, float]] = []
    scan_limit = min(skill_idx + 40, len(events))
    end_idx = scan_limit
    for j in range(skill_idx + 1, scan_limit):
        if events[j].get("event") in ("OnUseSkill", "OnTurnBegin"):
            end_idx = j
            break
    t_cur_ms = _parse_event_time_ms(events[skill_idx])
    t_next_ms = (
        _parse_event_time_ms(events[end_idx])
        if (end_idx < len(events) and events[end_idx].get("event") == "OnUseSkill")
        else None
    )
    for j in range(skill_idx + 1, end_idx):
        ev2 = events[j]
        if ev2.get("event") != "OnStatChange":
            continue
        if t_cur_ms is not None and t_next_ms is not None:
            t_ev_ms = _parse_event_time_ms(ev2)
            if t_ev_ms is not None and 0.0 <= (t_next_ms - t_ev_ms) <= 50.0 and (t_ev_ms - t_cur_ms) >= 200.0:
                continue
        d2 = ev2.get("data", {})
        ent = d2.get("entity", {})
        prop = d2.get("property", {})
        ptype = str(prop.get("type") or "")
        val = float(prop.get("value", 0.0) or 0.0)
        if ent.get("team") == "Enemy" and ptype == "ActionDelay":
            break
        if ent.get("team") != "Player":
            continue
        u = ent.get("uid")
        if ptype == "ActionDelay" and u is not None:
            # 施法者自身的正数 ActionDelay 重置标志着回合结束 AV 推进阶段开始，其后为全员 AV 同步而非技能拉条目标
            if u == caster_uid and val > 0.0:
                break
            if val > 0.0:
                has_enemy_delay = False
                for k in range(j + 1, min(j + 12, len(events))):
                    ev_k = events[k]
                    if ev_k.get("event") != "OnStatChange":
                        break
                    d_k = ev_k.get("data", {})
                    if (d_k.get("property") or {}).get("type") != "ActionDelay":
                        break
                    if (d_k.get("entity") or {}).get("team") == "Enemy":
                        has_enemy_delay = True
                        break
                if has_enemy_delay:
                    break
            if u != caster_uid:
                return u
            if self_delay_uid is None:
                self_delay_uid = u
        elif (
            sp_fallback_uid is None
            and ptype == "CurrentSP"
            and u is not None
            and u != caster_uid
            and val > 0.0
        ):
            sp_fallback_uid = u
        elif u is not None and u != caster_uid and ptype not in (
            "ActionDelay",
            "CurrentSP",
            "CurrentSpecialSP",
            "CurExtraSpecialSP",
            "StatusResistance",
        ):
            post_stats.append((int(u), ptype, val))

    if post_stats:
        seen_post: Dict[Tuple[int, str], float] = {}
        pos_events: List[Tuple[int, str, float]] = []
        for u_int, ptype, val in post_stats:
            if (u_int, ptype) in seen_post:
                prev_val: Optional[float] = seen_post[(u_int, ptype)]
            else:
                prev_val = None
                for k in range(skill_idx - 1, -1, -1):
                    evk = events[k]
                    if evk.get("event") != "OnStatChange":
                        continue
                    dk = evk.get("data", {})
                    ek = dk.get("entity", {})
                    pk = dk.get("property", {})
                    if ek.get("team") == "Player" and ek.get("uid") == u_int and pk.get("type") == ptype:
                        prev_val = float(pk.get("value", 0.0) or 0.0)
                        break
            seen_post[(u_int, ptype)] = val
            if prev_val is None or val > prev_val + 1e-6:
                pos_events.append((u_int, ptype, round(val - (prev_val or 0.0), 6)))
        if pos_events:
            by_delta: Dict[Tuple[str, float], Set[int]] = collections.defaultdict(set)
            unique_uids: Set[int] = set()
            for u_int, ptype, delta in pos_events:
                by_delta[(ptype, delta)].add(u_int)
                unique_uids.add(u_int)
            for u_int, ptype, delta in pos_events:
                if len(by_delta[(ptype, delta)]) == 1:
                    return u_int
            if len(unique_uids) == 1:
                return next(iter(unique_uids))

    return self_delay_uid if self_delay_uid is not None else sp_fallback_uid


def parse_golden_jsonl(path: str) -> BattleSequence:
    """解析 Veritas 官方 JSONL, 归纳为标准时序。"""
    seq = BattleSequence(source=path)
    enemy_names: Dict[int, str] = {}
    avatar_names: Dict[int, str] = {}
    sprout_cnt = 0
    current: Optional[TurnRecord] = None
    battle_started = False
    schema_version = 2

    def open_turn(av: float, owner: str) -> TurnRecord:
        nonlocal current
        current = TurnRecord(index=len(seq.turns) + 1, av=av, owner=owner)
        seq.turns.append(current)
        return current

    with open(path, encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            entry = json.loads(line)
            ev = entry.get("event")
            data = entry.get("data") or {}

            if ev == "OnSetBattleLineup":
                schema_version = max(schema_version, 2)
                seq.schema_version = schema_version
                _collect_avatar_names_from_event(ev, data, avatar_names)
            elif ev == "OnBattleBegin":
                battle_started = True
                schema_version = max(schema_version, int(data.get("schema_version") or 2))
                seq.schema_version = schema_version
                _collect_avatar_names_from_event(ev, data, avatar_names)
                for w0 in data.get("wave0_enemies") or ():
                    if not isinstance(w0, dict):
                        continue
                    wuid = w0.get("uid")
                    wname = w0.get("name")
                    if wuid is not None and wname and int(wuid) not in enemy_names:
                        enemy_names[int(wuid)] = str(wname)
            elif ev == "OnInitializeEnemy":
                e = data.get("enemy") or {}
                uid = e.get("uid")
                if uid is not None:
                    ename = e.get("name", f"敌人#{uid}")
                    if ename == "狂兽的胚芽" and uid not in enemy_names:
                        sprout_cnt += 1
                        enemy_names[uid] = f"狂兽的胚芽{sprout_cnt}"
                    else:
                        enemy_names[uid] = ename
            elif ev == "OnTurnBegin":
                owner_ref = data.get("turn_owner")
                if owner_ref:
                    owner = _golden_actor_display(
                        owner_ref.get("uid"),
                        owner_ref.get("team", ""),
                        enemy_names,
                        avatar_names=avatar_names,
                    )
                else:
                    owner = "环境/插队"
                open_turn(float(data.get("action_value", 0.0)), owner)
            elif ev == "OnUseSkill":
                skill = data.get("skill") or {}
                sk_type = str(skill.get("type") or "Unknown")
                sk_id = int(skill.get("skill_config_id") or 0)
                if sk_type in ("Maze", "MazeNormal") or sk_id <= 0 or not battle_started:
                    continue
                avatar = data.get("avatar") or {}
                if avatar.get("team") == "Enemy":
                    continue
                if (data.get("caster") or {}).get("entity_type") in ("BattleEvent", "LevelEntity"):
                    continue
                if current is None:
                    open_turn(0.0, "环境/插队")
                actor = _golden_actor_display(
                    avatar.get("uid"),
                    avatar.get("team", ""),
                    enemy_names,
                    avatar_names=avatar_names,
                )
                raw_act_id = data.get("action_id")
                current.skills.append(SkillCast(
                    actor=actor,
                    name=skill.get("name", ""),
                    skill_type=sk_type,
                    config_id=sk_id,
                    action_id=int(raw_act_id) if raw_act_id is not None else None,
                ))
            elif ev == "OnDamage":
                if not battle_started:
                    continue
                attacker = data.get("attacker") or {}
                atk_team = attacker.get("team", "")
                atk_detail = data.get("attacker_detail") or {}
                if atk_team != "Player":
                    continue
                if atk_detail.get("entity_type") in ("BattleEvent", "LevelEntity"):
                    continue
                if current is None:
                    open_turn(0.0, "环境/插队")
                actor = _golden_actor_display(
                    attacker.get("uid"),
                    atk_team,
                    enemy_names,
                    avatar_names=avatar_names,
                )
                dmg_type = data.get("type", "")
                if atk_team == "Player" and (dmg_type == "Servant" or bool(atk_detail.get("is_servant"))):
                    actor = f"{actor} (忆灵)"
                tgt = data.get("target") or {}
                tgt_uid_raw = tgt.get("uid")
                raw_aid = data.get("action_id")
                raw_atk_id = data.get("attack_id")
                raw_hit_id = data.get("hit_id")
                raw_depth = data.get("hit_depth")
                raw_parent = data.get("parent_hit_id")
                current.damages.append(DamageHit(
                    attacker=actor,
                    damage_type=dmg_type,
                    damage=float(data.get("damage", 0.0)),
                    is_crit=data.get("is_crit"),
                    target_uid=int(tgt_uid_raw) if tgt_uid_raw is not None else None,
                    target_name=tgt.get("name"),
                    ability_name=data.get("ability_name"),
                    formula_type=data.get("formula_type"),
                    modifier_name=data.get("modifier_name"),
                    action_id=int(raw_aid) if raw_aid is not None else None,
                    attack_id=int(raw_atk_id) if raw_atk_id is not None else None,
                    hit_id=int(raw_hit_id) if raw_hit_id is not None else None,
                    hit_depth=int(raw_depth) if raw_depth is not None else None,
                    parent_hit_id=int(raw_parent) if raw_parent is not None else None,
                ))
            elif ev == "OnBattleEnd":
                seq.final_av = float(data.get("action_value", 0.0))

    if not seq.final_av and seq.turns:
        seq.final_av = seq.turns[-1].av
    if seq.final_av:
        seq.turns = [t for t in seq.turns if t.av <= seq.final_av]
    seq.total_damage = sum(t.total_damage for t in seq.turns)
    seq.enemy_names = enemy_names
    seq.avatar_names = dict(avatar_names)
    return seq


class SequenceRecorder:
    """将一场模拟的事件流记录为与官方日志同构的标准时序 (自由运行与回放共用)。"""

    def __init__(self, sim: Any):
        from simulator.events import ActionExecuteEvent, DamageAppliedEvent, TurnBeginEvent, WeaknessBreakEvent

        self.sim = sim
        self.seq = BattleSequence(source="simulator")
        self.current: Optional[TurnRecord] = None
        self.raw_actions: List[Any] = []
        self._ent_cache: Dict[str, Any] = {}
        self._wave_to_attack_id: Dict[int, Dict[int, int]] = {}
        self._hit_seq_by_attack: Dict[Tuple[int, int], int] = {}
        self._fallback_wave_state: Dict[int, Tuple[Any, int, Set[str]]] = {}
        sim.event_bus.subscribe(TurnBeginEvent, self._on_turn_begin)
        sim.event_bus.subscribe(ActionExecuteEvent, self._on_action)
        sim.event_bus.subscribe(DamageAppliedEvent, self._on_damage)
        if getattr(sim, "record_break_damage", False):
            sim.event_bus.subscribe(WeaknessBreakEvent, self._on_break)

    def _lookup_entity(self, name: str):
        if name not in self._ent_cache:
            for ent in getattr(self.sim, "entities", []):
                self._ent_cache[ent.name] = ent
        return self._ent_cache.get(name)

    def _skill_actor(self, name: str) -> str:
        ent = self._lookup_entity(name)
        if ent is not None and getattr(ent, "is_memosprite", False):
            return getattr(ent, "master_name", None) or name
        return name

    def _damage_actor(self, name: str, dtype_value: str) -> str:
        ent = self._lookup_entity(name)
        if ent is not None and getattr(ent, "is_memosprite", False):
            master = getattr(ent, "master_name", None) or name
            return f"{master} (忆灵)"
        if dtype_value == "Servant":
            return f"{name} (忆灵)"
        return name

    def _open_turn(self, av: float, owner: str) -> TurnRecord:
        self.current = TurnRecord(index=len(self.seq.turns) + 1, av=av, owner=owner)
        self.seq.turns.append(self.current)
        return self.current

    def _on_turn_begin(self, e: Any) -> None:
        self._open_turn(float(getattr(e, "av", 0.0)), e.actor_name)

    def _ensure_turn(self, av: float, owner: str) -> TurnRecord:
        if self.current is None or abs(av - self.current.av) > 0.02:
            return self._open_turn(av, owner)
        return self.current

    def _on_action(self, e: Any) -> None:
        self.raw_actions.append(e)
        self._ensure_turn(float(getattr(e, "av", 0.0)), "环境/插队")
        actor_ent = self._lookup_entity(e.actor_name)
        if actor_ent is not None and getattr(actor_ent, "is_countdown", False):
            return
        kind = getattr(e, "action_kind", None)
        raw_name = e.action_type or ""
        if raw_name == "FollowUpAttack" or kind == ActionKind.FOLLOW_UP:
            raw_name = ""
        elif raw_name.startswith("Ultimate (") and raw_name.endswith(")"):
            raw_name = raw_name[len("Ultimate ("):-1]
        act_id_int = int(getattr(e, "action_id", 0) or getattr(self.sim, "current_action_id", 0) or 0)
        self.current.skills.append(SkillCast(
            actor=self._skill_actor(e.actor_name),
            name=raw_name,
            skill_type=SKILL_TYPE_BY_KIND.get(kind, "Unknown"),
            config_id=(getattr(e, "skill_config_id", 0) or None),
            action_id=(act_id_int if act_id_int > 0 else None),
        ))

    def _is_enemy_actor(self, name: str) -> bool:
        ent = self._lookup_entity(name)
        return bool(ent is not None and getattr(ent, "is_enemy", False))

    def _alloc_attack_and_hit(
        self,
        action_id: Optional[int],
        attacker_disp: str,
        dtype_value: str,
        ability_name: Optional[str],
        target_name: Optional[str],
    ) -> Tuple[Optional[int], Optional[int]]:
        if action_id is None:
            return None, None
        wave_raw = int(getattr(self.sim, "_diag_last_dmg_wave", 0) or 0)
        if wave_raw > 0:
            w_map = self._wave_to_attack_id.setdefault(action_id, {})
            if wave_raw not in w_map:
                w_map[wave_raw] = len(w_map) + 1
            attack_id = w_map[wave_raw]
        else:
            sig = (attacker_disp, dtype_value, ability_name or "")
            prev_sig, cur_atk_id, seen_tgts = self._fallback_wave_state.get(action_id, (None, 0, set()))
            tgt_key = target_name or ""
            if cur_atk_id == 0 or sig != prev_sig or (tgt_key and tgt_key in seen_tgts):
                cur_atk_id += 1
                seen_tgts = set()
            if tgt_key:
                seen_tgts.add(tgt_key)
            self._fallback_wave_state[action_id] = (sig, cur_atk_id, seen_tgts)
            attack_id = cur_atk_id
        hk = (action_id, attack_id)
        hit_id = self._hit_seq_by_attack.get(hk, 0) + 1
        self._hit_seq_by_attack[hk] = hit_id
        return attack_id, hit_id

    def _on_damage(self, e: Any) -> None:
        if self._is_enemy_actor(e.attacker_name):
            return
        atk_ent = self._lookup_entity(e.attacker_name)
        if atk_ent is not None and (
            getattr(atk_ent, "is_countdown", False)
            or getattr(atk_ent, "is_battle_event", False)
        ):
            return
        self._ensure_turn(float(getattr(e, "av", 0.0)), "环境/插队")
        dtype = getattr(e, "damage_type", None)
        dtype_value = getattr(dtype, "value", "Direct")
        attacker_disp = self._damage_actor(e.attacker_name, dtype_value)
        act_id_int = int(getattr(e, "action_id", 0) or getattr(self.sim, "current_action_id", 0) or 0)
        action_id = act_id_int if act_id_int > 0 else None
        ability_name = str(getattr(self.sim, "_diag_last_dmg_ability", "") or "") or None
        modifier_name = str(getattr(self.sim, "_diag_last_dmg_modifier", "") or "") or None
        target_name = str(getattr(e, "target_name", "") or "") or None
        is_crit = None if dtype_value in ("True", "Break", "DoT") else bool(getattr(e, "is_crit", False))
        attack_id, hit_id = self._alloc_attack_and_hit(
            action_id, attacker_disp, dtype_value, ability_name, target_name
        )
        self.current.damages.append(DamageHit(
            attacker=attacker_disp,
            damage_type=dtype_value,
            damage=float(e.damage),
            is_crit=is_crit,
            target_name=target_name,
            ability_name=ability_name,
            modifier_name=modifier_name,
            action_id=action_id,
            attack_id=attack_id,
            hit_id=hit_id,
        ))

    def _on_break(self, e: Any) -> None:
        if self._is_enemy_actor(e.breaker_name):
            return
        self._ensure_turn(float(getattr(e, "av", 0.0)), "环境/插队")
        act_id_int = int(getattr(e, "action_id", 0) or getattr(self.sim, "current_action_id", 0) or 0)
        action_id = act_id_int if act_id_int > 0 else None
        target_name = str(getattr(e, "target_name", "") or "") or None
        self.current.damages.append(DamageHit(
            attacker=self._skill_actor(e.breaker_name),
            damage_type="Break",
            damage=float(e.break_damage),
            target_name=target_name,
            action_id=action_id,
        ))

    def finish(self) -> BattleSequence:
        self.seq.total_damage = sum(t.total_damage for t in self.seq.turns)
        self.seq.final_av = float(getattr(self.sim, "current_av", 0.0))
        return self.seq


def export_sim_sequence(sim: Any, av_budget: float, max_turns: int = 400, director: Any = None) -> BattleSequence:
    """自由运行一场模拟战斗并导出标准时序 (sim 须为已构造完毕的 TurnSimulator)。"""
    recorder = SequenceRecorder(sim)
    seq = recorder.seq
    steps = 0
    idle_steps = 0
    while steps < max_turns * 4 and len(seq.turns) <= max_turns:
        actor = sim.step()
        if director is not None:
            director.after_step()
        steps += 1
        if actor is None:
            idle_steps += 1
            if idle_steps > 100:
                break
        else:
            idle_steps = 0
        if float(getattr(sim, "current_av", 0.0)) > av_budget:
            break
    return recorder.finish()


def extract_decisions(path: str) -> List[Decision]:
    """从官方 JSONL 提取玩家决策脚本 (按日志顺序)。"""
    decisions: List[Decision] = []
    avatar_names: Dict[int, str] = {}
    with open(path, encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            entry = json.loads(line)
            ev = entry.get("event")
            data = entry.get("data") or {}
            if ev in ("OnSetBattleLineup", "OnBattleBegin"):
                _collect_avatar_names_from_event(ev, data, avatar_names)
                continue
            if ev != "OnUseSkill":
                continue
            avatar = data.get("avatar") or {}
            skill = data.get("skill") or {}
            if avatar.get("team") != "Player":
                continue
            auid = avatar.get("uid")
            actor = avatar_names.get(int(auid or 0)) if auid is not None else None
            if not actor:
                actor = KNOWN_AVATAR_NAMES.get(auid)
            kind = _DECISION_KIND_BY_TYPE.get(skill.get("type"))
            if actor and kind:
                decisions.append(Decision(
                    actor=actor,
                    kind=kind,
                    skill_id=int(skill.get("skill_config_id") or 0),
                    name=skill.get("name", ""),
                ))
    return decisions


def extract_enemy_activity(path: str) -> Dict[str, Any]:
    """从 OnStatChange 提取敌方行动与受击回能 (签名法)。"""
    events = []
    with open(path, "r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if line:
                events.append(json.loads(line))

    owner_at = []
    turn_starts = []
    cur = (None, None)
    for i, e in enumerate(events):
        if e.get("event") == "OnTurnBegin":
            o = e.get("data", {}).get("turn_owner") or {}
            cur = (o.get("team"), o.get("uid"))
            turn_starts.append(i)
        owner_at.append(cur)

    enemy_turns = collections.Counter()
    for i, e in enumerate(events):
        if e.get("event") == "OnTurnBegin":
            o = e.get("data", {}).get("turn_owner") or {}
            if o.get("team") == "Enemy":
                enemy_turns[o.get("uid")] += 1

    sp_series = collections.defaultdict(list)
    for i, e in enumerate(events):
        if e.get("event") == "OnStatChange":
            ent = e.get("data", {}).get("entity") or {}
            prop = e.get("data", {}).get("property") or {}
            if ent.get("team") == "Player" and prop.get("type") == "CurrentSP":
                sp_series[ent.get("uid")].append((i, float(prop.get("value") or 0.0)))

    hit_energy = {}
    targets_per_turn = collections.defaultdict(set)
    for uid, series in sp_series.items():
        prev = 0.0
        count = 0
        total = 0.0
        for i, v in series:
            d = v - prev
            prev = v
            if 3.5 <= d <= 17.0 and i < len(owner_at) and owner_at[i][0] == "Enemy":
                count += 1
                total += d
                t = bisect.bisect_right(turn_starts, i) - 1
                targets_per_turn[t].add(uid)
        if count:
            hit_energy[uid] = {"count": count, "total": round(total, 1)}

    wide_actions = sum(1 for s in targets_per_turn.values() if len(s) >= 3)
    return {
        "enemy_turns": dict(enemy_turns),
        "enemy_turn_total": sum(enemy_turns.values()),
        "hit_energy": hit_energy,
        "hit_energy_total_count": sum(v["count"] for v in hit_energy.values()),
        "hit_energy_total": round(sum(v["total"] for v in hit_energy.values()), 1),
        "wide_actions": wide_actions,
    }


def extract_trajectory(path: str) -> List[TrajectoryCast]:
    """从官方日志提取忆灵技施放轨迹 (AV 来自回合记录, 按 AV 排序)。"""
    seq = parse_golden_jsonl(path)
    out: List[TrajectoryCast] = []
    for t in seq.turns:
        for s in t.skills:
            if s.config_id in SPIRIT_TRAJECTORY_SKILLS:
                out.append(TrajectoryCast(av=float(t.av), actor=SPIRIT_TRAJECTORY_SKILLS[s.config_id], skill_id=s.config_id, name=s.name))
    out.sort(key=lambda c: c.av)
    return out


def extract_player_target_plan(path: str) -> List[Tuple[int, Tuple[str, ...], Tuple[int, ...]]]:
    """从官方日志提取玩家本体技能目标序列 (按 Normal/BPSkill/Ultra 出现顺序)。"""
    with open(path, "r", encoding="utf-8") as f:
        events = [json.loads(line) for line in f if line.strip()]

    stage_id = 0
    battle_started = False
    initial_enemy_uids: List[int] = []
    seen_init_uids: Set[int] = set()
    saw_first_init_enemy = False
    spawn_events_raw: List[Tuple[int, str]] = []
    for e in events:
        ev = e.get("event")
        data = e.get("data") or {}
        if ev == "OnBattleBegin":
            battle_started = True
            stage_id = int(data.get("stage_id") or 0)
            for w0 in data.get("wave0_enemies") or ():
                if not isinstance(w0, dict):
                    continue
                wuid = int(w0.get("uid") or 0)
                if wuid and wuid not in seen_init_uids:
                    seen_init_uids.add(wuid)
                    initial_enemy_uids.append(wuid)
        elif ev == "OnInitializeEnemy":
            en = data.get("enemy") or {}
            uid = int(en.get("uid") or 0)
            name = str(en.get("name") or "")
            if not battle_started:
                if uid and uid not in seen_init_uids:
                    seen_init_uids.add(uid)
                    initial_enemy_uids.append(uid)
            else:
                saw_first_init_enemy = True
                if uid and name:
                    spawn_events_raw.append((uid, name))
        elif ev == "OnStatChange" and not battle_started and not saw_first_init_enemy:
            ent = data.get("entity") or {}
            if ent.get("team") == "Enemy":
                uid = int(ent.get("uid") or 0)
                if uid and uid not in seen_init_uids:
                    seen_init_uids.add(uid)
                    initial_enemy_uids.append(uid)

    from simulator.vm.reconcile.metadata_post import build_enemy_uid_map

    uid_map, _, _ = build_enemy_uid_map(stage_id, initial_enemy_uids, spawn_events_raw)

    def uid_to_name(uid):
        return uid_map.get(uid)

    def _ref_player_uid(ref: Mapping[str, Any]) -> int:
        if bool(ref.get("is_servant")) and ref.get("summoner_uid"):
            return int(ref["summoner_uid"])
        return int(ref.get("uid") or 0)

    friend_select_skills = _get_friend_select_skill_ids()
    avatar_uid_to_name = {**KNOWN_AVATAR_NAMES, **_extract_log_avatar_names(events)}
    player_skill_targets = []
    seen_battle_begin = False
    for i, e in enumerate(events):
        ev_name = e.get("event")
        if ev_name == "OnBattleBegin":
            seen_battle_begin = True
            continue
        if ev_name == "OnUseSkill":
            d = e.get("data", {})
            av = d.get("avatar", {})
            s = d.get("skill", {})
            stype = s.get("type")
            sid = int(s.get("skill_config_id") or 0)
            if sid <= 0 or stype in ("Maze", "MazeNormal") or not seen_battle_begin:
                continue
            if (d.get("caster") or {}).get("entity_type") in ("BattleEvent", "LevelEntity"):
                continue
            if av.get("team") == "Player" and stype in ("Normal", "BPSkill", "Ultra"):
                if sid in SPIRIT_TRAJECTORY_SKILLS:
                    continue
                hit_uids: List[int] = []
                v2_sel = d.get("selected_target")
                v2_tgts = d.get("targets") or ()
                v2_subs = d.get("sub_targets") or ()
                if sid in friend_select_skills:
                    sel_uid: Optional[int] = None
                    if isinstance(v2_sel, dict) and v2_sel.get("team") == "Player":
                        cand = _ref_player_uid(v2_sel)
                        if cand > 0:
                            sel_uid = cand
                    elif isinstance(v2_tgts, list):
                        for t_item in v2_tgts:
                            if isinstance(t_item, dict) and t_item.get("team") == "Player":
                                cand = _ref_player_uid(t_item)
                                if cand > 0:
                                    sel_uid = cand
                                    break
                    if sel_uid is None:
                        sel_uid = _infer_friend_select_target_uid(events, i, av.get("uid"))
                    if sel_uid is not None:
                        hit_uids.append(sel_uid)
                    named_targets = tuple(avatar_uid_to_name[u] for u in hit_uids if u in avatar_uid_to_name)
                    player_skill_targets.append((sid, named_targets, tuple(hit_uids)))
                    continue
                if isinstance(v2_sel, dict) or v2_tgts or v2_subs:
                    for ref in ([v2_sel] if isinstance(v2_sel, dict) else []) + list(v2_tgts) + list(v2_subs):
                        if not isinstance(ref, dict) or ref.get("team") != "Enemy":
                            continue
                        u = int(ref.get("uid") or 0)
                        if u > 0 and u not in hit_uids:
                            hit_uids.append(u)
                else:
                    for j in range(i + 1, min(i + 100, len(events))):
                        ev2 = events[j]
                        if ev2.get("event") in ("OnUseSkill", "OnTurnBegin"):
                            break
                        if ev2.get("event") == "OnStatChange":
                            d2 = ev2.get("data", {})
                            ent = d2.get("entity", {})
                            prop = d2.get("property", {})
                            if ent.get("team") == "Enemy" and prop.get("type") == "CurrentHP":
                                u = ent.get("uid")
                                if u not in hit_uids:
                                    hit_uids.append(u)
                named_targets = tuple(uid_to_name(u) for u in hit_uids if uid_to_name(u) is not None)
                player_skill_targets.append((sid, named_targets, tuple(hit_uids)))
    return player_skill_targets


def _extract_servant_friend_select_targets(path: str) -> Dict[int, collections.deque]:
    """从日志提取 FriendSelect 忆灵技目标队列 (按 skill_config_id FIFO 排队)。"""
    out: Dict[int, collections.deque] = collections.defaultdict(collections.deque)
    friend_select_skills = _get_friend_select_skill_ids()
    if not friend_select_skills:
        return out
    with open(path, encoding="utf-8") as f:
        events = [json.loads(line) for line in f if line.strip()]
    avatar_uid_to_name = {**KNOWN_AVATAR_NAMES, **_extract_log_avatar_names(events)}
    for i, e in enumerate(events):
        if e.get("event") != "OnUseSkill":
            continue
        d = e.get("data", {})
        av = d.get("avatar", {})
        s = d.get("skill", {})
        if av.get("team") == "Player" and s.get("type") == "Servant":
            sid = int(s.get("skill_config_id") or 0)
            if sid in friend_select_skills:
                sel_uid: Optional[int] = None
                v2_sel = d.get("selected_target")
                if isinstance(v2_sel, dict) and v2_sel.get("team") == "Player":
                    cand = int(v2_sel.get("summoner_uid") or v2_sel.get("uid") or 0) if v2_sel.get("is_servant") else int(v2_sel.get("uid") or 0)
                    if cand > 0:
                        sel_uid = cand
                elif isinstance(d.get("targets"), list):
                    for t_item in d["targets"]:
                        if isinstance(t_item, dict) and t_item.get("team") == "Player":
                            cand = int(t_item.get("summoner_uid") or t_item.get("uid") or 0) if t_item.get("is_servant") else int(t_item.get("uid") or 0)
                            if cand > 0:
                                sel_uid = cand
                                break
                if sel_uid is None:
                    sel_uid = _infer_friend_select_target_uid(events, i, av.get("uid"))
                hit_uids = (sel_uid,) if sel_uid is not None else ()
                named_targets = tuple(avatar_uid_to_name[u] for u in hit_uids if u in avatar_uid_to_name)
                out[sid].append((named_targets, hit_uids))
    return out


def extract_timeline(path: str) -> List[TimelineItem]:
    """从官方日志提取完整施放时间线 (本体决策 + 忆灵技, 含 AV, 按 AV 排序)。"""
    seq = parse_golden_jsonl(path)
    target_plan = extract_player_target_plan(path)
    servant_fs_targets = _extract_servant_friend_select_targets(path)
    # 通用检测：识别实机中插在敌方两动之间的抢断终结技
    between_sub_ults: Set[Tuple[float, int]] = set()
    try:
        with open(path, "r", encoding="utf-8") as _f:
            _cur_av = 0.0
            _cur_enemy_uid: Optional[int] = None
            _pending_ults: List[Tuple[float, int]] = []
            for _line in _f:
                if not _line.strip():
                    continue
                _ev = json.loads(_line)
                _et = _ev.get("event")
                _d = _ev.get("data") or {}
                if _et == "OnTurnBegin":
                    _cur_av = float(_d.get("action_value", _cur_av))
                    _ow = _d.get("turn_owner")
                    _cur_enemy_uid = int(_ow.get("uid")) if isinstance(_ow, dict) and _ow.get("team") == "Enemy" and _ow.get("uid") else None
                    _pending_ults = []
                elif _cur_enemy_uid is not None:
                    if _et == "OnUseSkill":
                        _av_ent = _d.get("avatar") or {}
                        _sk = _d.get("skill") or {}
                        if _av_ent.get("team") == "Player" and _sk.get("type") == "Ultra":
                            _pending_ults.append((round(_cur_av, 2), int(_sk.get("skill_config_id") or 0)))
                    elif _pending_ults and _et == "OnInitializeEnemy":
                        between_sub_ults.update(_pending_ults)
                        _pending_ults = []
                    elif _pending_ults and _et == "OnStatChange":
                        _ent = _d.get("entity") or {}
                        _prop = _d.get("property") or {}
                        if _ent.get("team") == "Enemy" and _ent.get("uid") == _cur_enemy_uid and _prop.get("type") == "CurrentSP" and float(_prop.get("value", -1.0)) == 0.0:
                            between_sub_ults.update(_pending_ults)
                            _pending_ults = []
    except Exception:
        pass
    target_idx = 0
    known_actor_names = set(KNOWN_AVATAR_NAMES.values()) | set(seq.avatar_names.values())
    items: List[TimelineItem] = []
    for turn_seq, t in enumerate(seq.turns):
        for s in t.skills:
            if s.config_id in SPIRIT_TRAJECTORY_SKILLS:
                s_t_ids = None
                s_t_uids = None
                fs_q = servant_fs_targets.get(int(s.config_id)) if s.config_id else None
                if fs_q:
                    p_targets, p_uids = fs_q.popleft()
                    if p_targets:
                        s_t_ids = p_targets
                    if p_uids:
                        s_t_uids = p_uids
                items.append(TimelineItem(float(t.av), "spirit", SPIRIT_TRAJECTORY_SKILLS[s.config_id], s.config_id, s.name, target_ids=s_t_ids, turn_owner=t.owner, turn_seq=turn_seq, target_uids=s_t_uids))
            elif s.actor in known_actor_names:
                kind = _DECISION_KIND_BY_TYPE.get(s.skill_type)
                if kind:
                    t_ids = None
                    t_uids = None
                    if target_idx < len(target_plan):
                        match_idx = target_idx
                        if target_plan[match_idx][0] != s.config_id:
                            for k in range(target_idx + 1, min(target_idx + 6, len(target_plan))):
                                if target_plan[k][0] == s.config_id:
                                    match_idx = k
                                    break
                        p_sid, p_targets, p_uids = target_plan[match_idx]
                        if p_sid == s.config_id:
                            if kind == "basic" or s.config_id in _get_friend_select_skill_ids():
                                if p_targets:
                                    t_ids = p_targets
                                if p_uids:
                                    t_uids = p_uids
                            elif kind == "ult" and s.config_id in _get_enemy_select_ultra_skill_ids():
                                if p_targets:
                                    t_ids = p_targets[:1]
                                if p_uids:
                                    t_uids = p_uids[:1]
                            target_idx = match_idx + 1
                    is_between = (kind == "ult" and (round(float(t.av), 2), int(s.config_id)) in between_sub_ults)
                    items.append(TimelineItem(float(t.av), kind, s.actor, s.config_id, s.name, target_ids=t_ids, turn_owner=t.owner, turn_seq=turn_seq, target_uids=t_uids, between_enemy_sub_actions=is_between))
                elif s.config_id and int(s.config_id) in _get_common_ultra_skill_ids():
                    items.append(TimelineItem(float(t.av), "common_ult", s.actor, int(s.config_id), s.name, turn_owner=t.owner, turn_seq=turn_seq))
    items.sort(key=lambda x: x.av)
    return items


def extract_enemy_target_plan(path: str) -> List[Dict[str, Any]]:
    """从官方日志提取确定性敌方行动目标序列 (供轨迹对账 TraceTargetProvider 使用)。"""
    with open(path, "r", encoding="utf-8") as f:
        events = [json.loads(line) for line in f if line.strip()]

    uid_to_name = {**KNOWN_AVATAR_NAMES, **_extract_log_avatar_names(events)}
    plan = []
    cur_turn = None
    last_hp: Dict[int, float] = {}
    current_sp: Dict[int, float] = {}
    sp_at_turn_start: Dict[int, float] = {}
    turn_hp_lost: Set[int] = set()
    for e in events:
        ev = e.get("event")
        data = e.get("data", {})
        if ev == "OnTurnBegin":
            owner = data.get("turn_owner")
            if isinstance(owner, dict) and owner.get("team") == "Enemy":
                cur_turn = {
                    "av": float(data.get("action_value", 0.0)),
                    "enemy_uid": owner.get("uid"),
                    "targets": [],
                    "sub_targets": [],
                    "sub_hp_targets": [],
                    "closed": False,
                }
                plan.append(cur_turn)
                sp_at_turn_start = dict(current_sp)
                turn_hp_lost = set()
            else:
                cur_turn = None
        elif cur_turn is not None and not cur_turn["closed"] and ev == "OnUseSkill":
            avatar = data.get("avatar") or {}
            if avatar.get("team") == "Player":
                cur_turn["closed"] = True
        elif ev == "OnStatChange":
            ent = data.get("entity", {})
            prop = data.get("property", {})
            ptype = prop.get("type")
            val = float(prop.get("value", 0.0) or 0.0)
            uid = ent.get("uid")
            if ent.get("team") == "Player" and ptype == "CurrentHP":
                prev_hp = last_hp.get(uid, val)
                if val > 400.0:
                    last_hp[uid] = val
                if (
                    cur_turn is not None
                    and not cur_turn["closed"]
                    and val > 400.0
                    and val < prev_hp - 100.0
                ):
                    pname = uid_to_name.get(uid)
                    if pname:
                        turn_hp_lost.add(uid)
                        if not cur_turn["sub_hp_targets"]:
                            cur_turn["sub_hp_targets"].append([])
                        cur_turn["sub_hp_targets"][-1].append(pname)
            elif (
                cur_turn is not None
                and not cur_turn["closed"]
                and ent.get("team") == "Enemy"
                and uid == cur_turn["enemy_uid"]
                and ptype == "CurrentSP"
                and val == 0.0
            ):
                cur_turn["sub_targets"].append([])
                cur_turn["sub_hp_targets"].append([])
            elif ent.get("team") == "Player" and ptype == "CurrentSP":
                current_sp[uid] = val
                pname = uid_to_name.get(uid)
                sp_start = sp_at_turn_start.get(uid)
                is_static_residual = (sp_start is not None and abs(val - sp_start) < 1e-4)

                if cur_turn is not None and not cur_turn["closed"] and pname and 0 < val <= 30.0:
                    if is_static_residual and uid not in turn_hp_lost:
                        if cur_turn["av"] < 100.0:
                            actual_target = "小伊卡"
                        else:
                            actual_target = pname
                    else:
                        actual_target = pname

                    cur_turn["targets"].append(actual_target)
                    if not cur_turn["sub_targets"]:
                        cur_turn["sub_targets"].append([])
                    if actual_target not in cur_turn["sub_targets"][-1] or cur_turn["enemy_uid"] in (100009, 100013):
                        cur_turn["sub_targets"][-1].append(actual_target)
    for p in plan:
        if not p["targets"] and p["sub_hp_targets"]:
            for sub in p["sub_hp_targets"]:
                for t in sub:
                    if t not in p["targets"]:
                        p["targets"].append(t)
        for i in range(len(p["sub_targets"])):
            if not p["sub_targets"][i] and i < len(p["sub_hp_targets"]):
                p["sub_targets"][i] = list(dict.fromkeys(p["sub_hp_targets"][i]))
    return plan
