# coding: utf-8
"""对账与插件自动生成器数据模型与公共辅助（从 reconcile_generator.py 拆分）。"""

from __future__ import annotations

import json
import os
import re
from dataclasses import dataclass, field
from typing import Any, Dict, List, Mapping, Optional, Set, Tuple

from simulator.db.character_db import CharacterDB

ROOT_DIR = os.path.dirname(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))))
DEFAULT_CHAR_DB_PATH = os.path.join(ROOT_DIR, "data", "character_db_export.json")
SKIP_SENTINEL = "__SKIP__"

_SERVANT_SKILL_EFFECT_CACHE: Optional[Dict[int, str]] = None
_AVATAR_SKILL_EFFECT_CACHE: Optional[Dict[int, str]] = None
_AVATAR_SKILL_TRIGGER_KEY_CACHE: Optional[Dict[int, str]] = None
_AVATAR_SKILL_STANCE_CACHE: Optional[Dict[int, float]] = None
_AVATAR_SKILL_STANCE_PAIR_CACHE: Optional[Dict[int, Tuple[float, float]]] = None
_AVATAR_DAMAGE_TYPE_CACHE: Optional[Dict[int, str]] = None
_AVATAR_SKILL_JSON_PATH_CACHE: Optional[Dict[int, str]] = None
_CHAR_SKILL_TARGET_INFO_CACHE: Dict[str, Dict[str, Tuple[str, str]]] = {}
_AVATAR_BOUNCE_INSERT_UIDS_CACHE: Optional[Set[int]] = None
_SERVANT_BOUNCE_SKILL_IDS_CACHE: Optional[Set[int]] = None


def _has_random_single_retarget(ldr: Any, node: Any, seen_tpls: Set[str]) -> bool:
    """递归检查 Ability / TaskListTemplate 节点是否包含随机单体 Retarget (弹射)。"""
    if isinstance(node, dict):
        nt = node.get("$type")
        if nt == "RPG.GameCore.TargetShuffle":
            return True
        if nt == "RPG.GameCore.IncludeTaskListTemplate":
            tpl_name = str(node.get("Name") or "")
            if tpl_name and tpl_name not in seen_tpls:
                seen_tpls.add(tpl_name)
                tpl = ldr.get_global_template(tpl_name)
                if tpl and _has_random_single_retarget(ldr, tpl, seen_tpls):
                    return True
        if nt in ("RPG.GameCore.Retarget", "GLOABNLLLEL") and bool(node.get("ByRandom")):
            mn = node.get("MaxNumber")
            if isinstance(mn, dict):
                if not mn.get("IsDynamic"):
                    fv = mn.get("FixedValue")
                    val = float(fv.get("Value", 0.0)) if isinstance(fv, dict) else float(fv or 0.0)
                    if val == 1.0:
                        return True
            elif mn == 1:
                return True
        for v in node.values():
            if _has_random_single_retarget(ldr, v, seen_tpls):
                return True
    elif isinstance(node, list):
        for v in node:
            if _has_random_single_retarget(ldr, v, seen_tpls):
                return True
    return False


def _get_avatar_bounce_insert_uids() -> Set[int]:
    """从官方 AvatarConfig / ConfigAbility 检测追加攻击含随机单体 Retarget (弹射) 的角色 UID 集合。"""
    global _AVATAR_BOUNCE_INSERT_UIDS_CACHE
    if _AVATAR_BOUNCE_INSERT_UIDS_CACHE is not None:
        return _AVATAR_BOUNCE_INSERT_UIDS_CACHE
    out: Set[int] = set()
    try:
        from simulator.vm.loader import GameDataLoader

        ldr = GameDataLoader()
        ldr.ensure_ability_index()

        excel_dir = os.path.join(ROOT_DIR, "data", "TurnBasedGameData", "ExcelOutput")
        for fname in ("AvatarConfig.json", "AvatarConfigEnhanced.json", "AvatarConfigLD.json"):
            path = os.path.join(excel_dir, fname)
            if not os.path.exists(path):
                continue
            with open(path, "r", encoding="utf-8") as f:
                rows = json.load(f)
            if not isinstance(rows, list):
                continue
            for row in rows:
                if not isinstance(row, dict):
                    continue
                aid = int(row.get("AvatarID") or 0)
                jp = str(row.get("JsonPath") or "")
                if not aid or not jp or aid in out:
                    continue
                cfg = ldr._read_json(jp)
                if not isinstance(cfg, dict):
                    continue
                cand_abs: List[str] = [str(a) for a in (cfg.get("AbilityList") or ()) if a]
                for item in cfg.get("SkillAbilityList") or ():
                    if isinstance(item, dict):
                        cand_abs.extend(str(a) for a in (item.get("AbilityList") or ()) if a)
                for ab_s in cand_abs:
                    if "Insert" not in ab_s:
                        continue
                    ab = ldr.get_ability(ab_s)
                    if ab and _has_random_single_retarget(ldr, ab, set()):
                        out.add(aid)
                        break
    except Exception:
        pass
    _AVATAR_BOUNCE_INSERT_UIDS_CACHE = out
    return out


