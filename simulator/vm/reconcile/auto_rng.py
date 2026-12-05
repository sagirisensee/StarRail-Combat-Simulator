# coding: utf-8
"""全自动 RNG 先知插件挂载器（敌方受击/扩散目标、忆灵差额反推、阿哈弹射、风行再动）。"""

from __future__ import annotations

from typing import Any, Dict, List, Mapping, Optional, Sequence, Set, Tuple

from simulator.vm.reconcile.models import (
    AmbiguousMemospriteSlot,
    EnemyHitRecord,
    InferredMemospriteHit,
    LogMetadata,
    SKIP_SENTINEL,
)


def _is_memosprite(ent: Any) -> bool:
    return bool(getattr(ent, "is_memosprite", False))


def attach_retarget_shuffle_provider(
    sim: Any,
    meta: LogMetadata,
    *,
    memosprite_overrides: Optional[Dict[Tuple[float, int, str], Tuple[str, ...]]] = None,
    ambiguous_out: Optional[List[AmbiguousMemospriteSlot]] = None,
) -> None:
    """为 ByRandom=True 的全目标 Retarget（如超击破模板）挂载实机死亡序 / 开局入栈序重排先知。"""
    overrides = memosprite_overrides or {}
    shuf_seq = [0]
    recorded_keys: Set[Tuple[float, int, str]] = set()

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
        # 开局进战秘技阶段（av=0.00，早于 OnBattleBegin 日志流）无死亡序记录，登记正/逆序歧义槽由下游站位自动确认
        if cur_av <= 0.05 and len(candidates) >= 2:
            living_cnt = sum(
                1
                for nm in candidates
                if (e := sim.get_entity(nm)) is not None and float(getattr(e, "current_hp", 0.0) or 0.0) > 0.0
            )
            if living_cnt >= 2:
                seq_i = shuf_seq[0]
                shuf_seq[0] += 1
                ov_key = (0.0, seq_i, "retarget_shuffle")
                if ov_key in overrides:
                    if overrides[ov_key] == ("reverse",):
                        return list(reversed(candidates))
                    return None
                if ambiguous_out is not None and ov_key not in recorded_keys:
                    recorded_keys.add(ov_key)
                    ambiguous_out.append(
                        AmbiguousMemospriteSlot(
                            key=ov_key,
                            av=0.0,
                            enemy_uid=seq_i,
                            kind="retarget_shuffle",
                            candidates=[("forward",), ("reverse",)],
                            default_choice=("forward",),
                        )
                    )
        return None

    sim.retarget_shuffle_provider = _retarget_shuffle_provider


