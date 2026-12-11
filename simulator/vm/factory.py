# coding: utf-8
"""官方 ConfigAbility VM 队伍与实体构建工厂。

纯数据驱动：直接从 `CharacterDB` 角色档案动态推导 `(avatar_id, eidolon, light_cone, relic_sets)`
并挂载官方 VM 适配器 (`ConfigAbilityKitAdapter` / `LightCone` / `Relic`)，零配队/角色名硬编码。
"""
from __future__ import annotations

import os
from typing import Any, Dict, List, Mapping, Optional, Sequence, Tuple, Union

from simulator.db.character_db import CharacterDB
from simulator.db.tables import get_avatar_base_stats
from simulator.entity import Entity
from simulator.vm.loader import GameDataLoader
from simulator.vm.runtime import (
    ConfigAbilityKitAdapter,
    ConfigAbilityLightConeAdapter,
    ConfigAbilityRelicAdapter,
)

ROOT_DIR = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
DEFAULT_CHAR_DB_PATH = os.path.join(ROOT_DIR, "data", "character_db_export.json")


def resolve_vm_uid(
    uid_or_name: Union[int, str],
    *,
    db: Optional[CharacterDB] = None,
) -> int:
    """将角色 UID 或名称解析为标准 avatar_id（支持 CharacterDB 内任意角色及变体档案）。"""
    if isinstance(uid_or_name, int):
        return uid_or_name
    text = str(uid_or_name).strip()
    if text.isdigit():
        return int(text)
    if text.startswith("UID_") and text[4:].isdigit():
        return int(text[4:])
    char_db = db if db is not None else CharacterDB().load(DEFAULT_CHAR_DB_PATH)
    rp = char_db.get_by_name(text)
    if rp is None and "_" in text:
        rp = char_db.get_by_name(text.split("_", 1)[0])
    if rp is not None:
        return int(rp.avatar_id)
    raise KeyError(f"未知 VM 角色标识: {uid_or_name!r}")


def extract_relic_set_pairs(raw_relic_sets: Any) -> List[Tuple[int, int]]:
    """从 V2 日志的 relic_sets 列表提取有序去重的 (set_id, pieces) 对。"""
    if not isinstance(raw_relic_sets, (list, tuple)):
        return []
    pairs: List[Tuple[int, int]] = []
    seen: set[Tuple[int, int]] = set()
    for item in raw_relic_sets:
        if not isinstance(item, Mapping):
            continue
        set_id = int(item.get("set_id") or 0)
        count = int(item.get("count") or 0)
        effects = item.get("effects")
        eff_added = False
        if isinstance(effects, (list, tuple)):
            for eff in effects:
                if not isinstance(eff, Mapping):
                    continue
                eff_sid = int(eff.get("set_id") or set_id or 0)
                req = int(eff.get("require_num") or 0)
                if eff_sid > 0 and req in (2, 4):
                    pair = (eff_sid, req)
                    if pair not in seen:
                        seen.add(pair)
                        pairs.append(pair)
                    eff_added = True
        if not eff_added and set_id > 0 and count >= 2:
            req = 4 if count >= 4 else 2
            pair = (set_id, req)
            if pair not in seen:
                seen.add(pair)
                pairs.append(pair)
    return pairs


def has_complete_pre_battle_panel(panel: Optional[Mapping[str, Any]]) -> bool:
    """判断 V2 战前快照是否包含可直接用于初始化实体的完整纯净面板。"""
    if not isinstance(panel, Mapping):
        return False
    ps = panel.get("panel_stats")
    if isinstance(ps, Mapping):
        for key in ("MaxHP", "Attack", "Speed"):
            val = ps.get(key)
            if val is not None and float(val) > 0.0:
                return True
    return all(
        panel.get(k) is not None and float(panel[k]) > 0.0
        for k in ("max_hp", "attack", "defence", "speed")
    )


