# coding: utf-8
"""全自动 RNG 先知插件挂载器（敌方受击/扩散目标、忆灵差额反推、阿哈弹射、风行再动）。"""

from __future__ import annotations

from typing import Any, Dict, List, Mapping, Optional, Sequence, Set, Tuple

from simulator.vm.reconcile.models import (
    EnemyHitRecord,
    LogMetadata,
    SKIP_SENTINEL,
)


def _is_memosprite(ent: Any) -> bool:
    return bool(getattr(ent, "is_memosprite", False))


def attach_retarget_shuffle_provider(
    sim: Any,
    meta: LogMetadata,
) -> None:
    """为 ByRandom=True 的全目标 Retarget（如超击破模板）挂载实机死亡序重排先知。"""

    def _retarget_shuffle_provider(caster_id: str, candidates: List[str]) -> Optional[List[str]]:
        cur_av = float(getattr(sim, "current_av", 0.0) or 0.0)
        cand_set = set(candidates)
        if meta.enemy_death_order:
            rank: Dict[str, int] = {}
            for idx, (d_av, d_uid) in enumerate(meta.enemy_death_order):
                if abs(d_av - cur_av) <= 0.10:
                    ename = meta.enemy_uid_map.get(d_uid, "")
                    if ename in cand_set and ename not in rank:
                        rank[ename] = idx
            if len(rank) >= 2:
                fallback = len(meta.enemy_death_order) + 1
                return sorted(candidates, key=lambda nm: (rank.get(nm, fallback), candidates.index(nm)))
        return None

    sim.retarget_shuffle_provider = _retarget_shuffle_provider


def _iter_task_dicts(node: Any):
    """递归遍历 Ability/Modifier JSON 中的所有 dict 节点。"""
    if isinstance(node, Mapping):
        yield node
        for v in node.values():
            if isinstance(v, (Mapping, list, tuple)):
                yield from _iter_task_dicts(v)
    elif isinstance(node, (list, tuple)):
        for item in node:
            if isinstance(item, (Mapping, list, tuple)):
                yield from _iter_task_dicts(item)


def _extract_str(val: Any) -> str:
    if isinstance(val, str):
        return val
    if isinstance(val, Mapping):
        for k in ("Value", "RawString"):
            v = val.get(k)
            if isinstance(v, str) and v:
                return v
    return ""


def _target_type_is_dark_team(tt: Any) -> bool:
    if isinstance(tt, str):
        return "DarkTeam" in tt or "Enemy" in tt
    if isinstance(tt, Mapping):
        alias = str(tt.get("Alias") or tt.get("TargetType") or tt.get("$type") or "")
        return "DarkTeam" in alias or "AllEnemy" in alias or "EnemyTeam" in alias
    return False


def _build_card_buff_signatures(loader: Any) -> Dict[str, Any]:
    """从官方 MazeBuff / Ability / Modifier 配置通用推导卡牌选 Buff 的可观测信号签名。"""
    cached = getattr(loader, "_card_buff_signature_cache", None)
    if isinstance(cached, dict):
        return cached

    sig: Dict[str, Any] = {
        "light_shield_ids": set(),
        "dark_shield_ids": set(),
        "dark_mod_to_ids": {},
    }
    if loader is None:
        return sig

    if hasattr(loader, "ensure_ability_index"):
        loader.ensure_ability_index()

    maze_buff_key: Dict[int, str] = {}
    try:
        mb_rows = loader._read_excel("MazeBuff.json") if hasattr(loader, "_read_excel") else []
    except Exception:
        mb_rows = []
    if isinstance(mb_rows, list):
        for row in mb_rows:
            if not isinstance(row, Mapping):
                continue
            bid = int(row.get("ID") or 0)
            bkey = str(row.get("InBattleBindingKey") or "")
            if bid > 0 and bkey and bid not in maze_buff_key:
                maze_buff_key[bid] = bkey

    abilities = getattr(loader, "_ability_by_name", None) or getattr(loader, "_abilities", {}) or {}
    global_mods = getattr(loader, "_global_mod_by_name", None) or getattr(loader, "_global_modifiers", {}) or {}

    # 收集所有 Modifier 的 OnListenModifierOnStack 触发链：watched_mod -> {added_mod}
    listener_edges: Dict[str, Set[str]] = {}
    all_mod_defs: Dict[str, Mapping[str, Any]] = {}
    for mname, mdef in global_mods.items():
        if isinstance(mdef, Mapping):
            all_mod_defs[str(mname)] = mdef
    for ab_doc in abilities.values():
        if not isinstance(ab_doc, Mapping):
            continue
        for mname, mdef in (ab_doc.get("Modifiers") or {}).items():
            if isinstance(mdef, Mapping) and str(mname) not in all_mod_defs:
                all_mod_defs[str(mname)] = mdef

    for mdef in all_mod_defs.values():
        cbs = mdef.get("_CallbackList") or ()
        if not isinstance(cbs, (list, tuple)):
            continue
        for cb in cbs:
            if not isinstance(cb, Mapping):
                continue
            if cb.get("Event") != "OnListenModifierOnStack":
                continue
            watched: Set[str] = set()
            added: Set[str] = set()
            for d in _iter_task_dicts(cb):
                dt = d.get("$type")
                if dt == "RPG.GameCore.ByCheckModifierCallBackName":
                    mn = _extract_str(d.get("ModifierName"))
                    if mn:
                        watched.add(mn)
                elif dt == "RPG.GameCore.AddModifier":
                    mn = _extract_str(d.get("ModifierName"))
                    if mn:
                        added.add(mn)
            for w in watched:
                listener_edges.setdefault(w, set()).update(added)

    def _lookup_mdef(mname: str, ab_doc: Mapping[str, Any]) -> Optional[Mapping[str, Any]]:
        local_m = (ab_doc.get("Modifiers") or {}).get(mname)
        if isinstance(local_m, Mapping):
            return local_m
        return all_mod_defs.get(mname)

    def _is_shield_mod(mdef: Optional[Mapping[str, Any]]) -> bool:
        if not isinstance(mdef, Mapping):
            return False
        flags = mdef.get("BehaviorFlagList") or ()
        if any(str(f) == "Shield" for f in flags):
            return True
        for d in _iter_task_dicts(mdef):
            if d.get("$type") in ("RPG.GameCore.InitShield", "RPG.GameCore.AddShield"):
                return True
        return False

    mod_side_to_entries: Dict[Tuple[str, str], List[Tuple[int, str]]] = {}
    for mb_id, ab_name in maze_buff_key.items():
        ab_doc = abilities.get(ab_name)
        if not isinstance(ab_doc, Mapping):
            continue
        direct_entries: List[Tuple[str, bool]] = []
        for d in _iter_task_dicts(ab_doc):
            if d.get("$type") == "RPG.GameCore.AddModifier":
                mn = _extract_str(d.get("ModifierName"))
                if mn:
                    direct_entries.append((mn, _target_type_is_dark_team(d.get("TargetType"))))
        if not direct_entries:
            continue
        any_dark_shield = False
        any_light_shield = False
        # 追踪每个展开修饰器所作用的阵营 ("enemy" 或 "ally")
        expanded_sides: Dict[str, Set[str]] = {}
        queue: List[Tuple[str, str]] = []
        for mn, is_dark in direct_entries:
            side = "enemy" if is_dark else "ally"
            if _is_shield_mod(_lookup_mdef(mn, ab_doc)):
                if is_dark:
                    any_dark_shield = True
                else:
                    any_light_shield = True
            if side not in expanded_sides.setdefault(mn, set()):
                expanded_sides[mn].add(side)
                queue.append((mn, side))
        while queue:
            cur, cur_side = queue.pop()
            for nxt in listener_edges.get(cur, ()):
                if cur_side not in expanded_sides.setdefault(nxt, set()):
                    expanded_sides[nxt].add(cur_side)
                    queue.append((nxt, cur_side))
        if any_dark_shield:
            sig["dark_shield_ids"].add(mb_id)
        if any_light_shield:
            sig["light_shield_ids"].add(mb_id)
        base_ab = ab_name.removesuffix("_PeakBattle")
        for mn, sides in expanded_sides.items():
            if not _is_shield_mod(_lookup_mdef(mn, ab_doc)):
                for side in sides:
                    mod_side_to_entries.setdefault((mn, side), []).append((mb_id, base_ab))

    # 仅保留无歧义签名：若多个不同能力在同阵营施加同一修饰器（如亮面/暗面共用 ParamEntity 修饰器），不可用于反向判别
    mod_side_to_ids: Dict[Tuple[str, str], Set[int]] = {}
    for key, entries in mod_side_to_entries.items():
        distinct_bases = {b for _, b in entries}
        if len(distinct_bases) == 1:
            mod_side_to_ids[key] = {bid for bid, _ in entries}
    sig["mod_side_to_ids"] = mod_side_to_ids

    try:
        setattr(loader, "_card_buff_signature_cache", sig)
    except Exception:
        pass
    return sig


