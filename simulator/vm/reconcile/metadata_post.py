# coding: utf-8
"""从战斗日志提取元数据的无状态后处理纯函数与数据结构。"""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any, Dict, List, Mapping, Optional, Sequence, Set, Tuple

from simulator.db.character_db import CharacterDB
from simulator.vm.reconcile.models import (
    AhaTurnRecord,
    _get_avatar_damage_types,
    _get_avatar_skill_effects,
    _get_avatar_skill_stance_pairs,
    _get_avatar_skill_stances,
    _get_avatar_skill_target_info,
    _get_servant_skill_effects,
    _resolve_uid_name,
)
from simulator.vm.stage_data_loader import StageDataLoader


@dataclass
class PlayerAttackRecord:
    """流式阶段采集的单次玩家/忆灵技能命中明细。"""

    atk_key: Tuple[float, str]
    is_servant: bool
    skill_id: int
    skill_type: str
    primary_dmg_hits: int
    hit_euids: List[int]
    dmg_confirmed_euids: List[int]
    hit_dmgs: Dict[int, float]
    sp_euids: List[int]
    hit_dmgs_min: Dict[int, float] = field(default_factory=dict)
    v2_selected_euid: Optional[int] = None


def base_enemy_name(uid: int, enemy_uid_map: Mapping[int, str]) -> str:
    """从 UID 映射表中去掉 `_2`/`_3` 同名编号后缀，返回怪物基础名称。"""
    nm = enemy_uid_map.get(uid, "")
    if "_" in nm and nm.rsplit("_", 1)[1].isdigit():
        return nm.rsplit("_", 1)[0]
    return nm


def _servant_primary_euid(hit_euids: Sequence[int]) -> Optional[int]:
    """单体忆灵技主目标：仅在官方技能表为 SingleAttack 且全段命中同一个敌方时提取。"""
    ordered: List[int] = []
    for u in hit_euids:
        if u not in ordered:
            ordered.append(u)
    if len(ordered) == 1:
        return ordered[0]
    return None


def build_enemy_uid_map(
    stage_id: int,
    initial_enemy_uids: Sequence[int],
    spawn_events_raw: Sequence[Tuple[int, str]],
    *,
    init_enemy_max_hp: Optional[Mapping[int, float]] = None,
    init_enemy_first_hp: Optional[Mapping[int, float]] = None,
) -> Tuple[Dict[int, str], Optional[Any], List[int]]:
    """基于官方 StageDataLoader 通用映射任意关卡的初始敌方与召唤物 UID（零关卡硬编码）。"""
    spawn_euids = {u for u, _ in spawn_events_raw}
    filtered_init_uids = [u for u in initial_enemy_uids if u not in spawn_euids]

    enemy_uid_map: Dict[int, str] = {}
    summon_monster_names: Set[str] = set()
    wave0_names: List[str] = []
    stage_spec = None
    if stage_id > 0:
        try:
            stage_spec = StageDataLoader().load_stage(stage_id)
            if stage_spec.waves:
                wave0_names = [m.name for m in stage_spec.waves[0].monsters]
            summon_monster_names = {m.name for m in stage_spec.summon_monsters.values()}
        except Exception:
            pass

    is_infinite_stage = bool(stage_spec is not None and stage_spec.stage_infinite_group_id is not None)
    if is_infinite_stage and stage_spec is not None and stage_spec.waves and filtered_init_uids:
        w0_monsters = stage_spec.waves[0].monsters
        sorted_init = sorted(filtered_init_uids)
        max_field = stage_spec.waves[0].max_teammate_count or 5
        if w0_monsters and w0_monsters[0].monster_id == 8003060:
            if len(sorted_init) > max_field:
                enemy_uid_map.setdefault(sorted_init[0], w0_monsters[0].name)
                formation_init_uids = sorted_init[1:]
            else:
                enemy_uid_map.setdefault(sorted_init[0] - 2, w0_monsters[0].name)
                formation_init_uids = sorted_init
        else:
            formation_init_uids = sorted_init
        w0_formation = [m for m in w0_monsters if m.monster_id != 8003060][:max_field]
        inf_seen_cnt: Dict[str, int] = {}
        if len(formation_init_uids) < len(w0_formation) and (init_enemy_max_hp or init_enemy_first_hp):
            # 进战秘技在首条日志前击杀部分首波敌怪时，按实测 MaxHP / CurrentHP 匹配残存敌怪并保留完整初始计数
            slot_names: List[str] = []
            for m in w0_formation:
                inf_seen_cnt[m.name] = inf_seen_cnt.get(m.name, 0) + 1
                cnt = inf_seen_cnt[m.name]
                slot_names.append(m.name if cnt == 1 else f"{m.name}_{cnt}")
            used_slots: Set[int] = set()
            for euid in formation_init_uids:
                obs_mhp = float(init_enemy_max_hp.get(euid, 0.0)) if init_enemy_max_hp else 0.0
                obs_hp = float(init_enemy_first_hp.get(euid, 0.0)) if init_enemy_first_hp else 0.0
                picked_idx: Optional[int] = None
                if obs_mhp > 0.0:
                    for idx, m in enumerate(w0_formation):
                        if idx in used_slots or m.raw_hp <= 0.0:
                            continue
                        if abs(obs_mhp - m.raw_hp) / m.raw_hp < 0.02 or abs(obs_mhp - 5.0 * m.raw_hp) / (5.0 * m.raw_hp) < 0.02:
                            picked_idx = idx
                            break
                if picked_idx is None and obs_hp > 0.0:
                    for idx, m in enumerate(w0_formation):
                        if idx in used_slots or m.raw_hp <= 0.0:
                            continue
                        if 5.0 * m.raw_hp >= obs_hp - 1.0:
                            picked_idx = idx
                            break
                if picked_idx is None:
                    picked_idx = next((idx for idx in range(len(w0_formation)) if idx not in used_slots), None)
                if picked_idx is not None:
                    used_slots.add(picked_idx)
                    enemy_uid_map.setdefault(euid, slot_names[picked_idx])
        else:
            init_names = [m.name for m in w0_formation][: len(formation_init_uids)]
            for euid, nm in zip(formation_init_uids, init_names):
                inf_seen_cnt[nm] = inf_seen_cnt.get(nm, 0) + 1
                cnt = inf_seen_cnt[nm]
                enemy_uid_map.setdefault(euid, nm if cnt == 1 else f"{nm}_{cnt}")
        later_wave_monster_names = {m.name for w in stage_spec.waves[1:] for m in w.monsters}
        only_summon_names = summon_monster_names - later_wave_monster_names
        summon_seq_by_name: Dict[str, int] = {}
        for euid, ename in spawn_events_raw:
            if ename in only_summon_names:
                summon_seq_by_name[ename] = summon_seq_by_name.get(ename, 0) + 1
                enemy_uid_map[euid] = f"{ename}_{summon_seq_by_name[ename]}"
            else:
                inf_seen_cnt[ename] = inf_seen_cnt.get(ename, 0) + 1
                cnt = inf_seen_cnt[ename]
                enemy_uid_map[euid] = ename if cnt == 1 else f"{ename}_{cnt}"
    else:
        spawn_seq_by_name: Dict[str, int] = {}
        if wave0_names and filtered_init_uids:
            sorted_init = sorted(filtered_init_uids)
            name_totals: Dict[str, int] = {}
            for nm in wave0_names:
                name_totals[nm] = name_totals.get(nm, 0) + 1
            seen_init_name_cnt: Dict[str, int] = {}
            for euid, nm in zip(sorted_init, wave0_names):
                if name_totals[nm] > 1:
                    seen_init_name_cnt[nm] = seen_init_name_cnt.get(nm, 0) + 1
                    enemy_uid_map.setdefault(euid, f"{nm}_{seen_init_name_cnt[nm]}")
                else:
                    enemy_uid_map.setdefault(euid, nm)
            if len(sorted_init) > len(wave0_names) and stage_spec is not None and stage_spec.waves:
                w0_summon_names: List[str] = []
                w0_smap = stage_spec.waves[0].summon_monsters
                for m in stage_spec.waves[0].monsters:
                    for sid in getattr(m, "summon_ids", ()):
                        sm = w0_smap.get(sid) or stage_spec.summon_monsters.get(sid)
                        if sm is not None:
                            w0_summon_names.append(sm.name)
                for euid, nm in zip(sorted_init[len(wave0_names) :], w0_summon_names):
                    spawn_seq_by_name[nm] = spawn_seq_by_name.get(nm, 0) + 1
                    enemy_uid_map.setdefault(euid, f"{nm}_{spawn_seq_by_name[nm]}")

        raw_name_totals: Dict[str, int] = {}
        for _, ename in spawn_events_raw:
            raw_name_totals[ename] = raw_name_totals.get(ename, 0) + 1
        for euid, ename in spawn_events_raw:
            if ename in summon_monster_names or raw_name_totals[ename] > 1:
                spawn_seq_by_name[ename] = spawn_seq_by_name.get(ename, 0) + 1
                enemy_uid_map[euid] = f"{ename}_{spawn_seq_by_name[ename]}"
            else:
                enemy_uid_map[euid] = ename

    return enemy_uid_map, stage_spec, filtered_init_uids