def _get_servant_bounce_skill_ids() -> Set[int]:
    """从官方 AvatarServantConfig / AvatarServantSkillConfig 检测含随机单体弹射的主动忆灵技 SkillID。"""
    global _SERVANT_BOUNCE_SKILL_IDS_CACHE
    if _SERVANT_BOUNCE_SKILL_IDS_CACHE is not None:
        return _SERVANT_BOUNCE_SKILL_IDS_CACHE
    out: Set[int] = set()
    try:
        from simulator.vm.loader import GameDataLoader

        ldr = GameDataLoader()
        ldr.ensure_ability_index()
        excel_dir = os.path.join(ROOT_DIR, "data", "TurnBasedGameData", "ExcelOutput")
        sv_path = os.path.join(excel_dir, "AvatarServantConfig.json")
        sk_path = os.path.join(excel_dir, "AvatarServantSkillConfig.json")
        if not (os.path.exists(sv_path) and os.path.exists(sk_path)):
            _SERVANT_BOUNCE_SKILL_IDS_CACHE = out
            return out
        with open(sv_path, "r", encoding="utf-8") as f:
            sv_rows = json.load(f)
        with open(sk_path, "r", encoding="utf-8") as f:
            sk_rows = json.load(f)
        sid_to_tkey: Dict[int, str] = {}
        if isinstance(sk_rows, list):
            for row in sk_rows:
                if not isinstance(row, dict):
                    continue
                sid = int(row.get("SkillID") or 0)
                tkey = str(row.get("SkillTriggerKey") or "")
                if sid and tkey and sid not in sid_to_tkey:
                    sid_to_tkey[sid] = tkey
        if isinstance(sv_rows, list):
            for sv in sv_rows:
                if not isinstance(sv, dict):
                    continue
                jp = str(sv.get("Config") or "")
                if not jp:
                    continue
                cfg = ldr._read_json(jp)
                if not isinstance(cfg, dict):
                    continue
                passive_keys: Set[str] = set()
                ab_by_key: Dict[str, List[str]] = {}
                for sk in cfg.get("SkillList") or ():
                    if not isinstance(sk, dict):
                        continue
                    kname = str(sk.get("Name") or "")
                    if not kname:
                        continue
                    if str(sk.get("UseType") or "") == "Passive":
                        passive_keys.add(kname)
                    eab = str(sk.get("EntryAbility") or "")
                    if eab:
                        ab_by_key.setdefault(kname, []).append(eab)
                for item in cfg.get("SkillAbilityList") or ():
                    if not isinstance(item, dict):
                        continue
                    kname = str(item.get("Skill") or "")
                    if not kname:
                        continue
                    for ab_s in item.get("AbilityList") or ():
                        if ab_s:
                            ab_by_key.setdefault(kname, []).append(str(ab_s))
                bounce_keys: Set[str] = set()
                for kname, ab_names in ab_by_key.items():
                    if kname in passive_keys:
                        continue
                    for ab_s in ab_names:
                        ab = ldr.get_ability(ab_s)
                        if ab and _has_random_single_retarget(ldr, ab, set()):
                            bounce_keys.add(kname)
                            break
                if not bounce_keys:
                    continue
                for raw_sid in sv.get("SkillIDList") or ():
                    sid = int(raw_sid or 0)
                    tkey = sid_to_tkey.get(sid, "")
                    if sid and tkey and tkey not in passive_keys and tkey in bounce_keys:
                        out.add(sid)
    except Exception:
        pass
    _SERVANT_BOUNCE_SKILL_IDS_CACHE = out
    return out