def infer_card_buff_oracle_observations(
    loader: Any,
    meta: LogMetadata,
) -> Tuple[List[Tuple[float, int]], List[Tuple[float, int]]]:
    """根据官方配置签名与 V2 日志观测事件，通用生成 (confirmed_light, observed_dark) 先知列表。"""
    sig = _build_card_buff_signatures(loader)
    light_shield_ids: Set[int] = sig.get("light_shield_ids") or set()
    dark_shield_ids: Set[int] = sig.get("dark_shield_ids") or set()
    mod_side_to_ids: Dict[Tuple[str, str], Set[int]] = sig.get("mod_side_to_ids") or {}

    confirmed_light: List[Tuple[float, int]] = []
    for a in sorted({round(float(x), 4) for x in (getattr(meta, "player_shield_avs", ()) or ())}):
        for lid in sorted(light_shield_ids):
            confirmed_light.append((a, int(lid)))

    observed_dark: List[Tuple[float, int]] = []
    for a in sorted({round(float(x), 4) for x in (getattr(meta, "enemy_shield_avs", ()) or ())}):
        for did in sorted(dark_shield_ids):
            observed_dark.append((a, int(did)))

    if mod_side_to_ids:
        enemy_names: Set[str] = set((getattr(meta, "enemy_uid_map", None) or {}).values())
        mod_owners_by_key: Dict[Tuple[float, str, str], Set[str]] = {}
        for m_ev in getattr(meta, "v2_modifier_events", ()) or ():
            m_name = str(m_ev[3] or "")
            m_owner = str(m_ev[2] or "")
            if not m_name or not m_owner:
                continue
            obs_side = "enemy" if m_owner in enemy_names else "ally"
            if (m_name, obs_side) in mod_side_to_ids:
                key = (round(float(m_ev[0]), 2), m_name, obs_side)
                mod_owners_by_key.setdefault(key, set()).add(m_owner)
        for (m_av, m_name, obs_side), owners in mod_owners_by_key.items():
            if len(owners) >= 2:
                for bid in sorted(mod_side_to_ids[(m_name, obs_side)]):
                    if obs_side == "enemy":
                        confirmed_light.append((float(m_av), int(bid)))
                    else:
                        observed_dark.append((float(m_av), int(bid)))

    return confirmed_light, observed_dark