def attach_auto_rng_plugin(
    sim: Any,
    meta: LogMetadata,
    *,
    memosprite_overrides: Optional[Dict[Tuple[float, int, str], Tuple[str, ...]]] = None,
    aha_dmg_overrides: Optional[Dict[Tuple[int, str], float]] = None,
    ambiguous_out: Optional[List[AmbiguousMemospriteSlot]] = None,
    inferred_out: Optional[List[InferredMemospriteHit]] = None,
) -> None:
    """挂载全自动 RNG 先知（敌方 UID 映射、辅助拉条、风行再动、阿哈弹射、差额忆灵反推与跳过回合判别）。"""
    overrides = memosprite_overrides or {}
    aha_overrides = aha_dmg_overrides or {}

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

    # 3. 敌方非攻击/跳过回合判定（自动从无掉血/无回能/无被动奶的敌方回合提取 + 二次确认锁定的 SKIP_SENTINEL）
    skip_av_names: Set[Tuple[float, str]] = set()
    for h in meta.enemy_hits:
        ename = meta.enemy_uid_map.get(h.enemy_uid, "")
        if (
            ename
            and not h.had_hp_drop
            and not h.sp_gain_counts
            and not h.had_passive_heal
            and not h.v2_hit_targets
            and not h.v2_selected_target
        ):
            skip_av_names.add((h.av, ename))
    for (ov_av, ov_uid, ov_kind), ov_val in overrides.items():
        if ov_kind == "primary" and ov_val == (SKIP_SENTINEL,):
            ename = meta.enemy_uid_map.get(ov_uid, "")
            skip_av_names.add((ov_av, ename))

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

    # 3.5. 自动减速 Debuff 命中判定（狂兽的胚芽等，依据敌方回合内 Speed 下降直接还原 + V2 OnModifierResist / OnModifierAdd 精确判定）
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
            if meta.v2_has_modifier_stream:
                return _has_v2_mod_event(
                    attacker,
                    target,
                    ("MCommon_Slow", "BeastSprout_Slow"),
                    av,
                )
            tname = str(getattr(target, "name", "") or "")
            return any(abs(av - s_av) < 0.25 and s_name == tname for s_av, s_name in meta.slow_hits)
        if key == "Quantum_Entanglement":
            tname = str(getattr(target, "name", "") or "")
            return not any(abs(av - q_av) < 0.25 and q_name == tname for q_av, q_name in meta.quantum_entangle_resists)
        return True

    sim.debuff_hit_provider = _debuff_hit_provider

    def _enemy_debuff_hit_provider(caster: Any, target: Any, mod_name: str, chance: float) -> Optional[bool]:
        av = float(getattr(sim, "current_av", 0.0) or 0.0)
        if _has_v2_modifier_resist(caster, target, av):
            return False
        if meta.v2_has_modifier_stream:
            return _has_v2_mod_event(caster, target, (mod_name,), av)
        if mod_name == "MMonster_W5_AsatPramad_00_Shake":
            t_uid = int(getattr(target, "avatar_id", 0) or 0)
            if t_uid:
                return any(
                    abs(av - h_av) < 0.25 and h_uid == t_uid and h_mod == mod_name
                    for h_av, h_uid, h_mod in getattr(meta, "enemy_debuff_hits", ())
                )
        return None

    sim.enemy_debuff_hit_provider = _enemy_debuff_hit_provider

    def _card_buff_selection_provider(caster_id: str, candidates: List[Dict[str, Any]], ctx: Any) -> Optional[int]:
        av = float(getattr(sim, "current_av", 0.0) or 0.0)
        has_neutral_turn = any(abs(a - av) <= 0.5 for a in getattr(meta, "neutral_turn_avs", ()))
        has_enemy_shield = any(abs(a - av) <= 0.5 for a in getattr(meta, "enemy_shield_avs", ()))
        has_player_shield = any(abs(a - av) <= 0.5 for a in getattr(meta, "player_shield_avs", ()))
        has_shake_aoe = any(abs(a - av) <= 0.5 for a in getattr(meta, "shake_aoe_avs", ()))

        def _is_dark_eliminated(c: Dict[str, Any]) -> bool:
            d_id = int(c.get("dark_buff_id", 0) or 0)
            if d_id == 700028 and has_enemy_shield:
                return True
            if d_id == 700030 and has_shake_aoe:
                return True
            return False

        def _is_light_confirmed(c: Dict[str, Any]) -> bool:
            l_id = int(c.get("light_buff_id", 0) or 0)
            if l_id == 700027 and has_player_shield:
                return True
            return False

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

    # 4. 自动阿哈回合处理器（优先消费 OnRngChoice.AHA_TURN，其次由实时 BattleEvent 伤害与状态变化推导）
    v2_aha_turns = [r for r in meta.v2_rng_choices if str(r.get("kind") or "") == "AHA_TURN"]
    if v2_aha_turns:
        triggered_v2_aha: Set[int] = set()

        def _v2_aha_handler(director: Any) -> None:
            director.suppress_aha_sprout_advance = True
            av = float(getattr(sim, "current_av", 0.0))
            for idx, rec in enumerate(v2_aha_turns):
                if idx in triggered_v2_aha:
                    continue
                if av >= float(rec["av"]) - 1e-6:
                    triggered_v2_aha.add(idx)
                    if hasattr(sim, "_action_seq"):
                        sim._action_seq += 1
                    for item in rec.get("enemy_damages") or ():
                        ename, tot_d, is_lethal = str(item[0]), float(item[1]), bool(item[2])
                        if (idx, ename) in aha_overrides:
                            tot_d = aha_overrides[(idx, ename)]
                        eff_d = (tot_d + 10000.0) if is_lethal else tot_d
                        if hasattr(director, "apply_aha_hp_damage"):
                            director.apply_aha_hp_damage(ename, eff_d)
                    for aname in rec.get("ally_chip_hits") or ():
                        if hasattr(director, "apply_aha_ally_chip_hit"):
                            director.apply_aha_ally_chip_hit(str(aname))
                    if hasattr(director, "flush_ally_talent_heals"):
                        director.flush_ally_talent_heals()

        sim.aha_special_handler = _v2_aha_handler
        sim.aha_interrupt_avs = [float(r["av"]) for r in v2_aha_turns]
    elif meta.aha_turns:
        triggered_aha: Set[int] = set()

        def _auto_aha_handler(director: Any) -> None:
            director.suppress_aha_sprout_advance = True
            av = float(getattr(sim, "current_av", 0.0))
            for idx, rec in enumerate(meta.aha_turns):
                if idx in triggered_aha:
                    continue
                if av >= rec.av - 1e-6:
                    triggered_aha.add(idx)
                    if hasattr(sim, "_action_seq"):
                        sim._action_seq += 1
                    # 直接按实机日志记录的敌方扣血总量施加（优先 V2 BattleEvent 伤害，其次状态扣血解析）
                    dmg_by_enemy: Dict[str, float] = {}
                    lethal_names: Set[str] = {
                        meta.enemy_uid_map.get(u, str(u)) for u in rec.lethal_enemy_uids
                    }
                    v2_dmgs = meta.v2_aha_damages.get(round(rec.av, 2))
                    if v2_dmgs:
                        for ename, dmg in v2_dmgs:
                            dmg_by_enemy[ename] = dmg_by_enemy.get(ename, 0.0) + float(dmg)
                    else:
                        for euid, dmg in rec.enemy_damages:
                            ename = meta.enemy_uid_map.get(euid)
                            if not ename:
                                continue
                            dmg_by_enemy[ename] = dmg_by_enemy.get(ename, 0.0) + float(dmg)

                    for ename, tot_d in dmg_by_enemy.items():
                        if (idx, ename) in aha_overrides:
                            tot_d = aha_overrides[(idx, ename)]
                        eff_d = (tot_d + 10000.0) if ename in lethal_names else tot_d
                        if hasattr(director, "apply_aha_hp_damage"):
                            director.apply_aha_hp_damage(ename, eff_d)
                    for owner, sp_cnt in rec.ally_sp_gain_counts.items():
                        hp_cnt = rec.ally_chip_hits.count(owner)
                        extra_memo_chips = max(0, sp_cnt - hp_cnt)
                        for _ in range(extra_memo_chips):
                            living_memos = [
                                e for e in getattr(sim, "entities", ())
                                if getattr(e, "is_memosprite", False)
                                and getattr(e, "current_hp", 0.0) > 0
                            ]
                            m_ent = next(
                                (
                                    e for e in living_memos
                                    if owner in (
                                        getattr(e, "master_name", None),
                                        getattr(e, "summoner_name", None),
                                        getattr(e, "owner_name", None),
                                    )
                                ),
                                living_memos[0] if len(living_memos) == 1 else None,
                            )
                            if m_ent is not None and hasattr(director, "apply_aha_ally_chip_hit"):
                                director.apply_aha_ally_chip_hit(m_ent.name)
                    for aname in rec.ally_chip_hits:
                        if hasattr(director, "apply_aha_ally_chip_hit"):
                            director.apply_aha_ally_chip_hit(aname)
                    if hasattr(director, "flush_ally_talent_heals"):
                        director.flush_ally_talent_heals()

        sim.aha_special_handler = _auto_aha_handler
        sim.aha_interrupt_avs = [a.av for a in meta.aha_turns]

    # 5. 受击目标 & 扩散目标（含差额反推 + 被动奶 O(1) + 辅助单点目标）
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
    recorded_ambig_keys: Set[Tuple[float, int, str]] = set()
    recorded_inf_keys: Set[Tuple[float, int, str]] = set()

    def _find_ally(living: List[Any], name: str) -> Optional[Any]:
        for ent in living:
            if getattr(ent, "name", None) == name:
                return ent
        return None

    def _living_memosprites(living: List[Any]) -> List[Any]:
        return [e for e in living if _is_memosprite(e)]

    def _match_av_key(av: float) -> Optional[float]:
        key = round(av, 2)
        for cand_av in recs_by_av:
            if abs(cand_av - key) <= 0.05:
                return cand_av
        return None

    def _record_inf(av: float, uid: int, kind: str, targets: Tuple[str, ...], source: str) -> None:
        if inferred_out is None:
            return
        k = (av, uid, kind)
        if k not in recorded_inf_keys:
            recorded_inf_keys.add(k)
            inferred_out.append(InferredMemospriteHit(av=av, enemy_uid=uid, kind=kind, targets=targets, source=source))

    def _record_ambig(
        av: float,
        uid: int,
        kind: str,
        candidates: List[Tuple[str, ...]],
        default_choice: Tuple[str, ...],
    ) -> None:
        if ambiguous_out is None or len(candidates) <= 1:
            return
        k = (av, uid, kind)
        if k not in recorded_ambig_keys:
            recorded_ambig_keys.add(k)
            ambiguous_out.append(
                AmbiguousMemospriteSlot(
                    key=k,
                    av=av,
                    enemy_uid=uid,
                    kind=kind,
                    candidates=candidates,
                    default_choice=default_choice,
                )
            )

    def _pick_memosprite_by_passive_signal(
        rec: EnemyHitRecord,
        memos: List[Any],
        kind: str,
    ) -> Optional[Any]:
        if not memos:
            return None
        ov_key = (rec.av, rec.enemy_uid, kind)
        if ov_key in overrides:
            chosen_names = overrides[ov_key]
            if chosen_names and chosen_names != (SKIP_SENTINEL,):
                ent = _find_ally(memos, chosen_names[0])
                if ent is not None:
                    _record_inf(rec.av, rec.enemy_uid, kind, (ent.name,), "second_pass_confirmed")
                    return ent

        if rec.first_memo_owner:
            for m in memos:
                if rec.first_memo_owner in (
                    getattr(m, "master_name", None),
                    getattr(m, "summoner_name", None),
                    getattr(m, "owner_name", None),
                ):
                    _record_inf(rec.av, rec.enemy_uid, kind, (m.name,), "passive_heal_o1")
                    return m

        non_ica = [m for m in memos if m.name != "小伊卡"]
        ica = _find_ally(memos, "小伊卡")

        if rec.had_passive_heal and non_ica:
            chosen = non_ica[0]
            _record_inf(rec.av, rec.enemy_uid, kind, (chosen.name,), "passive_heal_o1")
            if len(non_ica) > 1:
                _record_ambig(rec.av, rec.enemy_uid, kind, [(m.name,) for m in non_ica], (chosen.name,))
            return chosen

        if not rec.had_passive_heal and ica is not None:
            _record_inf(rec.av, rec.enemy_uid, kind, (ica.name,), "passive_heal_o1")
            # 0 角色掉血 + 0 被动奶：可能是“打中小伊卡”，也可能是“敌方非攻击/增益回合(SKIP)”
            cands: List[Tuple[str, ...]] = [(ica.name,)]
            if kind == "primary":
                cands.append((SKIP_SENTINEL,))
            for m in non_ica:
                cands.append((m.name,))
            _record_ambig(rec.av, rec.enemy_uid, kind, cands, (ica.name,))
            return ica

        chosen = memos[0]
        _record_inf(rec.av, rec.enemy_uid, kind, (chosen.name,), "deficit_single")
        cands = [(m.name,) for m in memos]
        if kind == "primary" and not rec.had_passive_heal:
            cands.append((SKIP_SENTINEL,))
        if len(cands) > 1:
            _record_ambig(rec.av, rec.enemy_uid, kind, cands, (chosen.name,))
        return chosen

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
                    if not sr.hit_allies and (sr.first_memo_owner or sr.sp_gain_counts or sr.v2_hit_targets)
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
                _record_inf(active_rec.av, active_rec.enemy_uid, "primary", (m_first.name,), "passive_heal_o1")
                return m_first

        hit_seq: List[str] = []
        for nm in active_rec.hit_allies:
            hit_seq.extend([nm] * max(1, active_rec.hit_counts.get(nm, 1)))

        seq_idx = eff_hit_idx - 1 if (active_rec.first_memo_owner and eff_hit_idx > 0) else eff_hit_idx
        if 0 <= seq_idx < len(hit_seq):
            cand_name = hit_seq[seq_idx]
            if (
                hit_idx == 0
                and bool(getattr(sim, "_current_enemy_skill_is_blast", False))
                and not active_rec.first_memo_owner
            ):
                # 扩散技能（如翼蛇形 Skill02 先飞相邻再打主目标）可能先记录相邻角色掉血；用原队伍站位邻接反推唯一主目标
                slot_avatars = [
                    e.name
                    for e in getattr(sim, "entities", ())
                    if not getattr(e, "is_enemy", False)
                    and not getattr(e, "is_countdown", False)
                    and not _is_memosprite(e)
                ]
                living_av_names = [e.name for e in living if not _is_memosprite(e)]
                hit_av_set = {nm for nm in hit_seq if nm in slot_avatars}
                # 离场(Departed)角色仍在站位中，可能记录受击信号；已阵亡且不在 hit_seq 中的角色不参与扩散命中集
                active_slots = set(living_av_names) | hit_av_set
                # 若存在未记录 CurrentHP 掉落但已产生受击回能的目标（如忆灵/未扣血角色），hit_av_set 不完整，不可用于邻接反推
                sp_outside_hits = set(active_rec.sp_gain_counts) - hit_av_set
                if (
                    not sp_outside_hits
                    and len(hit_av_set) >= 2
                    and cand_name in hit_av_set
                    and len(slot_avatars) >= 3
                ):
                    def _blast_cover(nm: str) -> Set[str]:
                        idx_p = slot_avatars.index(nm)
                        cov = {slot_avatars[idx_p]}
                        if idx_p - 1 >= 0 and slot_avatars[idx_p - 1] in active_slots:
                            cov.add(slot_avatars[idx_p - 1])
                        if idx_p + 1 < len(slot_avatars) and slot_avatars[idx_p + 1] in active_slots:
                            cov.add(slot_avatars[idx_p + 1])
                        return cov

                    if _blast_cover(cand_name) != hit_av_set:
                        valid = [nm for nm in sorted(hit_av_set) if _blast_cover(nm) == hit_av_set]
                        if len(valid) == 1:
                            cand_name = valid[0]
                elif (
                    not sp_outside_hits
                    and len(hit_av_set) == 1
                    and cand_name in hit_av_set
                    and len(slot_avatars) >= 3
                    and cand_name == slot_avatars[-1]
                    and slot_avatars[-2] in active_slots
                    and active_rec.sp_gain_counts.get(cand_name, 0) >= 2
                ):
                    # 扩散技能仅命中末位本体角色（其左侧存活队友未被波及）且该角色受击回能 >= 2 次，必为右侧忆灵作主目标
                    m_cand = next(
                        (
                            e for e in living
                            if _is_memosprite(e)
                            and cand_name in (
                                getattr(e, "master_name", None),
                                getattr(e, "summoner_name", None),
                                getattr(e, "owner_name", None),
                            )
                        ),
                        None,
                    )
                    if m_cand is not None:
                        return m_cand
            return _find_ally(living, cand_name)

        if hit_idx == 0 and not active_rec.had_hp_drop and active_rec.sp_gain_counts:
            memo_owner = next(iter(active_rec.sp_gain_counts.keys()))
            m_sp = next(
                (
                    e for e in living
                    if _is_memosprite(e)
                    and memo_owner in (
                        getattr(e, "master_name", None),
                        getattr(e, "summoner_name", None),
                        getattr(e, "owner_name", None),
                    )
                ),
                None,
            )
            if m_sp is not None:
                _record_inf(active_rec.av, active_rec.enemy_uid, "primary", (m_sp.name,), "sp_gain_o1")
                return m_sp

        memos = _living_memosprites(living)
        if memos:
            kind = "primary" if hit_idx == 0 else "bounce"
            return _pick_memosprite_by_passive_signal(active_rec, memos, kind)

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

        extra_chars = list(rec.hit_allies)
        known_blasts: List[Any] = []
        for nm in extra_chars:
            ent = _find_ally(living, nm)
            if ent is not None and ent is not primary and ent not in known_blasts:
                known_blasts.append(ent)

        memos = _living_memosprites(living)
        if not memos:
            return known_blasts

        ov_key = (rec.av, rec.enemy_uid, "blast")
        if ov_key in overrides:
            extra_names = overrides[ov_key]
            out = list(known_blasts)
            matched_any = False
            for mname in extra_names:
                ment = _find_ally(memos, mname)
                if ment is not None and ment not in out and ment is not primary:
                    out.append(ment)
                    matched_any = True
            if not extra_names or matched_any:
                if extra_names:
                    _record_inf(rec.av, rec.enemy_uid, "blast", extra_names, "second_pass_confirmed")
                return out

        if rec.sp_gain_counts:
            if rec.first_memo_owner:
                sp_memo_owners = [
                    ow for ow, sp_c in rec.sp_gain_counts.items()
                    if ow != rec.first_memo_owner and (
                        (ow in rec.hit_allies and sp_c >= 2 * rec.hit_counts.get(ow, 0) > 0)
                        or (ow not in rec.hit_allies and sp_c > 0)
                    )
                ]
            else:
                sp_memo_owners = [
                    ow for ow, sp_c in rec.sp_gain_counts.items()
                    if (ow in rec.hit_allies and sp_c >= 2 * rec.hit_counts.get(ow, 0) > 0)
                    or (rec.had_hp_drop and rec.hit_allies and ow not in rec.hit_allies and sp_c > 0)
                ]
            if sp_memo_owners:
                sp_extra: List[Any] = []
                for ow in sp_memo_owners:
                    for m in memos:
                        if (
                            ow in (
                                getattr(m, "master_name", None),
                                getattr(m, "summoner_name", None),
                                getattr(m, "owner_name", None),
                            )
                            and m is not primary
                            and m not in known_blasts
                            and m not in sp_extra
                        ):
                            sp_extra.append(m)
                if sp_extra:
                    _record_inf(rec.av, rec.enemy_uid, "blast", tuple(m.name for m in sp_extra), "blast_adjacent")
                    return known_blasts + sp_extra
            if rec.first_memo_owner:
                return known_blasts

        if len(known_blasts) >= 2:
            return known_blasts

        adj_memos: List[Any] = []
        try:
            pidx = living.index(primary)
            for nb in (pidx - 1, pidx + 1):
                if 0 <= nb < len(living) and _is_memosprite(living[nb]):
                    adj_memos.append(living[nb])
        except ValueError:
            pass

        cand_memos = [m for m in memos if m is not primary and m not in known_blasts]
        if cand_memos:
            candidates: List[Tuple[str, ...]] = [()]
            for m in cand_memos:
                candidates.append((m.name,))
            default_extra = (adj_memos[0].name,) if adj_memos else ()
            _record_ambig(rec.av, rec.enemy_uid, "blast", candidates, default_extra)
            if default_extra:
                _record_inf(rec.av, rec.enemy_uid, "blast", default_extra, "blast_adjacent")
                return known_blasts + [adj_memos[0]]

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
        if len(candidates) > 1:
            av_key = round(av, 2)
            c_uid = enemy_name_to_uid.get(cname, 0)
            ov_key = (av_key, c_uid, "enemy_retarget")
            if ov_key in overrides and overrides[ov_key]:
                chosen_name = overrides[ov_key][0]
                for ent in candidates:
                    if getattr(ent, "name", "") == chosen_name:
                        return ent
            _record_ambig(
                av_key,
                c_uid,
                "enemy_retarget",
                [(getattr(c, "name", ""),) for c in candidates],
                (getattr(candidates[0], "name", ""),),
            )
        return None

    used_ally_retarget_indices: Set[int] = set()

    def _ally_retarget_provider(caster: Any, candidates: List[Any]) -> Optional[Any]:
        if len(candidates) > 1:
            cur_av = float(getattr(sim, "current_av", 0.0) or 0.0)
            av_key = round(cur_av, 2)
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
            ov_key = (av_key, c_uid, "ally_retarget")
            if ov_key in overrides and overrides[ov_key]:
                chosen_name = overrides[ov_key][0]
                for ent in candidates:
                    if getattr(ent, "name", "") == chosen_name:
                        return ent
            _record_ambig(
                av_key,
                c_uid,
                "ally_retarget",
                [(getattr(c, "name", ""),) for c in candidates],
                (getattr(candidates[0], "name", ""),),
            )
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
        attach_retarget_shuffle_provider(
            sim,
            meta,
            memosprite_overrides=overrides,
            ambiguous_out=ambiguous_out,
        )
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

    fs_seq: Dict[Tuple[float, int, str], int] = {}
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
        seq_key = (av_k, int(skill_id), caster_id)
        seq = fs_seq.get(seq_key, 0)
        fs_seq[seq_key] = seq + 1
        kind = f"friend_select:{caster_id}:{seq}"
        k = (av_k, int(skill_id), kind)
        if k in overrides:
            ov = overrides[k]
            if ov and ov[0] in candidates:
                return ov[0]
        if len(candidates) > 1:
            _record_ambig(av_k, int(skill_id), kind, [(c,) for c in candidates], (candidates[0],))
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
    """基于 V2 OnModifierAdd/OnModifierStack 与 OnRngChoice 挂载零猜测真值 RNG 提供器。"""
    if not (meta.v2_has_modifier_stream or meta.v2_rng_choices):
        return

    state = getattr(sim, "_v2_rng_truth_state", None)
    if not isinstance(state, dict):
        state = {"used_mods": set(), "used_rc": set(), "used_timeline": set()}
        setattr(sim, "_v2_rng_truth_state", state)
    used_mods: Set[int] = state["used_mods"]
    used_rc: Set[int] = state["used_rc"]
    used_timeline: Set[int] = state.setdefault("used_timeline", set())
    rc_kinds: Set[str] = {str(r.get("kind") or "") for r in meta.v2_rng_choices}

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

    def _consume_rng_choice(
        kinds: Tuple[str, ...],
        av: float,
        caster_id: str = "",
        target_id: str = "",
        ability_name: str = "",
    ) -> Optional[Mapping[str, Any]]:
        for idx, rec in enumerate(meta.v2_rng_choices):
            if idx in used_rc:
                continue
            if str(rec.get("kind") or "") not in kinds:
                continue
            if abs(float(rec.get("av") or 0.0) - av) > 0.25:
                continue
            r_caster = str(rec.get("caster") or rec.get("caster_id") or "")
            r_target = str(rec.get("target") or rec.get("target_id") or "")
            r_ab = str(rec.get("ability") or rec.get("ability_name") or "")
            if r_caster and caster_id and r_caster != caster_id:
                continue
            if r_target and target_id and r_target != target_id:
                continue
            if r_ab and ability_name and r_ab != ability_name:
                continue
            used_rc.add(idx)
            return rec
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

    if meta.v2_has_modifier_stream or "RANDCFG" in rc_kinds:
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
                rec = _consume_rng_choice(("RANDCFG",), av, caster_id, target_id, ability_name)
                if rec is not None:
                    val = int(rec.get("chosen_idx", rec.get("idx", -1)))
                    if 0 <= val < n_branches:
                        return val
                elif meta.v2_has_modifier_stream:
                    branch_mods = getattr(sim, "_pending_randcfg_branch_mods", None)
                    if isinstance(branch_mods, tuple) and len(branch_mods) == n_branches:
                        bsets = [set(bm) for bm in branch_mods]
                        non_empty = [frozenset(s) for s in bsets if s]
                        if len(non_empty) >= 2 and len(set(non_empty)) >= 2:
                            owner_of_mod: Dict[str, List[int]] = {}
                            for bi, s in enumerate(bsets):
                                for mn in s:
                                    owner_of_mod.setdefault(mn, []).append(bi)
                            fallback_match: Optional[Tuple[int, int]] = None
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
                                if fallback_match is None:
                                    fallback_match = (m_idx, branches[0])
                            if fallback_match is not None:
                                used_mods.add(fallback_match[0])
                                return fallback_match[1]
                            empty_branches = [bi for bi, s in enumerate(bsets) if not s]
                            if len(empty_branches) == 1 and len(non_empty) == n_branches - 1:
                                return empty_branches[0]
                return (
                    prev_rc_tgt(caster_id, target_id, ability_name, n_branches, weights)
                    if callable(prev_rc_tgt)
                    else None
                )

            _install("random_config_target_provider", _v2_randcfg_target_provider)

    if meta.v2_has_modifier_stream or "CHANCE" in rc_kinds or "MOD_CHANCE" in rc_kinds:
        prev_chance_tgt = getattr(sim, "random_chance_target_provider", None)
        if not getattr(prev_chance_tgt, "_is_v2_truth_wrapper", False):

            def _v2_chance_target_provider(
                caster_id: str,
                target_id: str,
                ability_name: str,
                chance: float,
            ) -> Optional[bool]:
                av = _cur_av()
                rec = _consume_rng_choice(("CHANCE", "MOD_CHANCE"), av, caster_id, target_id, ability_name)
                if rec is not None:
                    if "outcome" in rec:
                        return bool(rec["outcome"])
                    if "chosen" in rec:
                        return bool(rec["chosen"])
                    return bool(int(rec.get("chosen_idx", 1)))
                elif meta.v2_has_modifier_stream:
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

    if "RANDCFG_CASTER" in rc_kinds:
        prev_rc_c = getattr(sim, "random_config_provider", None)
        if not getattr(prev_rc_c, "_is_v2_truth_wrapper", False):

            def _v2_rc_caster(caster_id: str, ability_name: str, tlist: Sequence[Any], weights: Sequence[float]) -> Optional[int]:
                rec = _consume_rng_choice(("RANDCFG_CASTER",), _cur_av(), caster_id, "", ability_name)
                if rec is not None:
                    val = int(rec.get("chosen_idx", rec.get("idx", -1)))
                    if 0 <= val < len(tlist):
                        return val
                return prev_rc_c(caster_id, ability_name, tlist, weights) if callable(prev_rc_c) else None

            _install("random_config_provider", _v2_rc_caster)
    elif "RANDCFG" in rc_kinds:
        prev_rc_c = getattr(sim, "random_config_provider", None)
        if not getattr(prev_rc_c, "_is_v2_truth_wrapper", False):
            _install(
                "random_config_provider",
                lambda caster_id, ability_name, tlist, weights: None,
            )

    if "CHANCE_CASTER" in rc_kinds:
        prev_ch_c = getattr(sim, "random_chance_provider", None)
        if not getattr(prev_ch_c, "_is_v2_truth_wrapper", False):

            def _v2_ch_caster(caster_id: str, ability_name: str, chance: float) -> Optional[bool]:
                rec = _consume_rng_choice(("CHANCE_CASTER",), _cur_av(), caster_id, "", ability_name)
                if rec is not None:
                    return bool(rec.get("outcome", rec.get("chosen", True)))
                return prev_ch_c(caster_id, ability_name, chance) if callable(prev_ch_c) else None

            _install("random_chance_provider", _v2_ch_caster)
    elif "CHANCE" in rc_kinds:
        prev_ch_c = getattr(sim, "random_chance_provider", None)
        if not getattr(prev_ch_c, "_is_v2_truth_wrapper", False):
            _install(
                "random_chance_provider",
                lambda caster_id, ability_name, chance: None,
            )

    if "AD_CHANCE" in rc_kinds:
        prev_ad = getattr(sim, "action_delay_chance_provider", None)
        if not getattr(prev_ad, "_is_v2_truth_wrapper", False):

            def _v2_ad_chance(caster_id: str, target_id: str, succ_norm: float, fail_norm: float) -> Optional[bool]:
                rec = _consume_rng_choice(("AD_CHANCE",), _cur_av(), caster_id, target_id)
                if rec is not None:
                    val = rec.get("outcome", rec.get("chosen"))
                    return None if val is None else bool(val)
                return prev_ad(caster_id, target_id, succ_norm, fail_norm) if callable(prev_ad) else None

            _install("action_delay_chance_provider", _v2_ad_chance)

    if "ALLY_RT" in rc_kinds:
        prev_ally_rt = getattr(sim, "ally_retarget_provider", None)
        if not getattr(prev_ally_rt, "_is_v2_truth_wrapper", False):

            def _v2_ally_rt(caster: Any, candidates: List[Any]) -> Optional[Any]:
                if len(candidates) <= 1:
                    return candidates[0] if candidates else None
                cname = str(getattr(caster, "name", "") or "")
                rec = _consume_rng_choice(("ALLY_RT",), _cur_av(), cname)
                if rec is not None:
                    pname = str(rec.get("picked") or rec.get("target") or "")
                    if pname == "__NONE__":
                        return None
                    matched = next((e for e in candidates if getattr(e, "name", "") == pname), None)
                    if matched is not None:
                        return matched
                return prev_ally_rt(caster, candidates) if callable(prev_ally_rt) else None

            _install("ally_retarget_provider", _v2_ally_rt)

    if "ENEMY_RT" in rc_kinds:
        prev_enemy_rt = getattr(sim, "enemy_retarget_provider", None)
        if not getattr(prev_enemy_rt, "_is_v2_truth_wrapper", False):

            def _v2_enemy_rt(caster: Any, candidates: List[Any]) -> Optional[Any]:
                if len(candidates) <= 1:
                    return None
                cname = str(getattr(caster, "name", "") or "")
                rec = _consume_rng_choice(("ENEMY_RT",), _cur_av(), cname)
                if rec is not None:
                    pname = str(rec.get("picked") or rec.get("target") or "")
                    if pname == "__NONE__":
                        return None
                    matched = next((e for e in candidates if getattr(e, "name", "") == pname), None)
                    if matched is not None:
                        return matched
                return prev_enemy_rt(caster, candidates) if callable(prev_enemy_rt) else None

            _install("enemy_retarget_provider", _v2_enemy_rt)

    if "SHUFFLE" in rc_kinds:
        prev_shuf = getattr(sim, "retarget_shuffle_provider", None)
        if not getattr(prev_shuf, "_is_v2_truth_wrapper", False):

            def _v2_shuf(caster_id: str, candidates: List[str]) -> Optional[List[str]]:
                if len(candidates) <= 1:
                    return None
                rec = _consume_rng_choice(("SHUFFLE",), _cur_av(), caster_id)
                if rec is not None:
                    raw_order = rec.get("order") if "order" in rec else rec.get("targets")
                    if raw_order is None:
                        return None
                    cand_set = set(candidates)
                    ordered = [str(x) for x in raw_order if str(x) in cand_set]
                    for c in candidates:
                        if c not in ordered:
                            ordered.append(c)
                    return ordered
                return prev_shuf(caster_id, candidates) if callable(prev_shuf) else None

            _install("retarget_shuffle_provider", _v2_shuf)

    if "GLUTTONY" in rc_kinds:
        prev_glut = getattr(sim, "gluttony_target_provider", None)
        if not getattr(prev_glut, "_is_v2_truth_wrapper", False):

            def _v2_glut(name: str) -> bool:
                for rec in meta.v2_rng_choices:
                    if str(rec.get("kind") or "") != "GLUTTONY":
                        continue
                    tgts = rec.get("targets") or ()
                    if name in tgts or str(rec.get("target") or "") == name:
                        return True
                return bool(prev_glut(name)) if callable(prev_glut) else False

            _install("gluttony_target_provider", _v2_glut)

    if "DEATH_OWNER" in rc_kinds:
        prev_death = getattr(sim, "on_trigger_death_owner_provider", None)
        if not getattr(prev_death, "_is_v2_truth_wrapper", False):

            def _v2_death_owner(killer_id: str, dead_id: str) -> Optional[str]:
                rec = _consume_rng_choice(("DEATH_OWNER",), _cur_av(), str(killer_id or ""), str(dead_id or ""))
                if rec is not None:
                    picked = str(rec.get("picked") or rec.get("owner") or "")
                    if picked == "__NONE__":
                        return None
                    if picked:
                        return picked
                return prev_death(killer_id, dead_id) if callable(prev_death) else None

            _install("on_trigger_death_owner_provider", _v2_death_owner)

    if "CARD_BUFF" in rc_kinds:
        prev_cb = getattr(sim, "card_buff_selection_provider", None)
        if not getattr(prev_cb, "_is_v2_truth_wrapper", False):

            def _v2_card_buff(caster_id: str, candidates: List[Dict[str, Any]], ctx: Any) -> Optional[int]:
                rec = _consume_rng_choice(("CARD_BUFF",), _cur_av(), caster_id)
                if rec is not None:
                    raw_idx = rec.get("chosen_idx", rec.get("idx"))
                    return None if raw_idx is None else int(raw_idx)
                return prev_cb(caster_id, candidates, ctx) if callable(prev_cb) else None

            _install("card_buff_selection_provider", _v2_card_buff)

    if "FRIEND_SEL" in rc_kinds:
        prev_fs = getattr(sim, "friend_select_provider", None)
        if not getattr(prev_fs, "_is_v2_truth_wrapper", False):

            def _v2_friend_sel(caster_id: str, skill_id: int, candidates: List[str]) -> Optional[str]:
                if len(candidates) <= 1:
                    return candidates[0] if candidates else None
                rec = _consume_rng_choice(("FRIEND_SEL",), _cur_av(), caster_id, ability_name=str(skill_id))
                if rec is not None:
                    picked = str(rec.get("picked") or "")
                    if picked == "__NONE__":
                        return None
                    if picked in candidates:
                        return picked
                return prev_fs(caster_id, skill_id, candidates) if callable(prev_fs) else None

            _install("friend_select_provider", _v2_friend_sel)

    if "ENEMY_SKIP" in rc_kinds:
        prev_skip = getattr(sim, "enemy_attack_skip_provider", None)
        if not getattr(prev_skip, "_is_v2_truth_wrapper", False):

            def _v2_enemy_skip(attacker: Any, av: float) -> bool:
                aname = str(getattr(attacker, "name", "") or "")
                for idx, rec in enumerate(meta.v2_rng_choices):
                    if idx in used_rc or str(rec.get("kind") or "") != "ENEMY_SKIP":
                        continue
                    r_caster = str(rec.get("caster") or rec.get("caster_id") or "")
                    if abs(float(rec.get("av") or 0.0) - float(av)) < 0.05 and (
                        not r_caster or not aname or r_caster == aname
                    ):
                        used_rc.add(idx)
                        return bool(rec.get("outcome", True))
                return bool(prev_skip(attacker, av)) if callable(prev_skip) else False

            _install("enemy_attack_skip_provider", _v2_enemy_skip)

    if "WINDWALK" in rc_kinds:
        prev_ww = getattr(sim, "enemy_windwalk_provider", None)
        if not getattr(prev_ww, "_is_v2_truth_wrapper", False):

            def _v2_windwalk(eagle_name: str, generation: int, idx: int) -> Any:
                rec = _consume_rng_choice(("WINDWALK",), _cur_av(), str(eagle_name or ""))
                if rec is not None:
                    return rec.get("outcome", False)
                return prev_ww(eagle_name, generation, idx) if callable(prev_ww) else False

            _install("enemy_windwalk_provider", _v2_windwalk)

    if "DEBUFF_HIT" in rc_kinds:
        prev_dh = getattr(sim, "debuff_hit_provider", None)
        if not getattr(prev_dh, "_is_v2_truth_wrapper", False):

            def _v2_debuff_hit(attacker: Any, target: Any, key: str, av: float) -> bool:
                aname = str(getattr(attacker, "name", "") or "")
                tname = str(getattr(target, "name", "") or "")
                rec = _consume_rng_choice(("DEBUFF_HIT",), round(float(av), 2), aname, tname, str(key or ""))
                if rec is not None:
                    return bool(rec.get("outcome", True))
                return bool(prev_dh(attacker, target, key, av)) if callable(prev_dh) else True

            _install("debuff_hit_provider", _v2_debuff_hit)

    if "ENEMY_DEBUFF_HIT" in rc_kinds:
        prev_edh = getattr(sim, "enemy_debuff_hit_provider", None)
        if not getattr(prev_edh, "_is_v2_truth_wrapper", False):

            def _v2_enemy_debuff_hit(caster: Any, target: Any, mod_name: str, chance: float) -> Optional[bool]:
                cname = str(getattr(caster, "name", "") or "")
                tname = str(getattr(target, "name", "") or "")
                rec = _consume_rng_choice(("ENEMY_DEBUFF_HIT",), _cur_av(), cname, tname, str(mod_name or ""))
                if rec is not None:
                    out = rec.get("outcome")
                    return None if out is None else bool(out)
                return prev_edh(caster, target, mod_name, chance) if callable(prev_edh) else None

            _install("enemy_debuff_hit_provider", _v2_enemy_debuff_hit)