def _get_servant_skill_effects() -> Dict[int, str]:
    """从官方 ExcelOutput/AvatarServantSkillConfig.json 加载 SkillID -> SkillEffect 映射。"""
    global _SERVANT_SKILL_EFFECT_CACHE
    if _SERVANT_SKILL_EFFECT_CACHE is not None:
        return _SERVANT_SKILL_EFFECT_CACHE
    out: Dict[int, str] = {}
    path = os.path.join(
        ROOT_DIR, "data", "TurnBasedGameData", "ExcelOutput", "AvatarServantSkillConfig.json"
    )
    if os.path.exists(path):
        try:
            with open(path, "r", encoding="utf-8") as f:
                rows = json.load(f)
            if isinstance(rows, list):
                for row in rows:
                    sid = int(row.get("SkillID") or 0)
                    eff = str(row.get("SkillEffect") or "")
                    if sid and eff and sid not in out:
                        out[sid] = eff
        except Exception:
            pass
    _SERVANT_SKILL_EFFECT_CACHE = out
    return out


def _get_avatar_skill_effects() -> Dict[int, str]:
    """从官方 ExcelOutput/AvatarSkillConfig.json 加载 SkillID -> SkillEffect 映射。"""
    global _AVATAR_SKILL_EFFECT_CACHE
    if _AVATAR_SKILL_EFFECT_CACHE is not None:
        return _AVATAR_SKILL_EFFECT_CACHE
    out: Dict[int, str] = {}
    path = os.path.join(
        ROOT_DIR, "data", "TurnBasedGameData", "ExcelOutput", "AvatarSkillConfig.json"
    )
    if os.path.exists(path):
        try:
            with open(path, "r", encoding="utf-8") as f:
                rows = json.load(f)
            if isinstance(rows, list):
                for row in rows:
                    sid = int(row.get("SkillID") or 0)
                    eff = str(row.get("SkillEffect") or "")
                    if sid and eff and sid not in out:
                        out[sid] = eff
        except Exception:
            pass
    _AVATAR_SKILL_EFFECT_CACHE = out
    return out


def _get_avatar_skill_trigger_keys() -> Dict[int, str]:
    """从官方 ExcelOutput/AvatarSkillConfig.json 加载 SkillID -> SkillTriggerKey 映射。"""
    global _AVATAR_SKILL_TRIGGER_KEY_CACHE
    if _AVATAR_SKILL_TRIGGER_KEY_CACHE is not None:
        return _AVATAR_SKILL_TRIGGER_KEY_CACHE
    out: Dict[int, str] = {}
    path = os.path.join(
        ROOT_DIR, "data", "TurnBasedGameData", "ExcelOutput", "AvatarSkillConfig.json"
    )
    if os.path.exists(path):
        try:
            with open(path, "r", encoding="utf-8") as f:
                rows = json.load(f)
            if isinstance(rows, list):
                for row in rows:
                    sid = int(row.get("SkillID") or 0)
                    tkey = str(row.get("SkillTriggerKey") or "")
                    if sid and tkey and sid not in out:
                        out[sid] = tkey
        except Exception:
            pass
    _AVATAR_SKILL_TRIGGER_KEY_CACHE = out
    return out


def _get_avatar_skill_target_info(skill_id: int) -> Tuple[str, str]:
    """从官方 AvatarConfig / AvatarConfigEnhanced 与角色 Config JSON 读取技能的 (TargetType, SubTargetType)。"""
    if not skill_id:
        return ("", "")
    global _AVATAR_SKILL_JSON_PATH_CACHE
    if _AVATAR_SKILL_JSON_PATH_CACHE is None:
        out: Dict[int, str] = {}
        excel_dir = os.path.join(ROOT_DIR, "data", "TurnBasedGameData", "ExcelOutput")
        for fname, override in (
            ("AvatarConfig.json", True),
            ("AvatarConfigEnhanced.json", True),
            ("AvatarConfigLD.json", False),
        ):
            path = os.path.join(excel_dir, fname)
            if not os.path.exists(path):
                continue
            try:
                with open(path, "r", encoding="utf-8") as f:
                    rows = json.load(f)
            except Exception:
                continue
            if not isinstance(rows, list):
                continue
            for row in rows:
                if not isinstance(row, dict):
                    continue
                jp = str(row.get("JsonPath") or "")
                if not jp:
                    continue
                for raw_sid in row.get("SkillList") or ():
                    sid = int(raw_sid or 0)
                    if sid and (override or sid not in out):
                        out[sid] = jp
        _AVATAR_SKILL_JSON_PATH_CACHE = out

    json_path = _AVATAR_SKILL_JSON_PATH_CACHE.get(int(skill_id), "")
    tkey = _get_avatar_skill_trigger_keys().get(int(skill_id), "")
    if not json_path or not tkey:
        return ("", "")

    if json_path not in _CHAR_SKILL_TARGET_INFO_CACHE:
        sk_map: Dict[str, Tuple[str, str]] = {}
        cfg_path = os.path.join(ROOT_DIR, "data", "TurnBasedGameData", json_path)
        try:
            with open(cfg_path, "r", encoding="utf-8") as f:
                cfg = json.load(f)
            if isinstance(cfg, dict):
                for sk in cfg.get("SkillList") or ():
                    if not isinstance(sk, dict):
                        continue
                    sk_name = str(sk.get("Name") or "")
                    if not sk_name:
                        continue
                    ti = sk.get("TargetInfo") or {}
                    if isinstance(ti, dict):
                        sk_map[sk_name] = (
                            str(ti.get("TargetType") or ""),
                            str(ti.get("SubTargetType") or ""),
                        )
        except (OSError, json.JSONDecodeError):
            pass
        _CHAR_SKILL_TARGET_INFO_CACHE[json_path] = sk_map

    return _CHAR_SKILL_TARGET_INFO_CACHE[json_path].get(tkey, ("", ""))