def apply_pre_battle_panel(ent: Entity, panel: Mapping[str, Any]) -> None:
    """将 V2 战前纯净快照 (pre_battle_team / panel_stats) 写入实体静态基础字段。"""
    ps = panel.get("panel_stats") if isinstance(panel.get("panel_stats"), Mapping) else {}
    has_ps = bool(ps)

    def _pick(ps_key: str, top_key: Optional[str], default: Optional[float] = None) -> Optional[float]:
        if has_ps and ps_key in ps and ps[ps_key] is not None:
            return float(ps[ps_key])
        if top_key and panel.get(top_key) is not None:
            return float(panel[top_key])
        return default

    if int(panel.get("level") or 0) > 0:
        ent.level = int(panel["level"])
    if panel.get("rank") is not None:
        ent.eidolon = int(panel["rank"])

    if has_ps:
        if ps.get("BaseHP") is not None and float(ps["BaseHP"]) > 0.0:
            ent.base_white_hp = float(ps["BaseHP"])
        if ps.get("BaseAttack") is not None and float(ps["BaseAttack"]) > 0.0:
            ent.base_white_atk = float(ps["BaseAttack"])
        if ps.get("BaseDefence") is not None and float(ps["BaseDefence"]) >= 0.0:
            ent.base_white_def = float(ps["BaseDefence"])
        if ps.get("BaseSpeed") is not None and float(ps["BaseSpeed"]) > 0.0:
            ent.base_white_speed = float(ps["BaseSpeed"])
        if ps.get("AggroBase") is not None and float(ps["AggroBase"]) > 0.0:
            ent.base_aggro = float(ps["AggroBase"])

    max_hp = _pick("MaxHP", "max_hp")
    if max_hp is not None and max_hp > 0.0:
        ent.base_max_hp = max_hp
    cur_hp = _pick("CurrentHP", None)
    if cur_hp is not None and cur_hp > 0.0:
        ent.current_hp = cur_hp
    elif max_hp is not None and max_hp > 0.0:
        ent.current_hp = max_hp

    atk = _pick("Attack", "attack")
    if atk is not None and atk > 0.0:
        ent.base_atk = atk
    defn = _pick("Defence", "defence")
    if defn is not None and defn >= 0.0:
        ent.base_def = defn
    spd = _pick("Speed", "speed")
    if spd is not None and spd > 0.0:
        ent.base_speed = spd

    cr = _pick("CriticalChance", "crit_rate")
    if cr is not None:
        ent.base_crit_rate = cr
    cd = _pick("CriticalDamage", "crit_dmg")
    if cd is not None:
        ent.base_crit_dmg = cd

    be_raw = _pick("BreakDamageAddedRatioBase", None)
    be_disp = _pick("BreakDamageAddedRatio", "break_effect", 0.0 if has_ps else None)
    if be_raw is not None and (be_disp is None or abs(be_raw - be_disp) < 1e-3):
        be = be_raw
    else:
        be = be_disp
    if be is not None:
        ent.base_break_effect = be
    ehr = _pick("StatusProbability", "effect_hit_rate", 0.0 if has_ps else None)
    if ehr is not None:
        ent.base_effect_hit_rate = ehr
    eres = _pick("StatusResistance", "effect_res", 0.0 if has_ps else None)
    if eres is not None:
        ent.base_effect_res = eres
    err_val = _pick("SPRatio", "energy_regen_rate", 1.0 if has_ps else None)
    if err_val is not None and err_val > 0.0:
        ent.base_err = err_val
    heal = _pick("HealRatio", "outgoing_healing", 0.0 if has_ps else None)
    if heal is not None:
        ent.base_outgoing_healing = heal
    elation = _pick("ElationDamageAddedRatio", "elation", 0.0 if has_ps else None)
    if elation is not None:
        ent.base_elation = elation

    if has_ps:
        ent.base_dmg_boost = float(ps.get("AllDamageTypeAddedRatio", 0.0) or 0.0)
        raw_elem = str(getattr(ent, "element", "") or "").strip().capitalize()
        elem_key = {"Lightning": "Thunder"}.get(raw_elem, raw_elem)
        if elem_key:
            ent.base_elem_dmg_boost = float(ps.get(f"{elem_key}AddedRatio", 0.0) or 0.0)

    if float(getattr(ent, "max_energy", 0.0) or 0.0) <= 0.0 and has_ps:
        raw_max_sp = ps.get("MaxSP") if ps.get("MaxSP") is not None else ps.get("MaxSpecialSP")
        if raw_max_sp is not None and float(raw_max_sp) > 0.0:
            ent.max_energy = float(raw_max_sp)