def attach_auto_rng_plugin(
    sim: Any,
    meta: LogMetadata,
) -> None:
    """挂载全自动 RNG 先知（敌方 UID 映射、辅助拉条、风行再动、阿哈弹射与跳过回合判别）。"""

    # 1. 自动设置 enemy_uid_map
    if meta.enemy_uid_map:
        sim.enemy_uid_map = dict(meta.enemy_uid_map)

    # 2. 自动风行再动判定（流星铁鹰）
    windwalk_names: Set[str] = {meta.enemy_uid_map[u] for u in meta.windwalk_enemy_uids if u in meta.enemy_uid_map}
    pending_windwalks: List[Tuple[float, str]] = [
        (ww_av, meta.enemy_uid_map[u])
        for ww_av, u in meta.windwalk_events
        if u in meta.enemy_uid_map
    ]

    def _enemy_windwalk_provider(eagle_name: str, generation: int, idx: int) -> bool:
        if not meta.windwalk_events:
            return eagle_name in windwalk_names
        cur_av = float(getattr(sim, "current_av", 0.0) or 0.0)
        ent = sim.get_entity(eagle_name) if hasattr(sim, "get_entity") else None
        next_av = cur_av + float(ent.remaining_av) if ent is not None else cur_av
        for i, (ww_av, ww_name) in enumerate(pending_windwalks):
            if ww_name != eagle_name:
                continue
            if ww_av < cur_av - 0.15:
                continue
            if abs(next_av - ww_av) <= 5.0 or abs(cur_av - ww_av) <= 0.15:
                pending_windwalks.pop(i)
                return True
        return False

    sim.enemy_windwalk_provider = _enemy_windwalk_provider

    # 3. 敌方非攻击/跳过回合判定（V2 敌方行动无选中目标且无敌方伤害命中时跳过）
    skip_av_names: Set[Tuple[float, str]] = set()
    for h in meta.enemy_hits:
        ename = meta.enemy_uid_map.get(h.enemy_uid, "")
        if ename and not h.v2_hit_targets and not h.v2_selected_target and not h.hit_allies:
            skip_av_names.add((h.av, ename))

    def _enemy_attack_skip_provider(attacker: Any, av: float) -> bool:
        aname = str(getattr(attacker, "name", "") or "")
        for s_av, s_name in skip_av_names:
            if abs(av - s_av) < 0.05 and (not s_name or s_name == aname):
                return True
        return False

    sim.enemy_attack_skip_provider = _enemy_attack_skip_provider

    def _has_v2_modifier_resist(attacker: Any, target: Any, av: float) -> bool:
        if not meta.v2_modifier_resists:
            return False
        aname = str(getattr(attacker, "name", "") or "")
        tname = str(getattr(target, "name", "") or "")
        if not tname:
            return False
        for r_av, r_atk, r_tgt in meta.v2_modifier_resists:
            if abs(av - r_av) <= 0.25 and r_tgt == tname and (not r_atk or not aname or r_atk == aname):
                return True
        return False

    def _has_v2_mod_event(caster: Any, target: Any, mod_names: Tuple[str, ...], av: float) -> bool:
        if not meta.v2_modifier_events:
            return False
        cname = str(getattr(caster, "name", "") or "")
        tname = str(getattr(target, "name", "") or "")
        if not tname:
            return False
        want = set(mod_names)
        for m_av, m_caster, m_owner, m_name, _m_layer, _m_is_stack, _m_flags in meta.v2_modifier_events:
            if abs(m_av - av) <= 0.25 and m_owner == tname and m_name in want:
                if not m_caster or not cname or m_caster == cname:
                    return True
        return False

    # 3.5. 自动减速与状态 Debuff 命中判定（仅依赖 V2 OnModifierResist / OnModifierAdd 事件流）
    def _debuff_hit_provider(attacker: Any, target: Any, key: str, av: float) -> bool:
        if _has_v2_modifier_resist(attacker, target, av):
            return False
        if meta.v2_has_modifier_stream:
            if _has_v2_mod_event(attacker, target, (key,), av):
                return True
            if key == "Quantum_Entanglement":
                tname = str(getattr(target, "name", "") or "")
                for m_av, _mc, m_owner, m_name, _ml, _ms, m_flags in meta.v2_modifier_events:
                    if abs(m_av - av) <= 0.25 and m_owner == tname and (
                        "MCommon_Element_Quantum" in m_name
                        or "Entangle" in m_name
                        or any("ENTANGLE" in f.upper() for f in m_flags)
                    ):
                        return True
        if key == "BeastSprout_Slow":
            return (
                _has_v2_mod_event(
                    attacker,
                    target,
                    ("MCommon_Slow", "BeastSprout_Slow"),
                    av,
                )
                if meta.v2_has_modifier_stream
                else False
            )
        return True

    sim.debuff_hit_provider = _debuff_hit_provider

    def _enemy_debuff_hit_provider(caster: Any, target: Any, mod_name: str, chance: float) -> Optional[bool]:
        av = float(getattr(sim, "current_av", 0.0) or 0.0)
        if _has_v2_modifier_resist(caster, target, av):
            return False
        if meta.v2_has_modifier_stream:
            return _has_v2_mod_event(caster, target, (mod_name,), av)
        return None

    sim.enemy_debuff_hit_provider = _enemy_debuff_hit_provider

    _cb_rt = getattr(sim, "vm_runtime", None)
    _cb_loader = getattr(_cb_rt, "loader", None) if _cb_rt is not None else getattr(sim, "loader", None)
    _cb_confirmed_light, _cb_observed_dark = infer_card_buff_oracle_observations(_cb_loader, meta)

    def _card_buff_selection_provider(caster_id: str, candidates: List[Dict[str, Any]], ctx: Any) -> Optional[int]:
        av = float(getattr(sim, "current_av", 0.0) or 0.0)

        def _is_dark_eliminated(c: Dict[str, Any]) -> bool:
            d_id = int(c.get("dark_buff_id", 0) or 0)
            return any(did == d_id and abs(obs_av - av) <= 0.5 for obs_av, did in _cb_observed_dark)

        def _is_light_confirmed(c: Dict[str, Any]) -> bool:
            l_id = int(c.get("light_buff_id", 0) or 0)
            return any(lid == l_id and abs(obs_av - av) <= 0.5 for obs_av, lid in _cb_confirmed_light)

        surviving = [c for c in candidates if not _is_dark_eliminated(c)]
        for c in surviving:
            if _is_light_confirmed(c):
                return int(c["index"])
        if len(surviving) == 1:
            return int(surviving[0]["index"])
        if surviving:
            return int(max(surviving, key=lambda c: float(c.get("weight", 0.0)))["index"])
        return None

    sim.card_buff_selection_provider = _card_buff_selection_provider

    # 4. V2 回放期阿哈回合原生 Skill41 驱动（仅行动时点 + 弹射顺序来自日志真值）
    if meta.aha_turns:
        from .aha_native import AhaTurnDriver

        sim._replay_interrupt_driver = AhaTurnDriver(sim, meta)

    # 5. 受击目标 & 扩散目标（直接消费 V2 敌方 OnUseSkill/OnDamage 真值 + 辅助单点目标）
    recs_by_av: Dict[float, List[EnemyHitRecord]] = {}
    for rec in meta.enemy_hits:
        recs_by_av.setdefault(rec.av, []).append(rec)

    cursor_by_av: Dict[Any, int] = {}
    active_rec_by_av: Dict[Any, EnemyHitRecord] = {}
    active_turn_seq_by_key: Dict[Any, int] = {}
    active_action_seq_by_key: Dict[Any, int] = {}
    sub_hit_offset_by_key: Dict[Any, int] = {}
    used_sub_indices_by_key: Dict[Any, Set[int]] = {}
    turn_seq = [0]
    from simulator.events import BattleEvent as _BE, TurnBeginEvent as _TBE

    def _on_turn_begin_seq(ev: _BE) -> None:
        if isinstance(ev, _TBE):
            turn_seq[0] += 1

    sim.event_bus.subscribe(_BE, _on_turn_begin_seq)
    ally_ult_cursor: Dict[str, int] = {}
    servant_cursor: Dict[Tuple[float, str], int] = {}
    player_enemy_cursor: Dict[Tuple[float, str], int] = {}

    def _find_ally(living: List[Any], name: str) -> Optional[Any]:
        for ent in living:
            if getattr(ent, "name", None) == name:
                return ent
        return None

    def _match_av_key(av: float) -> Optional[float]:
        key = round(av, 2)
        for cand_av in recs_by_av:
            if abs(cand_av - key) <= 0.05:
                return cand_av
        return None

    def _resolve_sub_rec(rec: EnemyHitRecord, sub_offset: int) -> Tuple[EnemyHitRecord, bool]:
        if len(rec.sub_records) >= 2:
            v2_sel_subs = [sr for sr in rec.sub_records if sr.v2_selected_target]
            if v2_sel_subs and len(v2_sel_subs) < len(rec.sub_records):
                return v2_sel_subs[min(sub_offset, len(v2_sel_subs) - 1)], True
            if len(set(rec.sub_records[0].hit_allies)) >= 3:
                if any(len(set(sr.hit_allies)) == 1 for sr in rec.sub_records[1:]):
                    return rec, False
                memo_subs = [
                    sr for sr in rec.sub_records[1:]
                    if not sr.hit_allies and (sr.first_memo_owner or sr.v2_hit_targets)
                ]
                if memo_subs:
                    return memo_subs[min(sub_offset, len(memo_subs) - 1)], True
            return rec.sub_records[min(sub_offset, len(rec.sub_records) - 1)], True
        return rec, False

    used_be_action_indices: Set[int] = set()

    def _target_provider(attacker: Any, living: List[Any], hit_idx: int) -> Optional[Any]:
        att_name = str(getattr(attacker, "name", "") or "")
        av = float(getattr(sim, "current_av", 0.0))
        # 我方攻击敌方时的单体/主目标选择（如风堇普攻点狂兽的胚芽而非亚婆离）
        if not getattr(attacker, "is_enemy", False) and living and all(getattr(e, "is_enemy", False) for e in living):
            key_av = round(av, 2)
            # 忆灵技：日志里施法者 UID 是召唤师本体，需按 master_name 归属并沿施放顺序消费游标
            if getattr(attacker, "is_memosprite", False):
                master_name = str(getattr(attacker, "master_name", "") or "")
                for (p_av, p_name), seq in meta.servant_targets.items():
                    if p_name == master_name and abs(p_av - key_av) <= 0.05 and seq:
                        idx = servant_cursor.get((p_av, p_name), 0)
                        servant_cursor[(p_av, p_name)] = idx + 1
                        if idx >= len(seq) or seq[idx] is None:
                            return None
                        target_ename = seq[idx]
                        found = _find_ally(living, target_ename)
                        if found is not None:
                            return found
                return None
            if getattr(attacker, "is_battle_event", False) and getattr(meta, "battle_event_actions", ()):
                be_aid = int(getattr(attacker, "avatar_id", 0) or 0)
                for b_idx, (b_av, b_id, _b_sid, b_tgt) in enumerate(meta.battle_event_actions):
                    if b_idx in used_be_action_indices:
                        continue
                    if b_id == be_aid and abs(av - b_av) <= 0.25 and b_tgt:
                        found = _find_ally(living, b_tgt)
                        if found is not None:
                            used_be_action_indices.add(b_idx)
                            return found
            for (p_av, p_name), enames in meta.player_enemy_targets.items():
                if p_name == att_name and abs(p_av - key_av) <= 0.05 and enames:
                    if len(enames) > 1 and (att_name.startswith("BattleEvent_") or hit_idx == 0):
                        cur_idx = player_enemy_cursor.get((p_av, p_name), 0)
                        player_enemy_cursor[(p_av, p_name)] = cur_idx + 1
                        target_ename = enames[min(cur_idx, len(enames) - 1)]
                    else:
                        target_ename = enames[min(hit_idx, len(enames) - 1)]
                    found = _find_ally(living, target_ename)
                    if found is not None:
                        return found
            return None

        # 我方辅助单点技能目标（如知更鸟•晴歌终结技）
        if att_name in meta.ally_ult_targets:
            targets = meta.ally_ult_targets[att_name]
            idx = min(ally_ult_cursor.get(att_name, 0), len(targets) - 1)
            ally_ult_cursor[att_name] = ally_ult_cursor.get(att_name, 0) + 1
            return _find_ally(living, targets[idx])
        av_key = _match_av_key(av)
        if av_key is None:
            return None
        recs = recs_by_av[av_key]
        name_matched = [r for r in recs if meta.enemy_uid_map.get(r.enemy_uid, "") == att_name]
        pool = name_matched if name_matched else recs
        cursor_key = (av_key, att_name) if name_matched else av_key
        cur_act_seq = int(getattr(sim, "_action_seq", 0))
        skill_has_dmg = bool(getattr(sim, "_current_enemy_skill_has_damage", True))
        cur_skill_id = int(getattr(sim, "_current_enemy_skill_id", 0) or 0)
        if not skill_has_dmg:
            if (
                hit_idx == 0
                and active_turn_seq_by_key.get(cursor_key) == turn_seq[0]
                and cursor_key in active_rec_by_av
            ):
                cand_rec = active_rec_by_av[cursor_key]
                cand_sub_offset = sub_hit_offset_by_key.get(cursor_key, 0) + (
                    1 if active_action_seq_by_key.get(cursor_key) != cur_act_seq else 0
                )
                same_turn = True
            else:
                idx = min(cursor_by_av.get(cursor_key, 0), len(pool) - 1)
                cand_rec = pool[idx]
                cand_sub_offset = 0
                same_turn = False
            matched_sub_idx: Optional[int] = None
            if len(cand_rec.sub_records) >= 2:
                used_subs = used_sub_indices_by_key.get(cursor_key, set()) if same_turn else set()
                has_v2_skill_ids = any(sr.v2_skill_id > 0 for sr in cand_rec.sub_records)
                cand_active: Optional[EnemyHitRecord] = None
                if cur_skill_id > 0 and has_v2_skill_ids:
                    for sr_idx, sr in enumerate(cand_rec.sub_records):
                        if sr_idx not in used_subs and sr.v2_skill_id == cur_skill_id:
                            cand_active = sr
                            matched_sub_idx = sr_idx
                            break
                else:
                    for sr_idx, sr in enumerate(cand_rec.sub_records):
                        if (
                            sr_idx not in used_subs
                            and sr.v2_selected_target
                            and not sr.hit_allies
                            and not sr.v2_hit_targets
                            and not sr.had_hp_drop
                        ):
                            cand_active = sr
                            matched_sub_idx = sr_idx
                            break
                if cand_active is None:
                    diag_cb = getattr(sim, "timeline_diag_cb", None)
                    if callable(diag_cb):
                        diag_cb(
                            "RNG_WARN",
                            f"{att_name} av={av:.2f} skill_id={cur_skill_id} 未匹配到未消费无伤子记录 "
                            f"(used={sorted(used_subs)}, sub_skills={[sr.v2_skill_id for sr in cand_rec.sub_records]})",
                        )
                    return None
            else:
                cand_active, _ = _resolve_sub_rec(cand_rec, cand_sub_offset)
            if not cand_active.v2_selected_target:
                return None
            v2_ent = _find_ally(living, cand_active.v2_selected_target)
            if v2_ent is None:
                return None
            if same_turn:
                sub_hit_offset_by_key[cursor_key] = cand_sub_offset
                active_action_seq_by_key[cursor_key] = cur_act_seq
                if matched_sub_idx is not None:
                    used_sub_indices_by_key.setdefault(cursor_key, set()).add(matched_sub_idx)
            else:
                cursor_by_av[cursor_key] = cursor_by_av.get(cursor_key, 0) + 1
                active_rec_by_av[cursor_key] = cand_rec
                active_rec_by_av[av_key] = cand_rec
                active_turn_seq_by_key[cursor_key] = turn_seq[0]
                active_action_seq_by_key[cursor_key] = cur_act_seq
                sub_hit_offset_by_key[cursor_key] = 0
                used_sub_indices_by_key[cursor_key] = (
                    {matched_sub_idx} if matched_sub_idx is not None else set()
                )
            return v2_ent
        if hit_idx == 0:
            if (
                active_turn_seq_by_key.get(cursor_key) == turn_seq[0]
                and cursor_key in active_rec_by_av
            ):
                rec = active_rec_by_av[cursor_key]
                if active_action_seq_by_key.get(cursor_key) != cur_act_seq:
                    # 同一敌方回合内的第 2 动（OneMorePerTurn）：复用本回合 EnemyHitRecord，推进子目标偏移
                    sub_hit_offset_by_key[cursor_key] = sub_hit_offset_by_key.get(cursor_key, 0) + 1
                    active_action_seq_by_key[cursor_key] = cur_act_seq
            else:
                idx = min(cursor_by_av.get(cursor_key, 0), len(pool) - 1)
                rec = pool[idx]
                cursor_by_av[cursor_key] = cursor_by_av.get(cursor_key, 0) + 1
                active_rec_by_av[cursor_key] = rec
                active_rec_by_av[av_key] = rec
                active_turn_seq_by_key[cursor_key] = turn_seq[0]
                active_action_seq_by_key[cursor_key] = cur_act_seq
                sub_hit_offset_by_key[cursor_key] = 0
                used_sub_indices_by_key[cursor_key] = set()
        else:
            rec = active_rec_by_av.get(cursor_key) or active_rec_by_av.get(av_key) or pool[min(max(0, cursor_by_av.get(cursor_key, 1) - 1), len(pool) - 1)]

        sub_offset = sub_hit_offset_by_key.get(cursor_key, 0)
        active_rec, is_sub = _resolve_sub_rec(rec, sub_offset)
        eff_hit_idx = hit_idx if is_sub else (hit_idx + sub_offset)
        if active_rec.v2_selected_target or active_rec.v2_hit_targets:
            if hit_idx == 0 and active_rec.v2_selected_target:
                v2_ent = _find_ally(living, active_rec.v2_selected_target)
                if v2_ent is not None:
                    return v2_ent
            if active_rec.v2_hit_targets:
                v2_idx = min(eff_hit_idx, len(active_rec.v2_hit_targets) - 1)
                v2_ent = _find_ally(living, active_rec.v2_hit_targets[v2_idx])
                if v2_ent is not None:
                    return v2_ent
        if eff_hit_idx == 0 and active_rec.first_memo_owner:
            m_first = next(
                (
                    e for e in living
                    if _is_memosprite(e)
                    and active_rec.first_memo_owner in (
                        getattr(e, "master_name", None),
                        getattr(e, "summoner_name", None),
                        getattr(e, "owner_name", None),
                    )
                ),
                None,
            )
            if m_first is not None:
                return m_first

        hit_seq: List[str] = []
        for nm in active_rec.hit_allies:
            hit_seq.extend([nm] * max(1, active_rec.hit_counts.get(nm, 1)))

        seq_idx = eff_hit_idx - 1 if (active_rec.first_memo_owner and eff_hit_idx > 0) else eff_hit_idx
        if 0 <= seq_idx < len(hit_seq):
            return _find_ally(living, hit_seq[seq_idx])

        if active_rec.hit_allies:
            return _find_ally(living, active_rec.hit_allies[0])
        return None

    def _blast_provider(attacker: Any, primary: Any, living: List[Any]) -> List[Any]:
        av = float(getattr(sim, "current_av", 0.0))
        att_name = str(getattr(attacker, "name", "") or "")
        av_key = _match_av_key(av)
        if av_key is None:
            return []
        recs = recs_by_av[av_key]
        name_matched = [r for r in recs if meta.enemy_uid_map.get(r.enemy_uid, "") == att_name]
        cursor_key = (av_key, att_name) if name_matched else av_key
        pool = name_matched if name_matched else recs
        rec = active_rec_by_av.get(cursor_key) or active_rec_by_av.get(av_key) or pool[min(max(0, cursor_by_av.get(cursor_key, 1) - 1), len(pool) - 1)]
        rec, _ = _resolve_sub_rec(rec, sub_hit_offset_by_key.get(cursor_key, 0))
        if rec.v2_hit_targets:
            known_v2: List[Any] = []
            for nm in rec.v2_hit_targets:
                ent = _find_ally(living, nm)
                if ent is not None and ent is not primary and ent not in known_v2:
                    known_v2.append(ent)
            return known_v2

        known_blasts: List[Any] = []
        for nm in rec.hit_allies:
            ent = _find_ally(living, nm)
            if ent is not None and ent is not primary and ent not in known_blasts:
                known_blasts.append(ent)
        return known_blasts

    v2_avatar_names = getattr(meta, "v2_avatar_names", None) or {}
    team_uid_map: Dict[int, str] = {
        uid: v2_avatar_names.get(uid) or (name if name.startswith("UID_") else name.split("_", 1)[0])
        for uid, name in zip(meta.team_uids, meta.team_names)
    }

    enemy_name_to_uid: Dict[str, int] = {
        nm: u for u, nm in meta.enemy_uid_map.items()
    }

    used_retarget_indices: Set[int] = set()
    used_neutral_hp_indices: Set[int] = set()
    used_v2_be_hit_indices: Set[Tuple[float, int]] = set()

    def _enemy_retarget_provider(caster: Any, candidates: List[Any]) -> Optional[Any]:
        av = float(getattr(sim, "current_av", 0.0))
        cname = getattr(caster, "name", "")
        caster_names = {
            nm
            for nm in (
                cname,
                getattr(caster, "master_name", ""),
                getattr(caster, "summoner_name", ""),
                getattr(caster, "owner_name", ""),
            )
            if nm
        }
        cand_by_name = {getattr(ent, "name", ""): ent for ent in candidates}
        is_caster_servant = bool(getattr(caster, "is_memosprite", False))
        for pass_used in (False, True):
            for idx, (p_av, c_uid, v_uid) in enumerate(meta.enemy_retarget_picks):
                if (idx in used_retarget_indices) != pass_used:
                    continue
                if idx in meta.servant_retarget_indices and not is_caster_servant:
                    continue
                expected_cname = meta.enemy_uid_map.get(c_uid) or team_uid_map.get(c_uid, "")
                if abs(av - p_av) < 0.05 and expected_cname in caster_names:
                    vname = meta.enemy_uid_map.get(v_uid, "")
                    if vname in cand_by_name:
                        if pass_used and callable(diag_cb := getattr(sim, "timeline_diag_cb", None)):
                            diag_cb("RTWRAP", f"idx={idx}/{len(meta.enemy_retarget_picks)} caster={cname} picked={vname}")
                        if not pass_used:
                            used_retarget_indices.add(idx)
                        return cand_by_name[vname]
                    elif not pass_used and callable(diag_cb := getattr(sim, "timeline_diag_cb", None)):
                        diag_cb("RTSKIP", f"idx={idx}/{len(meta.enemy_retarget_picks)} caster={cname} missing={vname} cands={sorted(cand_by_name)}")
        if getattr(caster, "is_battle_event", False) and meta.v2_aha_damages:
            for a_av, hits in meta.v2_aha_damages.items():
                if abs(av - a_av) < 0.05:
                    for h_idx, (vname, _dmg) in enumerate(hits):
                        key_hit = (a_av, h_idx)
                        if key_hit in used_v2_be_hit_indices:
                            continue
                        if vname in cand_by_name:
                            used_v2_be_hit_indices.add(key_hit)
                            return cand_by_name[vname]
        if getattr(caster, "is_battle_event", False) and meta.neutral_enemy_hp_hits:
            for idx, (h_av, v_uid) in enumerate(meta.neutral_enemy_hp_hits):
                if idx in used_neutral_hp_indices:
                    continue
                if abs(av - h_av) < 0.05:
                    vname = meta.enemy_uid_map.get(v_uid, "")
                    if vname in cand_by_name:
                        used_neutral_hp_indices.add(idx)
                        return cand_by_name[vname]
        pending_mods = getattr(sim, "_pending_retarget_mods", None)
        if pending_mods and getattr(meta, "v2_modifier_timeline", ()):
            state = getattr(sim, "_v2_rng_truth_state", None)
            used_tl = state.get("used_timeline", set()) if isinstance(state, dict) else set()
            want_mods = set(pending_mods)
            for t_idx, (_seq, m_av, m_kind, m_caster, m_owner, m_name, _m_layer, _m_flags) in enumerate(
                meta.v2_modifier_timeline
            ):
                if t_idx in used_tl or m_kind != "ADD":
                    continue
                if abs(m_av - round(av, 2)) <= 0.25 and m_name in want_mods and m_owner in cand_by_name:
                    if not m_caster or m_caster in caster_names:
                        return cand_by_name[m_owner]
        return None

    used_ally_retarget_indices: Set[int] = set()

    def _ally_retarget_provider(caster: Any, candidates: List[Any]) -> Optional[Any]:
        if len(candidates) > 1:
            cur_av = float(getattr(sim, "current_av", 0.0) or 0.0)
            caster_uid = int(getattr(caster, "avatar_id", 0) or 0)
            cname = getattr(caster, "name", "")
            c_uid = enemy_name_to_uid.get(cname, 0)
            if meta.ally_retarget_picks:
                if caster_uid:
                    for idx, (p_av, p_cuid, p_auid) in enumerate(meta.ally_retarget_picks):
                        if idx in used_ally_retarget_indices:
                            continue
                        if p_cuid == caster_uid and abs(cur_av - p_av) <= 0.25:
                            for ent in candidates:
                                if int(getattr(ent, "avatar_id", 0) or 0) == p_auid:
                                    used_ally_retarget_indices.add(idx)
                                    return ent
                elif getattr(caster, "is_enemy", False):
                    for idx, (p_av, p_cuid, p_auid) in enumerate(meta.ally_retarget_picks):
                        if idx in used_ally_retarget_indices:
                            continue
                        if (p_cuid == c_uid or p_cuid in meta.enemy_uid_map) and abs(cur_av - p_av) <= 0.25:
                            for ent in candidates:
                                if int(getattr(ent, "avatar_id", 0) or 0) == p_auid:
                                    used_ally_retarget_indices.add(idx)
                                    return ent
        return candidates[0] if candidates else None

    used_spawn_indices: Set[int] = set()

    def _summon_id_provider(av: float, default_mid: int, candidate_ids: Sequence[int]) -> Optional[int]:
        if not meta.enemy_spawns or not candidate_ids:
            return None
        for idx, (sp_av, sp_id, _sp_name) in enumerate(meta.enemy_spawns):
            if idx in used_spawn_indices:
                continue
            if abs(sp_av - av) <= 0.15:
                # 匹配候选召唤池中的 monster_id 或 template_id
                if sp_id in candidate_ids:
                    used_spawn_indices.add(idx)
                    return sp_id
                for cid in candidate_ids:
                    if str(cid).startswith(str(sp_id)):
                        used_spawn_indices.add(idx)
                        return cid
        return None

    sim.target_provider = _target_provider
    sim.blast_target_provider = _blast_provider
    sim.enemy_retarget_provider = _enemy_retarget_provider
    if getattr(sim, "retarget_shuffle_provider", None) is None:
        attach_retarget_shuffle_provider(sim, meta)
    sim.ally_retarget_provider = _ally_retarget_provider
    sim.summon_id_provider = _summon_id_provider
    inv_enemy_uid_map: Dict[str, int] = {str(v): int(k) for k, v in (meta.enemy_uid_map or {}).items()}
    if meta.random_config_draws:
        used_draw_indices: Set[int] = set()

        def _resolve_rc_uid(c_id: str) -> int:
            c_ent = sim.get_entity(c_id) if hasattr(sim, "get_entity") else None
            if c_ent is not None and getattr(c_ent, "is_enemy", False):
                return int(inv_enemy_uid_map.get(str(c_id), 0) or 0)
            return int(getattr(c_ent, "avatar_id", 0) or 0) if c_ent is not None else 0

        def _random_config_provider(caster_id: str, ability_name: str, tlist: Sequence[Any], weights: Sequence[float]) -> Optional[int]:
            cur_av = float(getattr(sim, "current_av", 0.0) or 0.0)
            caster_uid = _resolve_rc_uid(caster_id)
            if not caster_uid:
                return None
            for idx, (d_av, d_uid, d_branch) in enumerate(meta.random_config_draws):
                if idx in used_draw_indices:
                    continue
                if d_uid == caster_uid and abs(cur_av - d_av) <= 0.25 and 0 <= d_branch < len(tlist):
                    used_draw_indices.add(idx)
                    return d_branch
            return None

        sim.random_config_provider = _random_config_provider

        def _random_config_pity_skip(caster_id: str, ability_name: str, matched_idx: int) -> None:
            cur_av = float(getattr(sim, "current_av", 0.0) or 0.0)
            caster_uid = _resolve_rc_uid(caster_id)
            if not caster_uid:
                return
            for idx, (d_av, d_uid, d_branch) in enumerate(meta.random_config_draws):
                if idx in used_draw_indices:
                    continue
                if d_uid == caster_uid and abs(cur_av - d_av) <= 0.25 and d_branch == matched_idx:
                    used_draw_indices.add(idx)
                    return

        sim.random_config_pity_skip_cb = _random_config_pity_skip

    used_chance_indices: Set[int] = set()

    def _random_chance_provider(caster_id: str, ability_name: str, chance: float) -> Optional[bool]:
        cur_av = float(getattr(sim, "current_av", 0.0) or 0.0)
        caster_ent = sim.get_entity(caster_id) if hasattr(sim, "get_entity") else None
        caster_uid = int(getattr(caster_ent, "avatar_id", 0) or 0) if caster_ent is not None else 0
        if not caster_uid:
            return None
        for idx, (c_av, c_uid) in enumerate(meta.random_chance_triggers):
            if idx in used_chance_indices:
                continue
            if c_uid == caster_uid and abs(cur_av - c_av) <= 0.25:
                used_chance_indices.add(idx)
                return True
        return False

    sim.random_chance_provider = _random_chance_provider

    if meta.enemy_action_delay_deltas:
        used_ad_delta_indices: Set[int] = set()

        def _action_delay_chance_provider(
            caster_id: str,
            target_id: str,
            succ_norm: float,
            fail_norm: float,
        ) -> Optional[bool]:
            cur_av = float(getattr(sim, "current_av", 0.0) or 0.0)
            ent = sim.get_entity(target_id) if (target_id and hasattr(sim, "get_entity")) else None
            t_uid = int(getattr(ent, "avatar_id", 0) or 0) if ent is not None else 0
            spd = float(getattr(ent, "speed", 0.0) or 0.0) if ent is not None else 0.0
            if not t_uid or spd <= 0.0:
                return None
            for idx, (d_av, d_uid, d_val) in enumerate(meta.enemy_action_delay_deltas):
                if idx in used_ad_delta_indices:
                    continue
                if d_uid != t_uid or abs(cur_av - d_av) > 0.30:
                    continue
                obs_norm = float(d_val) * spd / 10000.0
                err_s = abs(obs_norm - float(succ_norm))
                err_f = abs(obs_norm - float(fail_norm))
                if min(err_s, err_f) <= 2e-3:
                    used_ad_delta_indices.add(idx)
                    return err_s <= err_f
            return None

        sim.action_delay_chance_provider = _action_delay_chance_provider

    if meta.gluttony_enemy_names:
        sim.gluttony_target_provider = lambda name: name in meta.gluttony_enemy_names

    used_v2_enemy_friend_indices: Set[int] = set()

    def _friend_select_provider(caster_id: str, skill_id: int, candidates: List[str]) -> Optional[str]:
        if not candidates:
            return None
        av_k = round(float(getattr(sim, "current_av", 0.0) or 0.0), 2)
        if getattr(meta, "v2_enemy_friend_targets", ()):
            for idx, (f_av, f_caster, f_sid, f_tgt) in enumerate(meta.v2_enemy_friend_targets):
                if idx in used_v2_enemy_friend_indices:
                    continue
                if abs(f_av - av_k) <= 0.25 and f_caster == caster_id and (not skill_id or not f_sid or f_sid == int(skill_id)):
                    if f_tgt in candidates:
                        used_v2_enemy_friend_indices.add(idx)
                        return f_tgt
        return candidates[0]

    sim.friend_select_provider = _friend_select_provider

    if getattr(meta, "battle_event_actions", ()):
        from simulator.actions import ActionKind

        prev_insert_dec = getattr(sim, "insert_action_decision_provider", None)

        def _insert_action_decision_provider(actor_name: str) -> Tuple[Optional[Any], Optional[Tuple[str, ...]]]:
            ent = sim.get_entity(actor_name) if hasattr(sim, "get_entity") else None
            if ent is not None and getattr(ent, "is_battle_event", False):
                cur_av = float(getattr(sim, "current_av", 0.0) or 0.0)
                be_aid = int(getattr(ent, "avatar_id", 0) or 0)
                for idx, (b_av, b_id, b_sid, b_tgt) in enumerate(meta.battle_event_actions):
                    if idx in used_be_action_indices:
                        continue
                    if b_id == be_aid and abs(cur_av - b_av) <= 0.25:
                        used_be_action_indices.add(idx)
                        kind_map = {1: ActionKind.BASIC, 2: ActionKind.SKILL, 3: ActionKind.ULTIMATE}
                        chosen_kind = kind_map.get(b_sid % 100, ActionKind.BASIC)
                        chosen_tgts = (b_tgt,) if b_tgt else ()
                        return chosen_kind, chosen_tgts
            if callable(prev_insert_dec):
                return prev_insert_dec(actor_name)
            return None, None

        sim.insert_action_decision_provider = _insert_action_decision_provider