def _get_avatar_skill_stance_pairs() -> Dict[int, Tuple[float, float]]:
    """从官方 AvatarSkillConfig.json 与 AvatarServantSkillConfig.json 加载 SkillID -> (主目标削韧, 副目标削韧) 映射。"""
    global _AVATAR_SKILL_STANCE_PAIR_CACHE
    if _AVATAR_SKILL_STANCE_PAIR_CACHE is not None:
        return _AVATAR_SKILL_STANCE_PAIR_CACHE
    out: Dict[int, Tuple[float, float]] = {}
    for fname in ("AvatarSkillConfig.json", "AvatarServantSkillConfig.json"):
        path = os.path.join(
            ROOT_DIR, "data", "TurnBasedGameData", "ExcelOutput", fname
        )
        if not os.path.exists(path):
            continue
        try:
            with open(path, "r", encoding="utf-8") as f:
                rows = json.load(f)
            if isinstance(rows, list):
                for row in rows:
                    sid = int(row.get("SkillID") or 0)
                    if not sid or sid in out:
                        continue
                    ssl = row.get("ShowStanceList") or []
                    vals = [
                        float(v.get("Value", 0.0) if isinstance(v, dict) else (v or 0.0))
                        for v in ssl
                    ]
                    if not vals:
                        continue
                    pri = vals[0] if vals[0] > 0.0 else max(vals)
                    sub = vals[1] if (len(vals) >= 2 and vals[1] > 0.0) else pri
                    if pri > 0.0:
                        out[sid] = (pri, sub)
        except Exception:
            pass
    _AVATAR_SKILL_STANCE_PAIR_CACHE = out
    return out


def _get_avatar_skill_stances() -> Dict[int, float]:
    """从官方 ExcelOutput/AvatarSkillConfig.json 与 AvatarServantSkillConfig.json 加载 SkillID -> 主目标削韧值映射。"""
    global _AVATAR_SKILL_STANCE_CACHE
    if _AVATAR_SKILL_STANCE_CACHE is not None:
        return _AVATAR_SKILL_STANCE_CACHE
    out: Dict[int, float] = {
        sid: pair[0] for sid, pair in _get_avatar_skill_stance_pairs().items()
    }
    _AVATAR_SKILL_STANCE_CACHE = out
    return out


def _get_avatar_damage_types() -> Dict[int, str]:
    """从官方 ExcelOutput/AvatarConfig.json 加载 AvatarID -> 规范元素名映射。"""
    global _AVATAR_DAMAGE_TYPE_CACHE
    if _AVATAR_DAMAGE_TYPE_CACHE is not None:
        return _AVATAR_DAMAGE_TYPE_CACHE
    out: Dict[int, str] = {}
    path = os.path.join(
        ROOT_DIR, "data", "TurnBasedGameData", "ExcelOutput", "AvatarConfig.json"
    )
    if os.path.exists(path):
        try:
            with open(path, "r", encoding="utf-8") as f:
                rows = json.load(f)
            if isinstance(rows, list):
                for row in rows:
                    aid = int(row.get("AvatarID") or 0)
                    dt = str(row.get("DamageType") or "")
                    if aid and dt:
                        out[aid] = "Lightning" if dt == "Thunder" else dt
        except Exception:
            pass
    _AVATAR_DAMAGE_TYPE_CACHE = out
    return out