def _infer_loadout_from_profile(rp: object) -> Tuple[int, int, Optional[int], int, List[Tuple[int, int]]]:
    """从 CharacterDB 档案动态推导 (avatar_id, eidolon, lc_id, lc_s, relic_sets)。"""
    aid = int(getattr(rp, "avatar_id"))
    eid = int(getattr(rp, "eidolon", 0))
    lc = getattr(rp, "light_cone", None)
    lc_id = int(lc.item_id) if lc is not None and getattr(lc, "item_id", 0) else None
    lc_s = int(getattr(lc, "superimposition", 1)) if lc is not None else 1
    counts: Dict[int, int] = {}
    for rel in getattr(rp, "relics", []) or []:
        sid = int(getattr(rel, "relic_set_id", 0))
        if sid:
            counts[sid] = counts.get(sid, 0) + 1
    relic_sets: List[Tuple[int, int]] = []
    for sid, cnt in sorted(counts.items()):
        if cnt >= 4:
            relic_sets.append((sid, 4))
        elif cnt >= 2:
            relic_sets.append((sid, 2))
    return aid, eid, lc_id, lc_s, relic_sets


def build_vm_entity(
    uid_or_name: Union[int, str],
    *,
    db: Optional[CharacterDB] = None,
    loader: Optional[GameDataLoader] = None,
    loadout: Optional[Tuple[int, int, Optional[int], int, List[Tuple[int, int]]]] = None,
    db_path: str = DEFAULT_CHAR_DB_PATH,
    enhanced: bool = False,
    pre_battle_panel: Optional[Mapping[str, Any]] = None,
    display_name: Optional[str] = None,
    skill_levels: Optional[Mapping[str, int]] = None,
    disabled_traces: Optional[Sequence[str]] = None,
) -> Entity:
    """构建单个挂载官方 VM 适配器 (`Kit`/`LightCone`/`Relic`) 的战斗实体。"""
    if db is not None:
        char_db = db
    elif db_path and os.path.exists(db_path):
        char_db = CharacterDB().load(db_path)
    else:
        char_db = CharacterDB()
    vm_loader = loader if loader is not None else GameDataLoader()
    uid = resolve_vm_uid(uid_or_name, db=char_db)

    raw_key = str(uid_or_name).strip() if isinstance(uid_or_name, str) else ""
    if raw_key and not raw_key.isdigit() and not (raw_key.startswith("UID_") and raw_key[4:].isdigit()):
        rp = char_db.get_by_name(raw_key) or char_db.get(uid)
    else:
        rp = char_db.get(uid)

    canonical = char_db.get(uid)
    use_complete_pb = pre_battle_panel is not None and has_complete_pre_battle_panel(pre_battle_panel)

    if rp is None and pre_battle_panel is None:
        raise KeyError(f"CharacterDB 中未找到角色档案: {uid_or_name!r} (uid={uid})")

    if use_complete_pb:
        assert pre_battle_panel is not None
        lv = int(pre_battle_panel.get("level") or 80)
        promo = int(pre_battle_panel.get("promotion") or 6)
        base_info = get_avatar_base_stats(uid, level=lv, promotion=promo) or {}
        pb_name = str(pre_battle_panel.get("name") or "").strip()
        disp = str(display_name or "").strip()
        if disp:
            name = disp
        elif pb_name:
            name = pb_name
        elif canonical is not None:
            name = canonical.name
        elif rp is not None:
            name = rp.name.split("_", 1)[0]
        elif raw_key and not raw_key.isdigit() and not raw_key.startswith("UID_"):
            name = raw_key
        else:
            name = f"UID_{uid}"
        base_hp = float(base_info.get("base_hp") or pre_battle_panel.get("max_hp") or 3000.0)
        ent = Entity(
            name=name,
            base_speed=float(base_info.get("base_spd") or pre_battle_panel.get("speed") or 100.0),
            base_atk=float(base_info.get("base_atk") or pre_battle_panel.get("attack") or 1000.0),
            base_def=float(base_info.get("base_def") or pre_battle_panel.get("defence") or 600.0),
            base_white_hp=base_hp,
            base_white_atk=float(base_info.get("base_atk") or 0.0),
            base_white_def=float(base_info.get("base_def") or 0.0),
            base_white_speed=float(base_info.get("base_spd") or 0.0),
            element=str(base_info.get("element") or ""),
            path=str(base_info.get("path") or ""),
            level=lv,
            max_hp=base_hp,
            current_hp=base_hp,
            max_energy=float(base_info.get("max_energy") or 120.0),
            avatar_id=uid,
            eidolon=int(pre_battle_panel.get("rank") or 0),
            distance_remaining=10000.0,
            policy="EAA",
            is_enemy=False,
            base_aggro=float(base_info.get("base_aggro") or 100.0),
        )
        apply_pre_battle_panel(ent, pre_battle_panel)
        if loadout is not None:
            aid, eid, lc_id, lc_s, relics = loadout
        else:
            if rp is not None:
                aid, eid, lc_id, lc_s, relics = _infer_loadout_from_profile(rp)
            else:
                aid, eid, lc_id, lc_s, relics = (uid, 0, None, 1, [])
            if pre_battle_panel.get("rank") is not None:
                eid = int(pre_battle_panel["rank"])
            if "light_cone_id" in pre_battle_panel and pre_battle_panel.get("light_cone_id") is not None:
                raw_lc = int(pre_battle_panel["light_cone_id"])
                lc_id = raw_lc if raw_lc > 0 else None
            if pre_battle_panel.get("light_cone_rank") is not None:
                lc_s = int(pre_battle_panel["light_cone_rank"])
            if "relic_sets" in pre_battle_panel or "relics" in pre_battle_panel:
                relics = extract_relic_set_pairs(pre_battle_panel.get("relic_sets"))
    elif rp is None:
        assert pre_battle_panel is not None
        lv = int(pre_battle_panel.get("level") or 80)
        promo = int(pre_battle_panel.get("promotion") or 6)
        base_info = get_avatar_base_stats(uid, level=lv, promotion=promo) or {}
        disp = str(display_name or "").strip()
        pb_name = str(pre_battle_panel.get("name") or "").strip()
        if disp:
            name = disp
        elif pb_name:
            name = pb_name
        elif raw_key and not raw_key.isdigit() and not raw_key.startswith("UID_"):
            name = raw_key
        else:
            name = f"UID_{uid}"
        base_hp = float(base_info.get("base_hp") or pre_battle_panel.get("max_hp") or 3000.0)
        ent = Entity(
            name=name,
            base_speed=float(base_info.get("base_spd") or pre_battle_panel.get("speed") or 100.0),
            base_atk=float(base_info.get("base_atk") or pre_battle_panel.get("attack") or 1000.0),
            base_def=float(base_info.get("base_def") or pre_battle_panel.get("defence") or 600.0),
            base_white_hp=base_hp,
            base_white_atk=float(base_info.get("base_atk") or 0.0),
            base_white_def=float(base_info.get("base_def") or 0.0),
            base_white_speed=float(base_info.get("base_spd") or 0.0),
            element=str(base_info.get("element") or ""),
            path=str(base_info.get("path") or ""),
            level=lv,
            max_hp=base_hp,
            current_hp=base_hp,
            max_energy=float(base_info.get("max_energy") or 120.0),
            avatar_id=uid,
            eidolon=int(pre_battle_panel.get("rank") or 0),
            distance_remaining=10000.0,
            policy="EAA",
            is_enemy=False,
            base_aggro=float(base_info.get("base_aggro") or 100.0),
        )
        apply_pre_battle_panel(ent, pre_battle_panel)
        if loadout is not None:
            aid, eid, lc_id, lc_s, relics = loadout
        else:
            raw_lc = pre_battle_panel.get("light_cone_id")
            lc_id = int(raw_lc) if raw_lc is not None and int(raw_lc) > 0 else None
            lc_s = int(pre_battle_panel.get("light_cone_rank") or 1)
            eid = int(pre_battle_panel.get("rank") or 0)
            relics = extract_relic_set_pairs(pre_battle_panel.get("relic_sets"))
            aid = uid
    else:
        assert rp is not None
        disp = str(display_name or "").strip()
        if disp:
            name = disp
        elif canonical is not None:
            name = canonical.name
        else:
            name = rp.name.split("_", 1)[0]
        ent = char_db.to_combat_entity(rp)
        ent.name = name
        ent.base_aggro = float(
            (get_avatar_base_stats(uid, level=int(getattr(ent, "level", 80) or 80)) or {}).get("base_aggro")
            or 100.0
        )
        if pre_battle_panel is not None:
            apply_pre_battle_panel(ent, pre_battle_panel)

        if loadout is not None:
            aid, eid, lc_id, lc_s, relics = loadout
        else:
            aid, eid, lc_id, lc_s, relics = _infer_loadout_from_profile(rp)
            if pre_battle_panel is not None:
                if pre_battle_panel.get("rank") is not None:
                    eid = int(pre_battle_panel["rank"])
                if "light_cone_id" in pre_battle_panel and pre_battle_panel.get("light_cone_id") is not None:
                    raw_lc = int(pre_battle_panel["light_cone_id"])
                    lc_id = raw_lc if raw_lc > 0 else None
                if pre_battle_panel.get("light_cone_rank") is not None:
                    lc_s = int(pre_battle_panel["light_cone_rank"])
                if "relic_sets" in pre_battle_panel or "relics" in pre_battle_panel:
                    relics = extract_relic_set_pairs(pre_battle_panel.get("relic_sets"))

    raw_skill_tree = pre_battle_panel.get("skill_tree") if pre_battle_panel is not None else None
    if isinstance(raw_skill_tree, Mapping) and raw_skill_tree:
        st_levels, st_disabled = vm_loader.parse_skill_tree_overrides(aid, raw_skill_tree, enhanced=enhanced)
        effective_skill_levels: Optional[Mapping[str, int]] = (
            {**st_levels, **(dict(skill_levels) if skill_levels else {})}
            if (st_levels or skill_levels)
            else None
        )
        effective_disabled_traces: Optional[Sequence[str]] = (
            disabled_traces if disabled_traces is not None else (st_disabled or None)
        )
    else:
        effective_skill_levels = skill_levels
        effective_disabled_traces = disabled_traces

    ent.kit = ConfigAbilityKitAdapter(
        name,
        aid,
        eidolon=eid,
        skill_levels=effective_skill_levels,
        loader=vm_loader,
        enhanced=enhanced,
        disabled_traces=effective_disabled_traces,
    )
    if getattr(getattr(ent.kit, "spec", None), "uses_special_sp", False):
        ent.uses_special_sp = True
    if lc_id is not None:
        ent.light_cone = ConfigAbilityLightConeAdapter(name, lc_id, superimposition=lc_s)
    ent.relic_handlers = [ConfigAbilityRelicAdapter(name, sid, pieces=pc) for sid, pc in relics]
    return ent