def attach_v2_rng_truth_providers(sim: Any, meta: LogMetadata) -> None:
    """基于 V2 OnModifierAdd/OnModifierStack/OnModifierResist 挂载零猜测真值 RNG 提供器。"""
    if not meta.v2_has_modifier_stream:
        return

    state = getattr(sim, "_v2_rng_truth_state", None)
    if not isinstance(state, dict):
        state = {"used_mods": set(), "used_timeline": set()}
        setattr(sim, "_v2_rng_truth_state", state)
    used_mods: Set[int] = state["used_mods"]
    used_timeline: Set[int] = state.setdefault("used_timeline", set())

    def _cur_av() -> float:
        return round(float(getattr(sim, "current_av", 0.0) or 0.0), 2)

    def _consume_v2_mod(av: float, caster_name: str, target_name: str, mod_name: str) -> bool:
        for idx, (m_av, m_caster, m_owner, m_name, _layer, _is_stack, _flags) in enumerate(meta.v2_modifier_events):
            if idx in used_mods:
                continue
            if abs(m_av - av) <= 0.25 and m_owner == target_name and m_name == mod_name:
                if not m_caster or not caster_name or m_caster == caster_name:
                    used_mods.add(idx)
                    return True
        return False

    def _get_mod_behavior_flags(mod_name: str, ability_name: str = "") -> Set[str]:
        rt_inst = getattr(sim, "vm_runtime", None)
        if rt_inst is None:
            return set()
        base_ab = ability_name.split(":", 1)[0] if ":" in ability_name else ""
        flags: Set[str] = set()
        me_inst = getattr(rt_inst, "modifier_engine", None)
        if me_inst is not None and hasattr(me_inst, "_lookup_modifier_config"):
            cfg = me_inst._lookup_modifier_config(mod_name, base_ab)
            if isinstance(cfg, Mapping):
                flags.update(str(f) for f in (cfg.get("BehaviorFlagList") or ()) if f)
        loader = getattr(rt_inst, "loader", None)
        if not flags and loader is not None:
            if base_ab and hasattr(loader, "get_ability"):
                ab_doc = loader.get_ability(base_ab)
                if isinstance(ab_doc, Mapping):
                    mcfg = (ab_doc.get("Modifiers") or {}).get(mod_name)
                    if isinstance(mcfg, Mapping):
                        flags.update(str(f) for f in (mcfg.get("BehaviorFlagList") or ()) if f)
            if not flags and hasattr(loader, "get_global_modifier"):
                gm = loader.get_global_modifier(mod_name)
                if isinstance(gm, Mapping):
                    flags.update(str(f) for f in (gm.get("BehaviorFlagList") or ()) if f)
            if not flags and hasattr(loader, "get_inner_modifier"):
                inner = loader.get_inner_modifier(mod_name)
                if inner and isinstance(inner[2], Mapping):
                    flags.update(str(f) for f in (inner[2].get("BehaviorFlagList") or ()) if f)
        return flags

    def _resist_matches_mods(r_flags: Tuple[str, ...], hint_mods: Tuple[str, ...], ability_name: str) -> bool:
        if not r_flags:
            return True
        r_set = set(r_flags)
        for mn in hint_mods:
            m_flags = _get_mod_behavior_flags(mn, ability_name)
            if m_flags and (r_set <= m_flags or m_flags <= r_set):
                return True
        return False

    def _consume_v2_mod_outcome(
        av: float,
        caster_name: str,
        target_name: str,
        hint_mods: Tuple[str, ...],
        ability_name: str = "",
    ) -> bool:
        timeline = getattr(meta, "v2_modifier_timeline", ())
        if timeline:
            want = set(hint_mods)
            for idx, (_seq, m_av, m_kind, m_caster, m_owner, m_name, _m_layer, m_flags) in enumerate(timeline):
                if idx in used_timeline:
                    continue
                if abs(m_av - av) > 0.25 or m_owner != target_name:
                    continue
                if m_caster and caster_name and m_caster != caster_name:
                    continue
                if m_kind == "ADD" and m_name in want:
                    used_timeline.add(idx)
                    _consume_v2_mod(av, caster_name, target_name, m_name)
                    return True
                if m_kind == "RESIST" and _resist_matches_mods(m_flags, hint_mods, ability_name):
                    used_timeline.add(idx)
                    return False
            return False
        return any(_consume_v2_mod(av, caster_name, target_name, mn) for mn in hint_mods)

    def _peek_v2_mod_layer_bonus(
        av: float,
        caster_name: str,
        target_name: str,
        mod_names: Tuple[str, ...],
        key_hash: int,
        loop_ctx: Any,
        ability_name: str = "",
    ) -> Optional[bool]:
        timeline = getattr(meta, "v2_modifier_timeline", ())
        if not timeline or not target_name or not mod_names:
            return None
        rt_inst = getattr(sim, "vm_runtime", None)
        if rt_inst is None:
            return None
        want = set(mod_names)
        for idx, (_seq, m_av, m_kind, m_caster, m_owner, m_name, m_layer, m_flags) in enumerate(timeline):
            if idx in used_timeline:
                continue
            if abs(m_av - av) > 0.25 or m_owner != target_name:
                continue
            if m_caster and caster_name and m_caster != caster_name:
                continue
            if m_kind == "ADD" and m_name in want:
                if m_layer <= 0:
                    return None
                cur_planned_add = int(
                    round(
                        rt_inst.resolve_hash(
                            caster_name,
                            key_hash,
                            ability_name=getattr(loop_ctx, "ability_name", ability_name),
                            local_ctx=loop_ctx,
                        )
                    )
                )
                cur_mod_layer = sum(
                    int(getattr(m, "layer", 0) or 0)
                    for m in rt_inst.modifier_engine.get_modifiers(target_name, m_name)
                )
                return cur_planned_add < (m_layer - cur_mod_layer)
            if m_kind == "RESIST" and _resist_matches_mods(m_flags, mod_names, ability_name):
                return False
        return None

    def _install(attr_name: str, wrapper_fn: Any) -> Any:
        prev = getattr(sim, attr_name, None)
        if getattr(prev, "_is_v2_truth_wrapper", False):
            return None
        setattr(wrapper_fn, "_is_v2_truth_wrapper", True)
        setattr(sim, attr_name, wrapper_fn)
        return prev

    if getattr(meta, "v2_modifier_timeline", ()):
        def _v2_mod_applied_cb(caster_name: str, owner_name: str, mod_name: str) -> None:
            av = _cur_av()
            for idx, (_seq, m_av, m_kind, m_caster, m_owner, m_name, _m_layer, _m_flags) in enumerate(meta.v2_modifier_timeline):
                if idx in used_timeline:
                    continue
                if m_kind == "ADD" and abs(m_av - av) <= 0.25 and m_owner == owner_name and m_name == mod_name:
                    if not m_caster or not caster_name or m_caster == caster_name:
                        used_timeline.add(idx)
                        return

        _install("v2_mod_applied_cb", _v2_mod_applied_cb)

    prev_rc_tgt = getattr(sim, "random_config_target_provider", None)
    if not getattr(prev_rc_tgt, "_is_v2_truth_wrapper", False):

        def _v2_randcfg_target_provider(
            caster_id: str,
            target_id: str,
            ability_name: str,
            n_branches: int,
            weights: Sequence[float],
        ) -> Optional[int]:
            av = _cur_av()
            branch_mods = getattr(sim, "_pending_randcfg_branch_mods", None)
            if isinstance(branch_mods, tuple) and len(branch_mods) == n_branches:
                bsets = [set(bm) for bm in branch_mods]
                non_empty = [frozenset(s) for s in bsets if s]
                if len(non_empty) >= 2 and len(set(non_empty)) >= 2:
                    owner_of_mod: Dict[str, List[int]] = {}
                    for bi, s in enumerate(bsets):
                        for mn in s:
                            owner_of_mod.setdefault(mn, []).append(bi)
                    fallback_branch: Optional[int] = None
                    fallback_mod_idx: Optional[int] = None
                    timeline = getattr(meta, "v2_modifier_timeline", ())
                    if timeline:
                        for t_idx, (
                            _seq,
                            m_av,
                            m_kind,
                            m_caster,
                            m_owner,
                            m_name,
                            _m_layer,
                            m_flags,
                        ) in enumerate(timeline):
                            if t_idx in used_timeline or abs(m_av - av) > 0.25:
                                continue
                            if target_id and m_owner != target_id:
                                continue
                            if caster_id and m_caster and m_caster != caster_id:
                                continue
                            if m_kind == "ADD":
                                branches = owner_of_mod.get(m_name)
                                if not branches:
                                    continue
                                if len(branches) == 1:
                                    return branches[0]
                                if fallback_branch is None:
                                    fallback_branch = branches[0]
                            elif m_kind == "RESIST" and fallback_branch is None:
                                res_branches = [
                                    bi
                                    for bi, bm in enumerate(branch_mods)
                                    if bm and _resist_matches_mods(m_flags, bm, ability_name)
                                ]
                                if len(res_branches) == 1:
                                    fallback_branch = res_branches[0]
                        if fallback_branch is not None:
                            return fallback_branch
                        if caster_id:
                            for t_idx, (
                                _seq,
                                m_av,
                                m_kind,
                                m_caster,
                                m_owner,
                                m_name,
                                _m_layer,
                                m_flags,
                            ) in enumerate(timeline):
                                if t_idx in used_timeline or abs(m_av - av) > 0.25:
                                    continue
                                if m_caster != caster_id:
                                    continue
                                if m_kind == "ADD":
                                    branches = owner_of_mod.get(m_name)
                                    if not branches:
                                        continue
                                    if len(branches) == 1:
                                        return branches[0]
                                    if fallback_branch is None:
                                        fallback_branch = branches[0]
                                elif m_kind == "RESIST" and fallback_branch is None:
                                    res_branches = [
                                        bi
                                        for bi, bm in enumerate(branch_mods)
                                        if bm and _resist_matches_mods(m_flags, bm, ability_name)
                                    ]
                                    if len(res_branches) == 1:
                                        fallback_branch = res_branches[0]
                            if fallback_branch is not None:
                                return fallback_branch
                    else:
                        for m_idx, (m_av, m_caster, m_owner, m_name, _ly, _st, _fl) in enumerate(
                            meta.v2_modifier_events
                        ):
                            if m_idx in used_mods or abs(m_av - av) > 0.25:
                                continue
                            if target_id and m_owner != target_id:
                                continue
                            if caster_id and m_caster and m_caster != caster_id:
                                continue
                            branches = owner_of_mod.get(m_name)
                            if not branches:
                                continue
                            if len(branches) == 1:
                                used_mods.add(m_idx)
                                return branches[0]
                            if fallback_mod_idx is None:
                                fallback_mod_idx = m_idx
                                fallback_branch = branches[0]
                        if fallback_mod_idx is not None and fallback_branch is not None:
                            used_mods.add(fallback_mod_idx)
                            return fallback_branch
                    if getattr(sim, "vm_runtime", None) is None:
                        is_observable = [bool(s) for s in bsets]
                    else:
                        is_observable = [
                            any(bool(_get_mod_behavior_flags(mn, ability_name)) for mn in s)
                            for s in bsets
                        ]
                    candidates = [bi for bi in range(n_branches) if not is_observable[bi]]
                    if any(is_observable):
                        if len(candidates) == 1:
                            return candidates[0]
                        if len(candidates) >= 2:
                            branch_has_delay = getattr(sim, "_pending_randcfg_branch_has_delay", None)
                            if isinstance(branch_has_delay, tuple) and len(branch_has_delay) == n_branches:
                                delay_cands = [bi for bi in candidates if branch_has_delay[bi]]
                                non_delay_cands = [bi for bi in candidates if not branch_has_delay[bi]]
                                if delay_cands and non_delay_cands:
                                    has_adv = any(
                                        abs(a_av - av) <= 0.25
                                        for a_av in getattr(meta, "v2_enemy_advance_avs", ())
                                    )
                                    if has_adv and len(delay_cands) == 1:
                                        return delay_cands[0]
                                    if not has_adv and len(non_delay_cands) == 1:
                                        return non_delay_cands[0]
            return (
                prev_rc_tgt(caster_id, target_id, ability_name, n_branches, weights)
                if callable(prev_rc_tgt)
                else None
            )

        _install("random_config_target_provider", _v2_randcfg_target_provider)

    prev_chance_tgt = getattr(sim, "random_chance_target_provider", None)
    if not getattr(prev_chance_tgt, "_is_v2_truth_wrapper", False):

        def _v2_chance_target_provider(
            caster_id: str,
            target_id: str,
            ability_name: str,
            chance: float,
        ) -> Optional[bool]:
            av = _cur_av()
            layer_hint = getattr(sim, "_pending_layer_bonus_hint", None)
            if (
                ":" not in ability_name
                and isinstance(layer_hint, tuple)
                and len(layer_hint) == 3
                and target_id
            ):
                lh_mods, lh_hash, lh_ctx = layer_hint
                lb_res = _peek_v2_mod_layer_bonus(av, caster_id, target_id, lh_mods, lh_hash, lh_ctx, ability_name)
                if lb_res is not None:
                    return lb_res
            hint_mods: Tuple[str, ...] = (
                (ability_name.split(":", 1)[1],)
                if ":" in ability_name
                else tuple(getattr(sim, "_pending_chance_hint_mods", ()) or ())
            )
            if hint_mods and target_id:
                tgt_ent = sim.get_entity(target_id) if hasattr(sim, "get_entity") else None
                cst_ent = (
                    sim.get_entity(caster_id)
                    if (caster_id and hasattr(sim, "get_entity"))
                    else None
                )
                is_cross_or_enemy = (
                    tgt_ent is not None and bool(getattr(tgt_ent, "is_enemy", False))
                ) or (
                    tgt_ent is not None
                    and cst_ent is not None
                    and bool(getattr(tgt_ent, "is_enemy", False)) != bool(getattr(cst_ent, "is_enemy", False))
                )
                if is_cross_or_enemy:
                    return _consume_v2_mod_outcome(av, caster_id, target_id, hint_mods, ability_name)
            return (
                prev_chance_tgt(caster_id, target_id, ability_name, chance)
                if callable(prev_chance_tgt)
                else None
            )

        _install("random_chance_target_provider", _v2_chance_target_provider)