@dataclass
class EnemyHitRecord:
    """从实机日志敌方回合自动提取的我方受击目标记录。"""

    av: float
    enemy_uid: int
    hit_allies: List[str] = field(default_factory=list)
    hit_counts: Dict[str, int] = field(default_factory=dict)
    had_hp_drop: bool = False
    had_passive_heal: bool = False
    sp_gain_counts: Dict[str, int] = field(default_factory=dict)
    first_memo_owner: Optional[str] = None
    sub_records: List["EnemyHitRecord"] = field(default_factory=list, repr=False)
    v2_hit_targets: List[str] = field(default_factory=list)
    v2_selected_target: Optional[str] = None
    v2_skill_id: int = 0


@dataclass
class AhaTurnRecord:
    """从实机日志自动提取的阿哈回合（敌方弹射扣血 + 我方伴生微伤）。"""

    av: float
    enemy_damages: List[Tuple[int, float]] = field(default_factory=list)
    ally_chip_hits: List[str] = field(default_factory=list)
    ally_sp_gain_counts: Dict[str, int] = field(default_factory=dict)
    lethal_enemy_uids: Set[int] = field(default_factory=set)
    shielded_enemy_uids: Set[int] = field(default_factory=set)


@dataclass
class AmbiguousMemospriteSlot:
    """敌方回合内存在差额 (missing_hits > 0) 且有多种分配候选的待确认位点。"""

    key: Tuple[float, int, str]
    av: float
    enemy_uid: int
    kind: str
    candidates: List[Tuple[str, ...]]
    default_choice: Tuple[str, ...]


@dataclass
class InferredMemospriteHit:
    """差额反推或二次确认锁定的忆灵受击/敌方跳过记录。"""

    av: float
    enemy_uid: int
    kind: str
    targets: Tuple[str, ...]
    source: str


@dataclass
class EnemyHitMismatch:
    """敌方回合现场三方（官方期望 / 日志实录 / 模拟实际）命中集合不一致的诊断项。"""

    av: float
    enemy_name: str
    log_hits: Tuple[str, ...]
    sim_hits: Tuple[str, ...]
    skill_id: int = 0
    skill_key: str = ""
    expected_scope: str = ""
    expected_hits: Tuple[str, ...] = ()