def build_vm_team(
    uids_or_names: Sequence[Union[int, str]],
    *,
    db: Optional[CharacterDB] = None,
    loader: Optional[GameDataLoader] = None,
    loadouts: Optional[Mapping[int, Tuple[int, int, Optional[int], int, List[Tuple[int, int]]]]] = None,
    db_path: str = DEFAULT_CHAR_DB_PATH,
    enhanced_avatars: Optional[Sequence[int] | set[int]] = None,
    pre_battle_panels: Optional[Mapping[int, Mapping[str, Any]]] = None,
    display_names: Optional[Mapping[int, str]] = None,
    skill_levels_by_uid: Optional[Mapping[int, Mapping[str, int]]] = None,
    disabled_traces_by_uid: Optional[Mapping[int, Sequence[str]]] = None,
) -> List[Entity]:
    """按传入顺序构建整支 VM 队伍，严格保留站位顺序。"""
    if db is not None:
        char_db = db
    elif db_path and os.path.exists(db_path):
        char_db = CharacterDB().load(db_path)
    else:
        char_db = CharacterDB()
    vm_loader = loader if loader is not None else GameDataLoader()
    enh_set = {int(u) for u in enhanced_avatars} if enhanced_avatars else set()
    team: List[Entity] = []
    for item in uids_or_names:
        uid = resolve_vm_uid(item, db=char_db)
        ov = loadouts.get(uid) if loadouts is not None else None
        pb = pre_battle_panels.get(uid) if pre_battle_panels is not None else None
        dname = display_names.get(uid) if display_names is not None else None
        sk_lv = skill_levels_by_uid.get(uid) if skill_levels_by_uid is not None else None
        dis_tr = disabled_traces_by_uid.get(uid) if disabled_traces_by_uid is not None else None
        team.append(
            build_vm_entity(
                item,
                db=char_db,
                loader=vm_loader,
                loadout=ov,
                db_path=db_path,
                enhanced=(uid in enh_set),
                pre_battle_panel=pb,
                display_name=dname,
                skill_levels=sk_lv,
                disabled_traces=dis_tr,
            )
        )
    return team