def reconstruct_shielded_aha_damages(
    aha_turns: Sequence[AhaTurnRecord],
    enemy_uid_map: Mapping[int, str],
) -> None:
    """对阿哈回合被特殊护盾全额吸收（delta_hp <= 1.0）的命中段按同回合比例或历史观测值插值修复。"""
    pairwise_ratios: Dict[Tuple[str, str], List[float]] = {}
    for a in aha_turns:
        by_base: Dict[str, List[float]] = {}
        for u, d in a.enemy_damages:
            if d > 1.0:
                bn = base_enemy_name(u, enemy_uid_map)
                if bn:
                    by_base.setdefault(bn, []).append(d)
        base_med = {bn: sorted(ds)[len(ds) // 2] for bn, ds in by_base.items()}
        for b_t, d_t in base_med.items():
            for b_r, d_r in base_med.items():
                if b_t != b_r and d_r > 1.0:
                    pairwise_ratios.setdefault((b_t, b_r), []).append(d_t / d_r)
    med_ratio = {k: sorted(vs)[len(vs) // 2] for k, vs in pairwise_ratios.items()}

    global_unshielded_by_base: Dict[str, List[float]] = {}
    all_unshielded_hits: List[float] = []
    for a in aha_turns:
        for u, d in a.enemy_damages:
            if d > 1.0:
                bn = base_enemy_name(u, enemy_uid_map)
                if bn:
                    global_unshielded_by_base.setdefault(bn, []).append(d)
                all_unshielded_hits.append(d)
    global_med_by_base = {bn: sorted(ds)[len(ds) // 2] for bn, ds in global_unshielded_by_base.items()}
    global_any_med = sorted(all_unshielded_hits)[len(all_unshielded_hits) // 2] if all_unshielded_hits else 0.0

    last_unshielded_by_base: Dict[str, float] = {}
    for a in aha_turns:
        pos_items = [(u, d) for u, d in a.enemy_damages if d > 1.0]
        new_dmgs: List[Tuple[int, float]] = []
        for u, d in a.enemy_damages:
            if d <= 1.0:
                a.shielded_enemy_uids.add(u)
            if d > 1.0:
                new_dmgs.append((u, d))
                bn = base_enemy_name(u, enemy_uid_map)
                if bn:
                    last_unshielded_by_base[bn] = d
            elif pos_items:
                bn = base_enemy_name(u, enemy_uid_map)
                est_list: List[float] = []
                for u_ref, d_ref in pos_items:
                    b_ref = base_enemy_name(u_ref, enemy_uid_map)
                    r = med_ratio.get((bn, b_ref))
                    if r is not None:
                        est_list.append(d_ref * r)
                if est_list:
                    est = sorted(est_list)[len(est_list) // 2]
                else:
                    est = max(dr for _, dr in pos_items)
                new_dmgs.append((u, est))
                if bn:
                    last_unshielded_by_base[bn] = est
            else:
                bn = base_enemy_name(u, enemy_uid_map)
                est = last_unshielded_by_base.get(bn, 0.0)
                if est <= 1.0:
                    g_est = global_med_by_base.get(bn, global_any_med)
                    est = g_est if g_est > 1.0 else 0.0
                new_dmgs.append((u, est))
        a.enemy_damages = new_dmgs


def resolve_player_and_servant_targets(
    pending_records: Sequence[PlayerAttackRecord],
    enemy_uid_map: Mapping[int, str],
    stage_spec: Optional[Any],
) -> Tuple[Dict[Tuple[float, str], List[str]], Dict[Tuple[float, str], List[Optional[str]]]]:
    """根据技能受击记录与官方技能表解析玩家与忆灵的主目标序列。"""
    servant_skill_effects = _get_servant_skill_effects()
    avatar_skill_effects = _get_avatar_skill_effects()

    non_formation_euids: Set[int] = set()
    if stage_spec is not None and stage_spec.waves:
        nf_names = {m.name for w in stage_spec.waves for m in w.monsters if m.monster_id == 8003060}
        if nf_names:
            non_formation_euids = {u for u, nm in enemy_uid_map.items() if nm in nf_names}

    player_enemy_targets_raw: Dict[Tuple[float, str], List[int]] = {}
    servant_targets_raw: Dict[Tuple[float, str], List[Optional[int]]] = {}
    for rec in pending_records:
        p_atk = rec.atk_key
        p_hit_euids = [u for u in rec.hit_euids if u not in non_formation_euids] if non_formation_euids else rec.hit_euids
        p_dmg_confirmed = (
            [u for u in rec.dmg_confirmed_euids if u not in non_formation_euids]
            if non_formation_euids
            else rec.dmg_confirmed_euids
        )
        p_hit_dmgs = (
            {u: d for u, d in rec.hit_dmgs.items() if u not in non_formation_euids}
            if non_formation_euids
            else rec.hit_dmgs
        )
        p_hit_dmgs_min = (
            {u: d for u, d in rec.hit_dmgs_min.items() if u not in non_formation_euids}
            if non_formation_euids
            else rec.hit_dmgs_min
        )
        p_sp_euids = [u for u in rec.sp_euids if u not in non_formation_euids] if non_formation_euids else rec.sp_euids

        v2_sel = (
            rec.v2_selected_euid
            if (rec.v2_selected_euid is not None and rec.v2_selected_euid not in non_formation_euids)
            else None
        )
        if rec.is_servant:
            sk_eff = servant_skill_effects.get(rec.skill_id, "")
            if v2_sel is not None:
                servant_targets_raw.setdefault(p_atk, []).append(v2_sel)
            elif sk_eff == "SingleAttack":
                servant_targets_raw.setdefault(p_atk, []).append(
                    _servant_primary_euid(p_dmg_confirmed if p_dmg_confirmed else p_hit_euids)
                )
            elif sk_eff in ("AoEAttack", "Blast", "Bounce"):
                inferred_primary: Optional[int] = None
                if sk_eff in ("AoEAttack", "Blast"):
                    if len(p_sp_euids) == 1:
                        inferred_primary = p_sp_euids[0]
                    elif len(p_hit_dmgs) >= 2:
                        sorted_dmgs = sorted(p_hit_dmgs.items(), key=lambda kv: kv[1], reverse=True)
                        if sorted_dmgs[1][1] > 0.0 and sorted_dmgs[0][1] > sorted_dmgs[1][1] * 1.4:
                            inferred_primary = sorted_dmgs[0][0]
                        elif len(p_hit_dmgs_min) >= 2:
                            sorted_min = sorted(p_hit_dmgs_min.items(), key=lambda kv: kv[1], reverse=True)
                            if sorted_min[1][1] > 0.0 and sorted_min[0][1] > sorted_min[1][1] * 1.4:
                                inferred_primary = sorted_min[0][0]
                servant_targets_raw.setdefault(p_atk, []).append(inferred_primary)
            elif not sk_eff:
                servant_euid = _servant_primary_euid(p_dmg_confirmed if p_dmg_confirmed else p_hit_euids)
                if servant_euid is not None:
                    servant_targets_raw.setdefault(p_atk, []).append(servant_euid)
        elif p_dmg_confirmed or p_hit_euids or v2_sel is not None:
            av_eff = avatar_skill_effects.get(rec.skill_id, "")
            if rec.skill_type not in ("Ultra", "ElationDamage"):
                if v2_sel is not None:
                    if av_eff in ("SingleAttack", "Blast", "") or (
                        av_eff == "Bounce" and _get_avatar_skill_target_info(rec.skill_id)[0] == "EnemySelect"
                    ):
                        player_enemy_targets_raw.setdefault(p_atk, []).append(v2_sel)
                elif av_eff in ("SingleAttack", "") and (
                    (rec.primary_dmg_hits >= 1 and (av_eff == "SingleAttack" or rec.primary_dmg_hits == 1))
                    or (
                        (p_atk[1].startswith("UID_") or p_atk[1].startswith("BattleEvent_"))
                        and rec.primary_dmg_hits == 0
                        and len(set(p_hit_euids)) == 1
                    )
                ):
                    pri_euid = p_dmg_confirmed[0] if p_dmg_confirmed else p_hit_euids[0]
                    player_enemy_targets_raw.setdefault(p_atk, []).append(pri_euid)
                elif av_eff == "Blast":
                    inferred_pri: Optional[int] = None
                    if len(p_sp_euids) == 1:
                        inferred_pri = p_sp_euids[0]
                    elif len(p_dmg_confirmed) == 1:
                        inferred_pri = p_dmg_confirmed[0]
                    elif len(p_hit_dmgs) >= 2:
                        sorted_dmgs = sorted(p_hit_dmgs.items(), key=lambda kv: kv[1], reverse=True)
                        if sorted_dmgs[1][1] > 0.0 and sorted_dmgs[0][1] > sorted_dmgs[1][1] * 1.4:
                            inferred_pri = sorted_dmgs[0][0]
                        elif len(p_hit_dmgs_min) >= 2:
                            sorted_min = sorted(p_hit_dmgs_min.items(), key=lambda kv: kv[1], reverse=True)
                            if sorted_min[1][1] > 0.0 and sorted_min[0][1] > sorted_min[1][1] * 1.4:
                                inferred_pri = sorted_min[0][0]
                    elif len(set(p_hit_euids)) == 1:
                        inferred_pri = p_hit_euids[0]
                    if inferred_pri is not None:
                        player_enemy_targets_raw.setdefault(p_atk, []).append(inferred_pri)
                elif av_eff == "Bounce" and _get_avatar_skill_target_info(rec.skill_id)[0] == "EnemySelect":
                    pri_euid = p_dmg_confirmed[0] if p_dmg_confirmed else p_hit_euids[0]
                    player_enemy_targets_raw.setdefault(p_atk, []).append(pri_euid)

    player_enemy_targets: Dict[Tuple[float, str], List[str]] = {}
    for k_pt, euids in player_enemy_targets_raw.items():
        names = [enemy_uid_map[u] for u in euids if u in enemy_uid_map]
        if names:
            player_enemy_targets[k_pt] = names

    servant_targets: Dict[Tuple[float, str], List[Optional[str]]] = {}
    for k_pt, euids in servant_targets_raw.items():
        seq: List[Optional[str]] = [(enemy_uid_map.get(u) if u is not None else None) for u in euids]
        while seq and seq[-1] is None:
            seq.pop()
        if any(x is not None for x in seq):
            servant_targets[k_pt] = seq

    return player_enemy_targets, servant_targets


def resolve_team_roster(
    char_db: CharacterDB,
    seen_uids: Sequence[int],
    inferred_slot_uids: Sequence[int],
    aoe_heal_slot_uids: Sequence[int],
    robin_s_init_ad: float,
    team_override: Optional[Sequence[str]],
) -> Tuple[List[int], List[str]]:
    """按站位规则或 team_override 解析参战队伍 UID 与角色名称列表。"""
    if team_override:
        team_names = list(team_override)
        team_uids: List[int] = []
        for n in team_names:
            rp = char_db.get_by_name(n)
            if rp is None and "_" in n:
                rp = char_db.get_by_name(n.split("_", 1)[0])
            team_uids.append(int(rp.avatar_id) if rp is not None else 0)
        return team_uids, team_names

    valid_uids = [u for u in seen_uids if char_db.get(u) is not None]
    eff_slot_uids = list(inferred_slot_uids)
    if len(aoe_heal_slot_uids) >= 2 and not eff_slot_uids:
        eff_slot_uids = list(aoe_heal_slot_uids)
    if eff_slot_uids:
        ordered = [u for u in eff_slot_uids if u in valid_uids]
        ordered.extend(u for u in valid_uids if u not in ordered)
        valid_uids = ordered

    team_uids = valid_uids
    team_names = []
    for u in valid_uids:
        nm = _resolve_uid_name(u, char_db)
        if (
            u == 1512
            and 0.0 < robin_s_init_ad < 44.3
            and char_db.get_by_name("知更鸟•晴歌_爱如此刻永恒") is not None
        ):
            nm = "知更鸟•晴歌_爱如此刻永恒"
        team_names.append(nm)
    return team_uids, team_names


def _has_prebattle_non_stance_damage_maze(ldr: Any, uid: int, *, enhanced: bool = False) -> bool:
    """检查指定角色的 SkillMaze 是否含 ByIsMazeSkillAffectCurrentWave 且无削韧直接造成 DamageByAttackProperty。"""
    av = ldr.get_avatar_config(int(uid), enhanced=enhanced)
    if not av or not av.get("JsonPath"):
        return False
    cfg = ldr._read_json(av["JsonPath"])
    maze_abs: List[str] = []
    for item in cfg.get("SkillAbilityList") or ():
        if isinstance(item, Mapping) and item.get("Skill") in ("SkillMaze", "SkillMazeInLevel"):
            maze_abs.extend(str(a) for a in (item.get("AbilityList") or ()) if a)
    if not maze_abs:
        return False
    ldr.ensure_ability_index()
    has_wave_pred = False
    has_non_stance_dmg = False

    def _walk(node: Any) -> None:
        nonlocal has_wave_pred, has_non_stance_dmg
        if isinstance(node, Mapping):
            nt = node.get("$type")
            if nt in ("RPG.GameCore.ByIsMazeSkillAffectCurrentWave", "RPG.GameCore.ByCompareWaveCount"):
                has_wave_pred = True
            elif nt == "RPG.GameCore.DamageByAttackProperty":
                ap = node.get("AttackProperty") or {}
                sv = ap.get("StanceValue") if isinstance(ap, Mapping) else None
                if (
                    isinstance(ap, Mapping)
                    and str(ap.get("AttackType") or "") == "Maze"
                    and (
                        sv is None
                        or (
                            isinstance(sv, Mapping)
                            and not sv.get("IsDynamic")
                            and float((sv.get("FixedValue") or {}).get("Value", 0.0) or 0.0) == 0.0
                        )
                    )
                ):
                    has_non_stance_dmg = True
            for v in node.values():
                _walk(v)
        elif isinstance(node, list):
            for v in node:
                _walk(v)

    for ab_name in maze_abs:
        ab = ldr.get_ability(ab_name)
        if ab:
            _walk(ab)
    return has_wave_pred and has_non_stance_dmg


def _infer_maze_insert_stance(
    ldr: Any,
    uid: int,
    n_init_enemies: int,
    *,
    enhanced: bool = False,
) -> float:
    """从角色 SkillMaze 触发的 TurnInsertAbility 反查官方 ShowStanceList 与均分削韧配置。"""
    av = ldr.get_avatar_config(int(uid), enhanced=enhanced)
    if not av or not av.get("JsonPath"):
        return 0.0
    cfg = ldr._read_json(av["JsonPath"])
    skill_ab_list = cfg.get("SkillAbilityList") or ()
    maze_abs: List[str] = []
    for item in skill_ab_list:
        if isinstance(item, Mapping) and item.get("Skill") == "SkillMaze":
            maze_abs.extend(str(a) for a in (item.get("AbilityList") or ()) if a)
    if not maze_abs:
        return 0.0
    ldr.ensure_ability_index()
    insert_ab: Optional[str] = None

    def _find_insert(node: Any) -> None:
        nonlocal insert_ab
        if insert_ab is not None:
            return
        if isinstance(node, Mapping):
            if node.get("$type") == "RPG.GameCore.TurnInsertAbility":
                ab_raw = node.get("AbilityName")
                val = ab_raw.get("Value") if isinstance(ab_raw, Mapping) else ab_raw
                if val:
                    insert_ab = str(val)
                    return
            for v in node.values():
                _find_insert(v)
        elif isinstance(node, list):
            for v in node:
                _find_insert(v)

    for ab_name in maze_abs:
        ab = ldr.get_ability(ab_name)
        if ab:
            _find_insert(ab)
        if insert_ab is not None:
            break
    if not insert_ab:
        return 0.0

    sk_key = ""
    ab_group: Tuple[str, ...] = ()
    for item in skill_ab_list:
        if not isinstance(item, Mapping):
            continue
        ab_list = [str(a) for a in (item.get("AbilityList") or ()) if a]
        if insert_ab in ab_list:
            sk_key = str(item.get("Skill") or "")
            ab_group = tuple(ab_list)
            break
    if not sk_key:
        return 0.0

    ldr._ensure_avatar_skills()
    skills_map = ldr._avatar_skills or {}
    base_stance = 0.0
    for sid in av.get("SkillList") or ():
        row = skills_map.get((int(sid), 1))
        if isinstance(row, Mapping) and str(row.get("SkillTriggerKey") or "") == sk_key:
            for sv in row.get("ShowStanceList") or ():
                val = float(sv.get("Value", 0.0) if isinstance(sv, Mapping) else (sv or 0.0))
                if val > 0.0:
                    base_stance = val
                    break
            if base_stance > 0.0:
                break
    if base_stance <= 0.0:
        return 0.0

    equal_split = False
    for sk_entry in cfg.get("SkillList") or ():
        if not isinstance(sk_entry, Mapping):
            continue
        if str(sk_entry.get("Name") or "") == sk_key or str(sk_entry.get("EntryAbility") or "") in ab_group:
            equal_split = bool(sk_entry.get("EqualSplitDamageAndStancePreshow", False))
            break
    if equal_split and n_init_enemies > 1:
        base_stance /= float(n_init_enemies)
    return base_stance


def _infer_team_weakness_implant_stance(
    ldr: Any,
    team_uids: Sequence[int],
    enhanced_avatars: Optional[Set[int]] = None,
) -> float:
    """检查队伍被动中是否含 OnAddModifierSuc(STAT_AttachWeakness) -> DamageStance，返回额外削韧值。"""
    ldr.ensure_ability_index()
    ldr._ensure_avatar_trees()
    trees = getattr(ldr, "_avatar_trees", None) or {}
    total = 0.0
    for uid in team_uids:
        uid_i = int(uid)
        enh = bool(enhanced_avatars and uid_i in enhanced_avatars)
        av = ldr.get_avatar_config(uid_i, enhanced=enh)
        ab_names: List[str] = []
        if isinstance(av, Mapping) and av.get("JsonPath"):
            cfg = ldr._read_json(av["JsonPath"])
            if isinstance(cfg, Mapping):
                for a in cfg.get("AbilityList") or ():
                    if a and "SkillTree" in str(a) and str(a) not in ab_names:
                        ab_names.append(str(a))
                for item in cfg.get("SkillAbilityList") or ():
                    if isinstance(item, Mapping):
                        for a in item.get("AbilityList") or ():
                            if a and "SkillTree" in str(a) and str(a) not in ab_names:
                                ab_names.append(str(a))
        for rows in ldr._get_avatar_tree_map(uid_i, enhanced=enh).values():
            for row in rows:
                an = str(row.get("AbilityName") or "")
                if an and an not in ab_names:
                    ab_names.append(an)
        for ab_name in ab_names:
            ab = ldr.get_ability(ab_name)
            if not isinstance(ab, Mapping):
                continue
            has_add_suc = False
            found_val = 0.0

            def _scan_cbs(node: Any) -> None:
                nonlocal has_add_suc, found_val
                if isinstance(node, Mapping):
                    if node.get("Event") == "OnAddModifierSuc":
                        has_add_suc = True
                    if node.get("$type") == "RPG.GameCore.DamageStance" and found_val <= 0.0:
                        sv = node.get("StanceValue")
                        if isinstance(sv, Mapping) and not sv.get("IsDynamic"):
                            fv = sv.get("FixedValue")
                            val = float(fv.get("Value", 0.0)) if isinstance(fv, Mapping) else float(fv or 0.0)
                            if val > 0.0:
                                found_val = val
                        elif sv is not None:
                            found_val = 60.0
                    for v in node.values():
                        _scan_cbs(v)
                elif isinstance(node, list):
                    for v in node:
                        _scan_cbs(v)

            _scan_cbs(ab)
            if has_add_suc and found_val > 0.0:
                total += found_val
                break
    return total


def _has_prebattle_weakness_implant_maze(ldr: Any, uid: int, *, enhanced: bool = False) -> bool:
    """检查指定角色的 SkillMaze/SkillMazeInLevel 是否在进战时挂弱点（如流萤秘技）。"""
    av = ldr.get_avatar_config(int(uid), enhanced=enhanced)
    if not av or not av.get("JsonPath"):
        return False
    cfg = ldr._read_json(av["JsonPath"])
    maze_abs: List[str] = []
    for item in cfg.get("SkillAbilityList") or ():
        if isinstance(item, Mapping) and item.get("Skill") in ("SkillMaze", "SkillMazeInLevel"):
            maze_abs.extend(str(a) for a in (item.get("AbilityList") or ()) if a)
    if not maze_abs:
        return False
    ldr.ensure_ability_index()
    found = False

    def _walk(node: Any) -> None:
        nonlocal found
        if found:
            return
        if isinstance(node, Mapping):
            if node.get("$type") == "RPG.GameCore.AddModifier":
                mn = node.get("ModifierName")
                mname = str(mn.get("Value") if isinstance(mn, Mapping) else (mn or ""))
                if "WeakType" in mname or "Weakness" in mname:
                    found = True
                    return
            for v in node.values():
                _walk(v)
        elif isinstance(node, list):
            for v in node:
                _walk(v)

    for ab_name in maze_abs:
        ab = ldr.get_ability(ab_name)
        if ab:
            _walk(ab)
    return found


def _get_skill_maze_show_stance(ldr: Any, uid: int, *, enhanced: bool = False) -> float:
    """读取角色官方技能表中 SkillMaze 的 ShowStanceList 首项削韧值。"""
    av = ldr.get_avatar_config(int(uid), enhanced=enhanced)
    if not av:
        return 0.0
    ldr._ensure_avatar_skills()
    skills_map = ldr._avatar_skills or {}
    for sid in av.get("SkillList") or ():
        row = skills_map.get((int(sid), 1))
        if isinstance(row, Mapping) and str(row.get("SkillTriggerKey") or "") == "SkillMaze":
            for sv in row.get("ShowStanceList") or ():
                val = float(sv.get("Value", 0.0) if isinstance(sv, Mapping) else (sv or 0.0))
                if val > 0.0:
                    return val
    return 0.0


def infer_entry_technique_stance(
    stage_spec: Optional[Any],
    enemy_uid_map: Mapping[int, str],
    initial_enemy_uids: Sequence[int],
    first_skill_info: Optional[Tuple[int, int]],
    first_skill_stance_obs: Mapping[int, float],
    init_enemy_first_stance: Mapping[int, Tuple[int, int, float, int]],
    skill_atk_dmgs: Mapping[int, Mapping[int, float]],
    *,
    team_uids: Sequence[int] = (),
    init_enemy_first_hp: Mapping[int, float] = (),
    init_enemy_first_dmg: Mapping[int, float] = (),
    enhanced_avatars: Optional[Set[int]] = None,
    pre_skill_stance_obs: Mapping[int, float] = (),
    pre_skill_stance_step: Mapping[int, float] = (),
    pre_skill_dmg_attacker_uid: Optional[int] = None,
    pre_skill_dmg_type: str = "",
) -> Tuple[Optional[str], float, Optional[int]]:
    """根据开局首轮削韧差值自动反推入战秘技属性、削韧量与入战角色 UID。"""
    entry_element: Optional[str] = None
    entry_toughness: float = 10.0
    entry_actor_uid: Optional[int] = None
    if stage_spec is None or not stage_spec.waves:
        return entry_element, entry_toughness, entry_actor_uid

    w0_by_name: Dict[str, List[Any]] = {}

    def _add_w0_spec(mspec: Any) -> None:
        lst = w0_by_name.setdefault(mspec.name, [])
        if all(existing.monster_id != mspec.monster_id for existing in lst):
            lst.append(mspec)

    for m in stage_spec.waves[0].monsters:
        _add_w0_spec(m)
    for sm in stage_spec.waves[0].summon_monsters.values():
        _add_w0_spec(sm)
    for sm in stage_spec.summon_monsters.values():
        _add_w0_spec(sm)

    av_elems = _get_avatar_damage_types()
    if pre_skill_stance_obs and pre_skill_dmg_attacker_uid:
        from simulator.vm.loader import GameDataLoader

        ldr = GameDataLoader()
        eff_actor_uid = int(pre_skill_dmg_attacker_uid)
        if pre_skill_dmg_type in ("Follow-Up", "Additional", "Break") and team_uids:
            for cand_u in team_uids:
                if _has_prebattle_non_stance_damage_maze(
                    ldr,
                    int(cand_u),
                    enhanced=bool(enhanced_avatars and int(cand_u) in enhanced_avatars),
                ):
                    eff_actor_uid = int(cand_u)
                    break
        elem = av_elems.get(eff_actor_uid)
        if elem:
            eff_enh = bool(enhanced_avatars and eff_actor_uid in enhanced_avatars)
            n_init = max(1, sum(1 for m in stage_spec.waves[0].monsters if m.monster_id != 8003060))
            maze_st = _infer_maze_insert_stance(
                ldr,
                eff_actor_uid,
                n_init,
                enhanced=eff_enh,
            )
            has_maze_weak_implant = _has_prebattle_weakness_implant_maze(
                ldr, eff_actor_uid, enhanced=eff_enh
            )
            maze_show_st = _get_skill_maze_show_stance(ldr, eff_actor_uid, enhanced=eff_enh)
            extra_pre_st = 0.0
            if pre_skill_dmg_type == "Follow-Up" and pre_skill_stance_step:
                extra_pre_st += float(next(iter(pre_skill_stance_step.values())))
            if eff_actor_uid != int(pre_skill_dmg_attacker_uid) and team_uids:
                extra_pre_st += _infer_team_weakness_implant_stance(ldr, team_uids, enhanced_avatars)
            for euid, obs_st in pre_skill_stance_obs.items():
                base_nm = base_enemy_name(euid, enemy_uid_map)
                for m_spec in w0_by_name.get(base_nm, ()):
                    if m_spec.toughness <= 0.0:
                        continue
                    norm_weak = {"Lightning" if w == "Thunder" else w for w in getattr(m_spec, "weaknesses", ())}
                    if elem not in norm_weak and not has_maze_weak_implant:
                        continue
                    missing = float(m_spec.toughness) - float(maze_st) - float(extra_pre_st) - float(obs_st)
                    # 若主韧性条已在入战阶段击破并打入虚韧性（如忘归人 40% RedStance），按官方 SkillMaze ShowStanceList 结合击破效率反推
                    if (
                        has_maze_weak_implant
                        and maze_show_st > 0.0
                        and obs_st < max(30.0, 0.4 * float(m_spec.toughness))
                        and missing < maze_show_st
                    ):
                        exo_bar = max(30.0, 0.4 * float(m_spec.toughness))
                        missing_with_exo = (
                            float(m_spec.toughness) + exo_bar - float(maze_st) - float(extra_pre_st) - float(obs_st)
                        )
                        wbe_mult = 1.5 if extra_pre_st > 0.0 else 1.0
                        cand_st = round(maze_show_st * wbe_mult, 1)
                        if missing_with_exo >= cand_st - 1.0:
                            missing = cand_st
                    if missing >= 5.0:
                        entry_toughness = round(missing, 1)
                        entry_element = elem
                        entry_actor_uid = eff_actor_uid
                        break
                if entry_element is not None:
                    break
        if entry_actor_uid is None:
            entry_actor_uid = eff_actor_uid

    if entry_element is None and first_skill_info is not None and first_skill_stance_obs:
        sk_id, sk_caster_uid = first_skill_info
        sk_stance = _get_avatar_skill_stances().get(sk_id, 0.0)
        if sk_stance > 0.0:
            for euid, new_stance in first_skill_stance_obs.items():
                base_nm = base_enemy_name(euid, enemy_uid_map)
                for m_spec in w0_by_name.get(base_nm, ()):
                    if m_spec.toughness > 0.0:
                        missing = float(m_spec.toughness) - float(sk_stance) - float(new_stance)
                        if missing >= 15.0:
                            entry_toughness = round(missing, 1)
                            entry_element = av_elems.get(sk_caster_uid)
                            break
                if entry_element is not None:
                    break

    if entry_element is None and init_enemy_first_stance:
        stance_pairs = _get_avatar_skill_stance_pairs()
        init_euid_set = set(initial_enemy_uids)
        for euid, (sk_id, sk_uid, new_stance, atk_seq) in init_enemy_first_stance.items():
            if euid not in init_euid_set:
                continue
            pair = stance_pairs.get(sk_id)
            elem = av_elems.get(sk_uid)
            if not pair or not elem:
                continue
            base_nm = base_enemy_name(euid, enemy_uid_map)
            pri_st, sub_st = pair
            dmgs = skill_atk_dmgs.get(atk_seq, {})
            is_primary = True
            if pri_st != sub_st and len(dmgs) >= 2:
                max_d = max(dmgs.values())
                e_d = dmgs.get(euid, 0.0)
                if max_d > 0.0 and e_d < max_d * 0.8:
                    is_primary = False
            sk_stance = pri_st if is_primary else sub_st
            for m_spec in w0_by_name.get(base_nm, ()):
                if m_spec.toughness <= 0.0:
                    continue
                norm_weak = {"Lightning" if w == "Thunder" else w for w in getattr(m_spec, "weaknesses", ())}
                if elem not in norm_weak:
                    continue
                missing = float(m_spec.toughness) - float(sk_stance) - float(new_stance)
                if missing >= 15.0:
                    entry_toughness = round(missing, 1)
                    entry_element = elem
                    break
            if entry_element is not None:
                break

    if entry_element is None and init_enemy_first_hp and team_uids:
        init_euid_set = set(initial_enemy_uids)
        has_prebattle_hp_drop = False
        for euid, first_hp in init_enemy_first_hp.items():
            if init_euid_set and euid not in init_euid_set:
                continue
            base_nm = base_enemy_name(euid, enemy_uid_map)
            total_before_first = float(first_hp) + float(init_enemy_first_dmg.get(euid, 0.0))
            for m_spec in w0_by_name.get(base_nm, ()):
                ref_hp = (
                    float(m_spec.phases[0].max_hp)
                    if getattr(m_spec, "phases", None)
                    else float(getattr(m_spec, "hp", 0.0) or 0.0)
                )
                if ref_hp > 0.0 and total_before_first < ref_hp - 10.0:
                    has_prebattle_hp_drop = True
                    break
            if has_prebattle_hp_drop:
                break
        if has_prebattle_hp_drop:
            from simulator.vm.loader import GameDataLoader

            ldr = GameDataLoader()
            for uid in team_uids:
                if _has_prebattle_non_stance_damage_maze(
                    ldr,
                    int(uid),
                    enhanced=bool(enhanced_avatars and int(uid) in enhanced_avatars),
                ):
                    elem = av_elems.get(int(uid))
                    if elem:
                        entry_element = elem
                        entry_toughness = 0.0
                        break

    return entry_element, entry_toughness, entry_actor_uid


_ENTER_BATTLE_ELEM_MAP: Dict[str, str] = {
    "Physical": "Physical",
    "Fire": "Fire",
    "Ice": "Ice",
    "Thunder": "Lightning",
    "Lightning": "Lightning",
    "Wind": "Wind",
    "Quantum": "Quantum",
    "Imaginary": "Imaginary",
}


def resolve_v2_maze_buffs_and_entry(
    maze_buff_ids: Sequence[int],
    team_uids: Sequence[int],
    v2_wave0_max_stance: Mapping[int, float],
    v2_pre_battle_stance: Mapping[int, float],
) -> Tuple[Tuple[int, ...], Optional[str], float, Optional[int]]:
    """从 V2 OnBattleBegin.maze_buff_ids 与开局韧性快照直接解析额外 MazeBuff 与入战秘技要素。"""
    auto_extra: List[int] = []
    seen_extra: Set[int] = set()
    entry_element: Optional[str] = None
    entry_toughness: float = 10.0
    entry_actor_uid: Optional[int] = None

    if maze_buff_ids:
        try:
            from simulator.vm.loader import GameDataLoader

            ldr = GameDataLoader()
            mb_rows = ldr._read_excel("MazeBuff.json") or ()
            amb_rows = ldr._read_excel("AvatarMazeBuff.json") or ()
            ag_rows = ldr._read_excel("AvatarGlobalBuffConfig.json") or ()
        except Exception:
            mb_rows, amb_rows, ag_rows = (), (), ()

        mb_by_id = {int(r.get("ID") or 0): r for r in mb_rows if isinstance(r, Mapping)}
        amb_by_id: Dict[int, Mapping[str, Any]] = {}
        for r in amb_rows:
            if not isinstance(r, Mapping):
                continue
            rid = int(r.get("ID") or 0)
            if rid and (rid not in amb_by_id or int(r.get("Lv") or 0) == 1):
                amb_by_id[rid] = r
        global_append_mb_ids = {
            int(r.get("MazeBuffID") or 0)
            for r in ag_rows
            if isinstance(r, Mapping) and bool(r.get("AppendAvatarToBattle", False))
        }

        for raw_bid in maze_buff_ids:
            bid = int(raw_bid or 0)
            if bid <= 0:
                continue
            mb_row = mb_by_id.get(bid)
            if mb_row is not None:
                bkey = str(mb_row.get("InBattleBindingKey") or "")
                btype = str(mb_row.get("InBattleBindingType") or "")
                mtype = str(mb_row.get("MazeBuffType") or "")
                prefix = "StageAbility_MazeCommon_EnterBattle_"
                if bkey.startswith(prefix):
                    elem = _ENTER_BATTLE_ELEM_MAP.get(bkey[len(prefix):])
                    if elem and entry_element is None:
                        entry_element = elem
                elif (
                    mtype == "Level"
                    and btype in ("StageAbilityBeforeCharacterBorn", "StageAbilityAfterCharacterBorn")
                    and not bkey.startswith("StageAbility_MazeCommon_")
                    and bid not in seen_extra
                ):
                    seen_extra.add(bid)
                    auto_extra.append(bid)
            if bid in global_append_mb_ids and bid in amb_by_id and bid not in seen_extra:
                seen_extra.add(bid)
                auto_extra.append(bid)

    deltas: List[float] = []
    for euid, obs_st in v2_pre_battle_stance.items():
        max_st = float(v2_wave0_max_stance.get(euid, 0.0) or 0.0)
        if max_st > float(obs_st) > 0.0:
            deltas.append(round(max_st - float(obs_st), 2))
    if deltas:
        deltas.sort()
        entry_toughness = deltas[len(deltas) // 2]

    if entry_element and team_uids:
        av_elems = _get_avatar_damage_types()
        matching = [int(u) for u in team_uids if av_elems.get(int(u)) == entry_element]
        if len(matching) == 1:
            entry_actor_uid = matching[0]
        elif matching and entry_toughness > 10.0:
            # 多名同属性角色共存时，优先选取官方 SkillMaze ShowStanceList 含入战削韧的角色，并还原 WBE 放大前的基础削韧值
            try:
                from simulator.vm.loader import GameDataLoader

                ldr_st = GameDataLoader()
                maze_cands = [
                    (u, _get_skill_maze_show_stance(ldr_st, u))
                    for u in matching
                ]
                maze_cands = [(u, st) for u, st in maze_cands if st > 0.0]
                if len(maze_cands) == 1:
                    entry_actor_uid, base_maze_st = maze_cands[0]
                    if entry_toughness > base_maze_st + 1e-3:
                        entry_toughness = base_maze_st
            except Exception:
                pass
    if entry_actor_uid is not None and entry_toughness > 10.0:
        try:
            from simulator.vm.loader import GameDataLoader

            base_maze_st = _get_skill_maze_show_stance(GameDataLoader(), entry_actor_uid)
            if base_maze_st > 0.0 and entry_toughness > base_maze_st + 1e-3:
                entry_toughness = base_maze_st
        except Exception:
            pass

    return tuple(auto_extra), entry_element, entry_toughness, entry_actor_uid