@dataclass
class LogMetadata:
    """从实机战斗日志提取的通用元信息。"""

    log_path: str
    tag: str
    stage_id: int
    team_uids: List[int]
    team_names: List[str]
    enemy_hits: List[EnemyHitRecord]
    final_av: float
    enemy_uid_map: Dict[int, str] = field(default_factory=dict)
    ally_ult_targets: Dict[str, List[str]] = field(default_factory=dict)
    enemy_retarget_picks: List[Tuple[float, int, int]] = field(default_factory=list)
    servant_retarget_indices: Set[int] = field(default_factory=set)
    ally_retarget_picks: List[Tuple[float, int, int]] = field(default_factory=list)
    random_config_draws: List[Tuple[float, int, int]] = field(default_factory=list)
    player_enemy_targets: Dict[Tuple[float, str], List[str]] = field(default_factory=dict)
    servant_targets: Dict[Tuple[float, str], List[Optional[str]]] = field(default_factory=dict)
    aha_turns: List[AhaTurnRecord] = field(default_factory=list)
    windwalk_enemy_uids: Set[int] = field(default_factory=set)
    windwalk_events: List[Tuple[float, int]] = field(default_factory=list)
    slow_hits: Set[Tuple[float, str]] = field(default_factory=set)
    quantum_entangle_resists: Set[Tuple[float, str]] = field(default_factory=set)
    enemy_hp_at_turn_end: Dict[Tuple[float, str], float] = field(default_factory=dict)
    enemy_spawns: List[Tuple[float, int, str]] = field(default_factory=list)
    gluttony_enemy_names: Set[str] = field(default_factory=set)
    entry_element: Optional[str] = None
    entry_toughness: float = 10.0
    team_leader_name: Optional[str] = None
    player_obs_speeds: Dict[int, List[float]] = field(default_factory=dict)
    random_chance_triggers: List[Tuple[float, int]] = field(default_factory=list)
    enhanced_avatars: Set[int] = field(default_factory=set)
    enemy_debuff_hits: Tuple[Tuple[float, int, str], ...] = ()
    enemy_action_delay_deltas: List[Tuple[float, int, float]] = field(default_factory=list)
    elation_rt_diags: List[Tuple[float, int, str, str]] = field(default_factory=list)
    enemy_shield_avs: Tuple[float, ...] = ()
    player_shield_avs: Tuple[float, ...] = ()
    neutral_turn_avs: Tuple[float, ...] = ()
    shake_aoe_avs: Tuple[float, ...] = ()
    neutral_enemy_hp_hits: List[Tuple[float, int]] = field(default_factory=list)
    enemy_death_order: List[Tuple[float, int]] = field(default_factory=list)
    schema_version: int = 2
    maze_buff_ids: Tuple[int, ...] = ()
    auto_extra_maze_buff_ids: Tuple[int, ...] = ()
    technique_users_from_log: Tuple[str, ...] = ()
    v2_avatar_names: Dict[int, str] = field(default_factory=dict)
    v2_team_snapshots: Tuple[Mapping[str, Any], ...] = ()
    v2_pre_battle_team: Tuple[Mapping[str, Any], ...] = ()
    v2_relic_sets_by_uid: Dict[int, List[Tuple[int, int]]] = field(default_factory=dict)
    v2_modifier_resists: Tuple[Tuple[float, str, str], ...] = ()
    v2_has_modifier_stream: bool = False
    v2_modifier_events: Tuple[Tuple[float, str, str, str, int, bool, Tuple[str, ...]], ...] = ()
    v2_modifier_timeline: Tuple[Tuple[int, float, str, str, str, str, int, Tuple[str, ...]], ...] = ()
    v2_rng_choices: Tuple[Mapping[str, Any], ...] = ()
    v2_pre_tech_initial_energies: Dict[int, float] = field(default_factory=dict)
    v2_aha_damages: Dict[float, List[Tuple[str, float]]] = field(default_factory=dict)
    v2_has_explicit_technique_users: bool = False
    v2_entry_element: Optional[str] = None
    v2_entry_toughness: Optional[float] = None
    v2_entry_actor_uid: Optional[int] = None
    battle_event_actions: Tuple[Tuple[float, int, int, Optional[str]], ...] = ()
    v2_enemy_friend_targets: Tuple[Tuple[float, str, int, str], ...] = ()


@dataclass
class TurnDiffEntry:
    """单动伤害对比条目。"""

    av: float
    gt_total: float
    sim_total: float
    err: float
    attackers: List[str]
    breakdown: Dict[str, Tuple[float, float]]


@dataclass
class ReconcileReport:
    """通用对账运行结果。"""

    meta: LogMetadata
    stage_mode: str
    plugin_mode: str
    turn_matched: int
    turn_total: int
    ult_matched: int
    ult_total: int
    sp_granted: int
    memoria_granted: float
    presence_grants: int
    forced_or_failed: int
    golden_total_damage: float
    sim_total_damage: float
    total_err: float
    max_turn_err: float
    turn_diffs: List[TurnDiffEntry]
    dot_diffs: List[TurnDiffEntry] = field(default_factory=list)
    inferred_memosprite_hits: List[InferredMemospriteHit] = field(default_factory=list)
    unresolved_ambiguous_slots: int = 0
    non_crits: Set[Tuple[int, int]] = field(default_factory=set)
    enemy_hit_mismatches: List[EnemyHitMismatch] = field(default_factory=list)
    ult_energy_granted: float = 0.0
    non_crit_details: List[str] = field(default_factory=list)
    forced_spirit_details: List[str] = field(default_factory=list)


def _extract_tag(log_path: str) -> str:
    base = os.path.basename(log_path)
    m = re.search(r"battle_(\d{8}_\d{6})", base)
    if m:
        return m.group(1)
    return os.path.splitext(base)[0]


def load_optional_char_db(path: str = DEFAULT_CHAR_DB_PATH) -> CharacterDB:
    """加载可选本地角色数据库；若文件不存在则返回空库以便纯日志模式正常运行。"""
    db = CharacterDB()
    if path and os.path.exists(path):
        db.load(path)
    return db


def _resolve_uid_name(
    uid: int,
    db: Optional[CharacterDB],
    avatar_names: Optional[Mapping[int, str]] = None,
) -> str:
    if avatar_names and uid in avatar_names:
        nm = str(avatar_names[uid] or "").strip()
        if nm:
            return nm
    if db is not None:
        rp = db.get(uid)
        if rp is not None:
            return rp.name
    return f"UID_{uid}"
