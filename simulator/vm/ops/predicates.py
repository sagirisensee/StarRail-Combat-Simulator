# coding: utf-8
"""ConfigAbility VM Predicate 求值算子 Mixin（从 executor.py 拆分）。"""

from __future__ import annotations

import re
from typing import Any, Callable, Dict, Mapping, Optional

from ..expr import dotnet_hash
from ..stage_factory import normalize_element
from ..target_alias import ExecutionContext


_SKILL_TYPE_ALIASES = {"BPSkill": "Skill", "Skill": "Skill"}
_RANK_TO_NUM = {
    "Minion": 1,
    "MinionLv2": 2,
    "Elite": 3,
    "LittleBoss": 4,
    "BigBoss": 5,
    "Boss": 5,
}


def _compare_values(lhs: float, rhs: float, cmp_type: str) -> bool:
    eps = 1e-6
    if cmp_type == "Equal":
        return abs(lhs - rhs) <= eps
    if cmp_type == "NotEqual":
        return abs(lhs - rhs) > eps
    if cmp_type == "Greater":
        return lhs > rhs + eps
    if cmp_type == "GreaterEqual":
        return lhs >= rhs - eps
    if cmp_type == "Less":
        return lhs < rhs - eps
    if cmp_type == "LessEqual":
        return lhs <= rhs + eps
    raise ValueError(f"未知 CompareType: {cmp_type}")


def _str_val(v: Any) -> str:
    if isinstance(v, str):
        return v
    if v is None:
        return ""
    if type(v) is dict or isinstance(v, Mapping):
        return str(v.get("Value", ""))
    return str(v)


def _get_stage_runner(sim: Any) -> Any:
    director = getattr(sim, "_stage_director", None)
    if director is not None:
        return getattr(director, "runner", None)
    return getattr(sim, "_stage_runner", None)


def _format_dynamic_raw_string(rt: Any, raw_spec: Any, ctx: ExecutionContext) -> str:
    if type(raw_spec) is dict or isinstance(raw_spec, Mapping):
        raw = str(raw_spec.get("RawString") or raw_spec.get("Value") or "")
    else:
        raw = str(raw_spec or "")
    if "{" not in raw:
        return raw
    owner_id = ctx.modifier_owner_id or ctx.caster_id

    def _repl(match: re.Match[str]) -> str:
        var_name = match.group(1).strip()
        if var_name in ctx.custom_strings:
            return str(ctx.custom_strings[var_name])
        if ctx.modifier_instance is not None and var_name in ctx.modifier_instance.custom_strings:
            return str(ctx.modifier_instance.custom_strings[var_name])
        val = float(
            rt.resolve_hash(
                owner_id,
                dotnet_hash(var_name),
                ability_name=ctx.ability_name,
                local_ctx=ctx,
            )
        )
        if abs(val - round(val)) < 1e-6:
            return str(int(round(val)))
        return f"{val:g}"

    return re.sub(r"\{([^{}]+)\}", _repl, raw)


def _is_alive(sim: Any, eid: str) -> bool:
    if eid == "__LEVEL__":
        return True
    e = sim.get_entity(eid)
    if e is None or getattr(e, "_vm_limbo_pending", False):
        return False
    return bool(
        getattr(e, "current_hp", 0.0) > 0
        or getattr(e, "is_infinite_hp", False)
        or getattr(e, "_in_deathrattle_limbo", False)
        or getattr(e, "_in_servant_init", False)
    )


class PredicateOpsMixin:
    """官方 ConfigAbility Predicate 求值器 Mixin。"""

    def _pred_by_and(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        for p in pred.get("PredicateList", ()):
            if not self.eval_predicate(p, ctx):
                return False
        return True

    def _pred_by_any(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        for p in pred.get("PredicateList", ()):
            if self.eval_predicate(p, ctx):
                return True
        return False

    def _pred_by_not(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        return not self.eval_predicate(pred.get("Predicate"), ctx)

    def _pred_by_compare_dynamic_value(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        rt = self.rt
        if "DynamicValue" in pred:
            lhs = self._eval_num(pred.get("DynamicValue"), ctx, 0.0)
        else:
            key_h = dotnet_hash(_str_val(pred.get("DynamicKey")))
            if (
                pred.get("ContextScope") == "ContextTaskTemplate"
                and ctx.template_dynamics is not None
                and key_h in ctx.template_dynamics
            ):
                lhs = float(ctx.template_dynamics[key_h])
            else:
                scope_targets = (
                    self._resolve_targets(pred.get("TargetType"), ctx)
                    if "TargetType" in pred
                    else [ctx.caster_id]
                )
                tid = scope_targets[0] if scope_targets else ctx.caster_id
                lhs = rt.get_dynamic_value(tid, key_h, ability_name=ctx.ability_name, local_ctx=ctx)
        rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
        return _compare_values(lhs, rhs, str(pred.get("CompareType", "Equal")))

    def _pred_by_compare_modifier_value(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        me = self.rt.modifier_engine
        mname = _str_val(pred.get("ModifierName"))
        mod = None
        if ctx.modifier_instance is not None and (not mname or ctx.modifier_instance.name == mname):
            mod = ctx.modifier_instance
        elif mname:
            search_ids = (
                self._resolve_targets(pred.get("TargetType"), ctx)
                if "TargetType" in pred
                else [ctx.caster_id, ctx.modifier_owner_id or ctx.caster_id]
            )
            for sid in search_ids:
                found = me.get_modifiers(sid, mname)
                if found:
                    mod = found[0]
                    break
        if mod is None:
            return False
        lhs = mod.read_value(str(pred.get("ValueType", "Layer")))
        rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
        return _compare_values(lhs, rhs, str(pred.get("CompareType", "Equal")))

    def _pred_by_compare_param_value(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        lhs = float(ctx.change_value)
        rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
        return _compare_values(lhs, rhs, str(pred.get("CompareType", "Equal")))

    def _pred_by_compare_hp_ratio(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        targets = self._resolve_targets(pred.get("TargetType"), ctx)
        lhs = self.rt.modifier_engine.get_entity_property(targets[0], "HPRatio") if targets else 0.0
        rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
        return _compare_values(lhs, rhs, str(pred.get("CompareType", "Equal")))

    def _pred_by_is_contain_modifier(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        me = self.rt.modifier_engine
        targets = self._resolve_targets(pred.get("TargetType"), ctx)
        mname = _str_val(pred.get("ModifierName"))
        c_filter = ctx.caster_id if pred.get("OnlyCheckCasterAdded", False) else None
        for tid in targets:
            if me.has_modifier(tid, mname, c_filter):
                return True
        return False

    def _pred_by_contain_behavior_flag(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        me = self.rt.modifier_engine
        targets = self._resolve_targets(pred.get("TargetType"), ctx)
        flag = str(pred.get("BehaviorFlag") or pred.get("Flag") or "")
        caster_ids = (
            self._resolve_targets(pred.get("CasterFilter"), ctx)
            if pred.get("CasterFilter") is not None
            else None
        )
        for tid in targets:
            if me.has_behavior_flag(tid, flag, caster_filter=caster_ids):
                return True
        return False

    def _pred_by_rank_activated(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        rt = self.rt
        targets = self._resolve_targets(pred.get("TargetType") or {"Alias": "Caster"}, ctx)
        tk = pred.get("TriggerKey", {})
        th = int(tk.get("Hash", 0)) if (type(tk) is dict or isinstance(tk, Mapping)) else 0
        for tid in targets:
            spec = rt.entity_specs.get(tid)
            if spec is None:
                continue
            for r in spec.unlocked_ranks:
                if (
                    th in rt.loader.get_rank_trigger_hashes(r)
                    or dotnet_hash(f"Rank0{r}") == th
                    or dotnet_hash(f"Rank{r}") == th
                ):
                    return True
        return False

    def _pred_by_skill_point_activated(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        spec = self.rt.entity_specs.get(ctx.caster_id)
        if spec is not None and spec.disabled_traces:
            return str(pred.get("PointTriggerKey") or "") not in spec.disabled_traces
        return True

    def _pred_by_compare_target(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        t1 = self._resolve_targets(pred.get("TargetType"), ctx)
        if not t1:
            return False
        t2 = self._resolve_targets(pred.get("CompareType"), ctx)
        return bool(t2 and set(t1) == set(t2))

    def _pred_by_target_list_intersects(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        t1 = self._resolve_targets(pred.get("FirstTargetType"), ctx)
        if not t1:
            return False
        t2 = self._resolve_targets(pred.get("SecondTargetType"), ctx)
        return bool(t2 and (set(t1) & set(t2)))

    def _pred_by_target_team(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        rt = self.rt
        sim = rt.sim
        targets = self._resolve_targets(pred.get("TargetType"), ctx)
        want_team = str(pred.get("Team", ""))
        for tid in targets:
            if not tid or tid == "__LEVEL__":
                continue
            ent = sim.get_entity(tid)
            if ent is not None:
                if getattr(ent, "is_battle_event", False) or getattr(ent, "is_countdown", False):
                    if want_team in ("TeamNeutral", "Neutral"):
                        return True
                    continue
                is_dark = bool(getattr(ent, "is_enemy", False))
            elif tid in getattr(rt, "_entity_is_enemy", {}):
                is_dark = bool(rt.is_enemy_entity_id(tid))
            else:
                continue
            if want_team in ("TeamDark", "Dark") and is_dark:
                return True
            if want_team in ("TeamLight", "Light") and not is_dark:
                return True
        return False

    def _pred_by_current_skill_type(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        want = str(pred.get("SkillType") or "Normal")
        got = _SKILL_TYPE_ALIASES.get(ctx.current_skill_type, ctx.current_skill_type)
        want_norm = _SKILL_TYPE_ALIASES.get(want, want)
        return got == want_norm

    def _pred_by_check_modifier_callback_name(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        mname_spec = pred.get("ModifierName")
        if (type(mname_spec) is dict or isinstance(mname_spec, Mapping)) and mname_spec.get("Custom"):
            want_name = (
                ctx.custom_strings.get(str(mname_spec.get("Key", "")))
                or _str_val(pred.get("ReferenceModifierName"))
                or "MBattleEvent_Elation_ElationEchoPointBuff"
            )
        else:
            want_name = _str_val(mname_spec)
        return ctx.callback_modifier_name == want_name

    def _pred_by_check_modifier_callback_behavior_flag(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        want = str(pred.get("BehaviorFlag") or pred.get("Flag") or "")
        return want in ctx.callback_behavior_flags

    def _pred_by_compare_monster_rank(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        sim = self.rt.sim
        targets = self._resolve_targets(pred.get("TargetType"), ctx)
        runner = _get_stage_runner(sim)
        cmp_val = pred.get("CompareValue")
        cmp_type = str(pred.get("CompareType", "Equal"))
        for tid in targets:
            ent = sim.get_entity(tid)
            ent_rank_str = ""
            if runner is not None:
                try:
                    ent_rank_str = str(runner.get_enemy_state(tid).blueprint.rank)
                except KeyError:
                    pass
            if ent is None and not ent_rank_str:
                continue
            if cmp_val is not None:
                if not ent_rank_str:
                    ent_rank_str = "LittleBoss" if getattr(ent, "is_boss", False) else "MinionLv2"
                lhs = float(_RANK_TO_NUM.get(ent_rank_str, 0))
                rhs = float(cmp_val) if isinstance(cmp_val, (int, float)) else self._eval_num(cmp_val, ctx, 0.0)
                if _compare_values(lhs, rhs, cmp_type):
                    return True
            else:
                is_boss_rank = (
                    ent_rank_str in ("Boss", "LittleBoss", "BigBoss")
                    if ent_rank_str
                    else bool(ent is not None and getattr(ent, "is_boss", False))
                )
                if is_boss_rank and pred.get("Rank") in ("Boss", "LittleBoss"):
                    return True
        return False

    def _pred_by_compare_monster_id(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        sim = self.rt.sim
        targets = self._resolve_targets(pred.get("TargetType"), ctx)
        if "TargetMonsterID" in pred:
            want_mid = int(round(self._eval_num(pred.get("TargetMonsterID"), ctx, 0.0)))
            for tid in targets:
                if int(getattr(sim.get_entity(tid), "monster_id", 0) or 0) == want_mid:
                    return True
            return False
        mid = str(pred.get("MonsterID", ""))
        for tid in targets:
            if str(getattr(sim.get_entity(tid), "monster_id", "")) == mid:
                return True
        return False

    def _pred_by_compare_battle_event_id(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        sim = self.rt.sim
        want_be_id = int(round(self._eval_num(pred.get("TargetBattleEventID"), ctx, 0.0)))
        if "TargetType" in pred:
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            for tid in targets:
                if int(getattr(sim.get_entity(tid), "avatar_id", 0) or 0) == want_be_id:
                    return True
            return False
        runner = _get_stage_runner(sim)
        return bool(runner is not None and want_be_id in runner.state.battle_events)

    def _pred_by_compare_character_id(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        sim = self.rt.sim
        targets = self._resolve_targets(pred.get("TargetType"), ctx)
        want_id = int(round(self._eval_num(pred.get("TargetCharacterID"), ctx, 0.0)))
        for tid in targets:
            if int(getattr(sim.get_entity(tid), "avatar_id", 0) or 0) == want_id:
                return True
        return False

    def _pred_by_check_custom_value_bool(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        rt = self.rt
        sim = rt.sim
        targets = self._resolve_targets(pred.get("TargetType"), ctx)
        if not targets:
            return False
        key_raw = pred.get("Key", "")
        if (type(key_raw) is dict or isinstance(key_raw, Mapping)) and "Hash" in key_raw:
            h = int(key_raw["Hash"])
        else:
            key_str = str(key_raw.get("Value", "") if (type(key_raw) is dict or isinstance(key_raw, Mapping)) else key_raw)
            h = dotnet_hash(key_str)
        expected = bool(pred.get("ExpectedValue", True))
        val = False
        for tid in targets:
            if (h in getattr(sim.get_entity(tid), "custom_value_tag_hashes", ())) or bool(
                rt.get_dynamic_value(tid, h, ability_name=ctx.ability_name, local_ctx=ctx)
            ):
                val = True
                break
        return val == expected

    def _pred_by_compare_hp(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        sim = self.rt.sim
        targets = (
            self._resolve_targets(pred.get("TargetType"), ctx)
            if "TargetType" in pred
            else [ctx.modifier_owner_id or ctx.caster_id]
        )
        rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
        cmp_type = str(pred.get("CompareType", "Equal"))
        for tid in targets:
            ent = sim.get_entity(tid)
            if ent is not None and _compare_values(float(getattr(ent, "current_hp", 0.0)), rhs, cmp_type):
                return True
        return False

    def _pred_by_is_damage_type(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        sim = self.rt.sim
        allowed = {normalize_element(str(d)) for d in (pred.get("DamageTypeList") or ())}
        if not allowed and "DamageType" in pred:
            dt_val = pred["DamageType"]
            if type(dt_val) is dict or isinstance(dt_val, Mapping):
                allowed.add(normalize_element(str(dt_val.get("DamageType", ""))))
            else:
                allowed.add(normalize_element(str(dt_val)))
        if not allowed:
            return False
        if ctx.damage_data is not None and "Element" in ctx.damage_data:
            cur_elem = normalize_element(str(ctx.damage_data.get("Element", "")))
            return bool(cur_elem and cur_elem in allowed)
        if "TargetType" in pred:
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            for tid in targets:
                ent = sim.get_entity(tid)
                if ent is not None and normalize_element(str(getattr(ent, "element", ""))) in allowed:
                    return True
        return False

    def _pred_by_is_turn_action_entity(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        cur = getattr(self.rt.sim, "_current_turn_entity", None)
        if cur is None:
            return False
        targets = (
            self._resolve_targets(pred.get("TargetType"), ctx)
            if "TargetType" in pred
            else [ctx.modifier_owner_id or ctx.caster_id]
        )
        return cur.name in targets

    def _pred_by_is_hit_all_callback_stack(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        return bool(getattr(self.rt, "_current_hit_all_callback_stack", False))

    _PRED_DISPATCH: Dict[str, Callable[..., bool]] = {
        "RPG.GameCore.ByAnd": _pred_by_and,
        "RPG.GameCore.ByAny": _pred_by_any,
        "RPG.GameCore.ByNot": _pred_by_not,
        "RPG.GameCore.ByCompareDynamicValue": _pred_by_compare_dynamic_value,
        "RPG.GameCore.ByCompareModifierValue": _pred_by_compare_modifier_value,
        "RPG.GameCore.ByCompareParamValue": _pred_by_compare_param_value,
        "RPG.GameCore.ByCompareHPRatio": _pred_by_compare_hp_ratio,
        "RPG.GameCore.ByIsContainModifier": _pred_by_is_contain_modifier,
        "RPG.GameCore.ByContainBehaviorFlag": _pred_by_contain_behavior_flag,
        "RPG.GameCore.ByRankActivated": _pred_by_rank_activated,
        "RPG.GameCore.BySkillPointActivated": _pred_by_skill_point_activated,
        "RPG.GameCore.ByCompareTarget": _pred_by_compare_target,
        "RPG.GameCore.ByTargetListIntersects": _pred_by_target_list_intersects,
        "RPG.GameCore.ByTargetTeam": _pred_by_target_team,
        "RPG.GameCore.ByCurrentSkillType": _pred_by_current_skill_type,
        "RPG.GameCore.ByCheckModifierCallBackName": _pred_by_check_modifier_callback_name,
        "RPG.GameCore.ByCheckModifierCallBackBehaviorFlag": _pred_by_check_modifier_callback_behavior_flag,
        "RPG.GameCore.ByCompareMonsterRank": _pred_by_compare_monster_rank,
        "RPG.GameCore.ByCompareMonsterID": _pred_by_compare_monster_id,
        "RPG.GameCore.ByCompareBattleEventID": _pred_by_compare_battle_event_id,
        "RPG.GameCore.ByCompareCharacterID": _pred_by_compare_character_id,
        "RPG.GameCore.ByCheckCustomValueBool": _pred_by_check_custom_value_bool,
        "RPG.GameCore.ByCompareHP": _pred_by_compare_hp,
        "RPG.GameCore.ByIsDamageType": _pred_by_is_damage_type,
        "RPG.GameCore.ByIsTurnActionEntity": _pred_by_is_turn_action_entity,
        "RPG.GameCore.ByIsHitAllCallBackStack": _pred_by_is_hit_all_callback_stack,
    }

    def eval_predicate(self, pred: Optional[Mapping[str, Any]], ctx: ExecutionContext) -> bool:
        if not pred:
            return True
        res = self._eval_predicate_raw(pred, ctx)
        if pred.get("Inverse"):
            return not res
        return res

    def _eval_predicate_raw(self, pred: Mapping[str, Any], ctx: ExecutionContext) -> bool:
        t = pred.get("$type", "")
        handler = self._PRED_DISPATCH.get(t)
        if handler is not None:
            return handler(self, pred, ctx)

        rt = self.rt
        sim = rt.sim
        me = rt.modifier_engine

        if t == "RPG.GameCore.ByCompareAbilityProperty":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            prop = str(pred.get("Property", ""))
            lhs = me.get_entity_property(targets[0], prop) if targets else 0.0
            rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
            res = _compare_values(lhs, rhs, str(pred.get("CompareType", "Equal")))
            diag_cb = getattr(self.rt.sim, "timeline_diag_cb", None)
            if callable(diag_cb) and prop == "BreakDamageAddedRatio":
                diag_cb(
                    "CMP_PROP",
                    f"tgt={targets[0] if targets else ''} prop={prop} lhs={lhs:.6f} {pred.get('CompareType')} rhs={rhs:.6f} -> {res} mod={ctx.modifier_instance.name if ctx.modifier_instance else ''}",
                )
            return res

        if t == "RPG.GameCore.ByCompareChangeValue":
            lhs = float(ctx.change_value)
            rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
            return _compare_values(lhs, rhs, str(pred.get("CompareType", "Equal")))

        if t == "RPG.GameCore.ByCompareSPRatio":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            lhs = me.get_entity_property(targets[0], "SPRatio") if targets else 0.0
            rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
            return _compare_values(lhs, rhs, str(pred.get("CompareType", "Equal")))

        if t == "RPG.GameCore.ByCompareStanceCount":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            ent = sim.get_entity(targets[0]) if targets else None
            lhs = float(getattr(ent, "current_stance_count", 1)) if ent else 0.0
            rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
            return _compare_values(lhs, rhs, str(pred.get("CompareType", "Equal")))

        if t == "RPG.GameCore.ByTargetListAny":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            sub_pred = pred.get("Predicate")
            for tid in targets:
                sub_ctx = ctx.clone(param_entity_id=tid)
                if self.eval_predicate(sub_pred, sub_ctx):
                    return True
            return False

        if t in ("RPG.GameCore.ByCompareTargetCount", "RPG.GameCore.ByCompareTargetCountClientOnly"):
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            if pred.get("AliveOnly"):
                targets = [
                    tid
                    for tid in targets
                    if _is_alive(sim, tid)
                    and not getattr(sim.get_entity(tid), "_in_deathrattle_limbo", False)
                ]
            lhs = float(len(targets))
            rhs = self._eval_num(pred.get("Number"), ctx, 0.0)
            return _compare_values(lhs, rhs, str(pred.get("CompareType", "Equal")))

        if t == "RPG.GameCore.ByCompareCharacterNumber":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            if pred.get("AliveOnly", True):
                targets = [
                    tid
                    for tid in targets
                    if _is_alive(sim, tid)
                    and not getattr(sim.get_entity(tid), "_in_deathrattle_limbo", False)
                ]
            sub_pred = pred.get("Predicate")
            if sub_pred:
                targets = [tid for tid in targets if self.eval_predicate(sub_pred, ctx.clone(param_entity_id=tid))]
            lhs = float(len(targets))
            rhs_spec = pred.get("CompareNumber")
            if rhs_spec is None:
                rhs_spec = pred.get("Number") if "Number" in pred else pred.get("CompareValue")
            rhs = self._eval_num(rhs_spec, ctx, 0.0)
            return _compare_values(lhs, rhs, str(pred.get("CompareType", "Equal")))

        if t == "RPG.GameCore.ByCompareWaveCount":
            lhs = float(getattr(sim, "current_wave", 1))
            rhs = self._eval_num(pred.get("CompareValue"), ctx, 1.0)
            return _compare_values(lhs, rhs, str(pred.get("CompareType", "Equal")))

        if t == "RPG.GameCore.ByHaveUniqueNameEffect":
            return False

        if t == "RPG.GameCore.ByTargetEntityType":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            want = str(pred.get("EntityType") or pred.get("EntityTypeMask") or "")
            for tid in targets:
                ent = sim.get_entity(tid)
                if ent is None:
                    continue
                if (
                    "BattleEvent" in want
                    and (getattr(ent, "is_countdown", False) or getattr(ent, "is_battle_event", False))
                ):
                    return True
                if "Servant" in want and getattr(ent, "is_memosprite", False):
                    return True
                if (
                    "Avatar" in want
                    and not getattr(ent, "is_enemy", False)
                    and not getattr(ent, "is_memosprite", False)
                    and not getattr(ent, "is_proxy", False)
                    and not getattr(ent, "is_countdown", False)
                    and not getattr(ent, "is_battle_event", False)
                ):
                    return True
                if "Monster" in want and getattr(ent, "is_enemy", False):
                    return True
            return False

        if t == "RPG.GameCore.ByTargetAliveState":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            mask = str(pred.get("AliveStateMask", ""))
            want = "Dead" if "Dead" in mask else str(pred.get("AliveState", "Alive"))
            allow_limbo = ("Limbo" in mask) or ("Revivable" in mask) or ("Deathrattle" in mask) or ("Dying" in mask)
            allow_not_destroyed = ("NotDestroyed" in mask) or ("OnStage" in mask)
            for tid in targets:
                ent = sim.get_entity(tid)
                if ent is None:
                    continue
                if allow_not_destroyed:
                    alive = tid == "__LEVEL__" or not bool(getattr(ent, "_is_destroyed", False))
                else:
                    alive = _is_alive(sim, tid) or (
                        allow_limbo
                        and bool(
                            getattr(ent, "_in_deathrattle_limbo", False)
                            or getattr(ent, "_vm_limbo_pending", False)
                        )
                    )
                if want == "Alive" and alive:
                    return True
                if want == "Dead" and not alive:
                    return True
            return False

        if t == "RPG.GameCore.ByIsTargetValid":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            if pred.get("AliveOnly"):
                include_limbo = bool(getattr(self.rt, "_include_limbo", False))
                targets = [
                    tid
                    for tid in targets
                    if _is_alive(sim, tid)
                    or (
                        include_limbo
                        and bool(
                            getattr(sim.get_entity(tid), "_in_deathrattle_limbo", False)
                            or getattr(sim.get_entity(tid), "_vm_limbo_pending", False)
                        )
                    )
                ]
            return len(targets) > 0

        if t == "RPG.GameCore.ByAttackType":
            cur_types = {ctx.current_attack_type} if ctx.current_attack_type else set()
            reg = getattr(rt, "_regard_as_attack_types", None)
            atk_id = ctx.attack_attacker_id or getattr(rt, "_active_damage_attacker_id", None) or ctx.caster_id
            if isinstance(reg, dict) and atk_id and ctx.current_attack_type:
                for (r_tid, r_orig, _r_un), r_mapped in reg.items():
                    if r_tid == atk_id and r_orig == ctx.current_attack_type:
                        cur_types.add(r_mapped)
            want_list = pred.get("AttackTypes")
            if isinstance(want_list, list):
                return bool(cur_types & {str(x) for x in want_list})
            want = str(pred.get("AttackType", ""))
            return want in cur_types

        if t == "RPG.GameCore.ByCharacterDamageType":
            targets = self._resolve_targets(pred.get("TargetType") or {"Alias": "Caster"}, ctx)
            dt = pred.get("DamageType", {})
            raw_want = dt.get("DamageType", "") if (type(dt) is dict or isinstance(dt, Mapping)) else str(dt)
            want = normalize_element(raw_want)
            for tid in targets:
                ent = sim.get_entity(tid)
                if ent is not None and normalize_element(getattr(ent, "element", "")) == want:
                    return True
            return False

        if t == "RPG.GameCore.ByAvatarBaseType":
            targets = self._resolve_targets(pred.get("TargetType") or {"Alias": "Caster"}, ctx)
            base_list = pred.get("BaseTypeList")
            if isinstance(base_list, list):
                wants = {str(x) for x in base_list}
            else:
                wants = {str(pred.get("AvatarBaseType", ""))}
            for tid in targets:
                ent = sim.get_entity(tid)
                eff_tid = getattr(ent, "_avatar_change_source_id", None) or tid if ent is not None else tid
                spec = rt.entity_specs.get(eff_tid)
                if spec is None and ent is not None:
                    spec = getattr(getattr(ent, "kit", None), "spec", None)
                if spec is not None and not spec.is_servant:
                    av = rt.loader.get_avatar_config(spec.unit_id, enhanced=getattr(spec, "enhanced", False))
                    if av and av.get("AvatarBaseType") in wants:
                        return True
            return False

        if t == "RPG.GameCore.ByHaveEnemyAlive":
            return any(
                getattr(e, "is_enemy", False)
                and not getattr(e, "is_countdown", False)
                and not getattr(e, "is_battle_event", False)
                and not getattr(e, "_vm_limbo_pending", False)
                and not getattr(e, "is_unselectable", False)
                and (getattr(e, "current_hp", 0.0) > 0 or getattr(e, "is_infinite_hp", False))
                for e in sim.entities
            )

        if t == "RPG.GameCore.ByCheckFightFinish":
            has_enemy = any(getattr(e, "is_enemy", False) and e.current_hp > 0 for e in sim.entities)
            has_ally = any(not getattr(e, "is_enemy", False) and e.current_hp > 0 for e in sim.entities)
            runner = _get_stage_runner(sim)
            has_more_waves = bool(
                runner is not None
                and (runner.state.wave_index + 1) < len(runner.built_stage.source_spec.waves)
            )
            return ((not has_enemy) and (not has_more_waves)) or (not has_ally)

        if t == "RPG.GameCore.ByIsBattleEventEntity":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            return any(
                bool(getattr(sim.get_entity(tid), "is_countdown", False))
                or bool(getattr(sim.get_entity(tid), "is_battle_event", False))
                or tid == "阿哈"
                for tid in targets
            )

        if t == "RPG.GameCore.ByIsTurnOwnerEntity":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            cur = getattr(sim, "current_turn_entity", None)
            return bool(cur is not None and cur.name in targets)

        if t == "RPG.GameCore.ByTurnOwnerActionPhaseEnd":
            return bool(getattr(rt, "_in_turn_phase1_end", False))

        if t == "RPG.GameCore.ByHasSummonRelation":
            summoners = set(self._resolve_targets(pred.get("SummonerType"), ctx))
            servants = self._resolve_targets(pred.get("ServantType"), ctx)
            for sv in servants:
                ent = sim.get_entity(sv)
                if ent is not None:
                    owner = getattr(ent, "summoner_name", None) or getattr(ent, "master_name", None)
                    if owner in summoners:
                        return True
            return False

        if t == "RPG.GameCore.ByCheckModifierCallBackModifierValue":
            mod = ctx.callback_modifier_instance or ctx.modifier_instance
            if mod is None:
                return False
            vtype = str(pred.get("ValueType", "Layer"))
            lhs = float(mod.life_time or 0.0) if vtype == "LifeTime" else float(mod.layer)
            rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
            return _compare_values(lhs, rhs, str(pred.get("CompareType", "Equal")))

        if t == "RPG.GameCore.ByCompareModifierCallBackDynamicValue":
            m_cb = ctx.callback_modifier_instance or ctx.modifier_instance
            if m_cb is None:
                return False
            key_h = dotnet_hash(_str_val(pred.get("DynamicKey")))
            lhs = float(m_cb.dynamic_values.get(key_h, 0.0))
            rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
            return _compare_values(lhs, rhs, str(pred.get("CompareType", "Equal")))

        if t == "RPG.GameCore.ByCompareDamageCustomName":
            want = _str_val(pred.get("CustomName"))
            got = str((ctx.damage_data or {}).get("CustomName", ""))
            return got == want

        if t == "RPG.GameCore.ByCompareSpecialSPRatio":
            targets = (
                self._resolve_targets(pred.get("TargetType"), ctx)
                if "TargetType" in pred
                else [ctx.modifier_owner_id or ctx.caster_id]
            )
            rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
            cmp_type = str(pred.get("CompareType", "Equal"))
            for tid in targets:
                ent = sim.get_entity(tid)
                if ent is None:
                    continue
                max_ep = float(sim.port.max_energy(tid) or getattr(ent, "max_energy", 0.0) or 0.0)
                if max_ep <= 0.0:
                    continue
                lhs = float(getattr(ent, "energy", 0.0)) / max_ep
                if _compare_values(lhs, rhs, cmp_type):
                    return True
            return False

        if t == "RPG.GameCore.ByHasSkillTag":
            targets = self._resolve_targets(pred.get("TargetType") or {"Alias": "Caster"}, ctx)
            tag_obj = pred.get("Tag") or {}
            target_tag = (int(tag_obj.get("EnumIndex", 0) or 0), int(tag_obj.get("Value", 0) or 0))
            for tid in targets:
                dyn_tags = rt.entity_skill_tags.get(tid, {})
                if any(target_tag in tset for tset in dyn_tags.values()):
                    return True
                rem_map = rt.entity_removed_skill_tags.get(tid, {})
                spec = rt.entity_specs.get(tid)
                if spec is not None:
                    for sk in spec.config.get("SkillList", ()):
                        if type(sk) is not dict and not isinstance(sk, Mapping):
                            continue
                        sk_name = str(sk.get("Name") or sk.get("Skill") or sk.get("SkillTriggerKey") or "")
                        if target_tag in rem_map.get(sk_name, ()):
                            continue
                        for tg in sk.get("Tags", ()):
                            if (type(tg) is dict or isinstance(tg, Mapping)) and (
                                int(tg.get("EnumIndex", 0) or 0),
                                int(tg.get("Value", 0) or 0),
                            ) == target_tag:
                                return True
            return False

        if t == "RPG.GameCore.ByIsMazeSkillAffectCurrentWave":
            if int(getattr(sim, "current_wave", 1) or 1) != 1:
                return False
            caster_ent = sim.get_entity(ctx.caster_id)
            if caster_ent is None:
                return False
            # 只有真正发起进战攻击（SkillEffect == 'MazeAttack'）的秘技受开战角色属性约束；
            # 状态/结界/强化类秘技只要本场已施放，第 1 波均全员生效。
            kit = getattr(caster_ent, "kit", None)
            if kit is not None and hasattr(kit, "_resolve_skill_row"):
                sk_row = kit._resolve_skill_row("SkillMaze")
                if sk_row is not None and str(sk_row.get("SkillEffect", "") or "") != "MazeAttack":
                    return True
            entry_elem = getattr(sim, "_entry_element", None)
            if not entry_elem:
                return True
            if str(entry_elem) in ("IgnoreWeakness", "NoWeakness"):
                me = self.rt.modifier_engine
                return bool(
                    me.get_modifiers(caster_ent.name, "StageAbility_MazeCommon_EnterBattle_IgnoreWeakness_Modifier")
                    or me.get_modifiers(caster_ent.name, "StageAbility_MazeCommon_EnterBattle_NoWeakness_Modifier")
                    or me.get_modifiers(caster_ent.name, "StageAbility_MazeCommon_EnterBattle_MarkTeamLeader")
                )
            c_elem = normalize_element(str(getattr(caster_ent, "element", "")))
            if c_elem != normalize_element(str(entry_elem)):
                return False
            matching = [
                e.name for e in sim.entities
                if not getattr(e, "is_enemy", False)
                and not getattr(e, "is_memosprite", False)
                and not getattr(e, "is_countdown", False)
                and normalize_element(str(getattr(e, "element", ""))) == c_elem
            ]
            return bool(matching and matching[0] == caster_ent.name)

        if t == "RPG.GameCore.ByContainsParamFlag":
            return str(pred.get("Flag", "")) in ctx.param_flags

        if t == "RPG.GameCore.ByDieAnimFinished":
            return True

        if t == "RPG.GameCore.BySimulateSpeedUp":
            return False

        if t == "RPG.GameCore.ByCompareMonsterPhase":
            targets = self._resolve_targets(pred.get("TargetType"), ctx) or ([ctx.caster_id] if ctx.caster_id else [])
            director = getattr(sim, "_stage_director", None)
            runner = getattr(director, "runner", None) if director is not None else getattr(sim, "_stage_runner", None)
            rhs = self._eval_num(pred.get("CompareValue"), ctx, 1.0)
            cmp_type = str(pred.get("CompareType", "Equal"))
            for tid in targets:
                phase = 1.0
                if runner is not None:
                    try:
                        phase = float(runner.get_enemy_state(tid).phase)
                    except KeyError:
                        pass
                if _compare_values(phase, rhs, cmp_type):
                    return True
            return False

        if t == "RPG.GameCore.ByCompareStageType":
            director = getattr(sim, "_stage_director", None)
            runner = getattr(director, "runner", None) if director is not None else getattr(sim, "_stage_runner", None)
            cur_st = str(getattr(getattr(runner, "built_stage", None), "stage_type", "")) if runner is not None else ""
            want_st = str(pred.get("StageType") or pred.get("CurrentStageType") or "")
            return bool(cur_st and want_st and cur_st == want_st)

        if t == "RPG.GameCore.ByCompareStageID":
            runner = _get_stage_runner(sim)
            built = getattr(runner, "built_stage", None) if runner is not None else None
            src_spec = getattr(built, "source_spec", None)
            cur_sid = int(
                getattr(built, "stage_id", 0)
                or getattr(src_spec, "stage_id", 0)
                or getattr(sim, "stage_id", 0)
                or 0
            )
            target_sid = self._eval_num(pred.get("StageID"), ctx, 0.0)
            cmp_type = str(pred.get("CompareType") or "Equal")
            return _compare_values(float(cur_sid), float(target_sid), cmp_type)

        if t == "RPG.GameCore.ByInfiniteMonsterWaveLeft":
            runner = _get_stage_runner(sim)
            if runner is None:
                return False
            src_spec = getattr(runner.built_stage, "source_spec", None)
            if getattr(src_spec, "stage_infinite_group_id", None) is not None:
                widx = runner.state.wave_index
                wave_bp = runner.built_stage.waves[widx]
                src_wave = src_spec.waves[widx]
                limit = min(len(wave_bp.enemies), runner.state.infinite_wave_max_count)
                if runner.state.infinite_wave_cursor >= limit:
                    return False
                if runner.state.recorded_formation_slots:
                    return True
                max_field = src_wave.max_teammate_count or 5
                living_fmt = sum(
                    1 for e in runner.living_enemies() if not getattr(e, "_not_in_formation", False)
                )
                return living_fmt < max_field
            waves_left = max(0, runner.built_stage.num_waves - 1 - runner.state.wave_index)
            if "CompareValue" in pred:
                rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
                return _compare_values(float(waves_left), rhs, str(pred.get("CompareType", "Greater")))
            return waves_left > 0

        if t == "RPG.GameCore.ByIsTargetUnselectable":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            return any(bool(getattr(sim.get_entity(tid), "is_unselectable", False)) for tid in targets)

        if t == "RPG.GameCore.ByCurrentTurnState":
            states = set(str(s) for s in (pred.get("TurnStates") or []))
            if "InsertUltraSkillExecuting" in states:
                return ctx.current_skill_type == "Ultra" or bool(getattr(sim, "_in_ultra", False))
            return False

        if t == "RPG.GameCore.ByCompareRedStanceCount":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            ent = sim.get_entity(targets[0]) if targets else None
            lhs = float(getattr(ent, "red_stance_count", 0)) if ent else 0.0
            rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
            return _compare_values(lhs, rhs, str(pred.get("CompareType", "Equal")))

        if t == "RPG.GameCore.ByContainsRedStance":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            for tid in targets:
                ent = sim.get_entity(tid)
                if ent is not None and (
                    int(getattr(ent, "red_stance_count", 0) or 0) > 0
                    or bool(getattr(ent, "red_stance_active", False))
                    or me.has_behavior_flag(tid, "RedStance")
                ):
                    return True
            return False

        if t == "RPG.GameCore.ByCompareDamageTag":
            dd_tags = (ctx.damage_data or {}).get("DamageTag") or ()
            if not dd_tags:
                return False
            want_tags = pred.get("DamageTagList") or pred.get("DamageTag") or ()
            if not want_tags:
                return False

            def _norm_tag(tag: Any) -> Any:
                if type(tag) is dict or isinstance(tag, Mapping):
                    return (int(tag.get("EnumIndex", 0) or 0), int(tag.get("Value", 0) or 0))
                return str(tag)

            have_set = {_norm_tag(x) for x in dd_tags}
            want_set = {_norm_tag(x) for x in want_tags}
            return bool(have_set & want_set)

        if t in (
            "RPG.GameCore.ByCharacterSomatoWidthType",
            "RPG.GameCore.ByDistance",
        ):
            return False

        if t == "RPG.GameCore.ByIsConvertDamage":
            dd = ctx.damage_data or {}
            return bool(dd.get("IsConvertDamage", False))

        if t == "RPG.GameCore.ByIsSplitDamage":
            dd = ctx.damage_data or {}
            return bool(dd.get("IsSplitDamage", False))

        if t == "RPG.GameCore.ByCheckModifierCallBackStatusType":
            want = str(pred.get("TargetStatusType") or "")
            return bool(want and ctx.callback_status_type == want)

        if t == "RPG.GameCore.ByIsMatchTeammateCount":
            team_type = str(pred.get("TeamType", "TeamLight"))
            want_s = str(pred.get("CountType", "Count0"))
            want_cnt = int(want_s[5:]) if want_s.startswith("Count") and want_s[5:].isdigit() else 0
            is_dark = team_type in ("TeamDark", "Dark")
            cnt = sum(
                1 for e in sim.entities
                if bool(getattr(e, "is_enemy", False)) == is_dark
                and not getattr(e, "is_memosprite", False)
                and not getattr(e, "is_countdown", False)
                and not getattr(e, "is_battle_event", False)
                and not getattr(e, "is_unselectable", False)
                and _is_alive(sim, e.name)
            )
            return cnt == want_cnt

        if t == "RPG.GameCore.ByIsTeamLocationIndexType":
            targets = self._resolve_targets(pred.get("TargetType") or {"Alias": "Caster"}, ctx)
            team_type = str(pred.get("TeamType", "TeamLight"))
            loc_type = str(pred.get("Type") or "Min")
            is_dark = team_type in ("TeamDark", "Dark")
            pool = [
                e.name for e in sim.entities
                if bool(getattr(e, "is_enemy", False)) == is_dark
                and float(getattr(e, "current_hp", 0.0)) > 0.0
                and not getattr(e, "is_memosprite", False)
                and not getattr(e, "is_countdown", False)
            ]
            if not pool or not targets or targets[0] not in pool:
                return False
            idx = pool.index(targets[0])
            if loc_type == "Min":
                return idx == 0
            if loc_type == "Max":
                return idx == len(pool) - 1
            if loc_type == "Left":
                return idx * 2 <= len(pool) - 1
            if loc_type == "Right":
                return idx * 2 >= len(pool) - 1
            if loc_type == "Medium":
                return 0 < idx < len(pool) - 1
            if loc_type.startswith("Pos") and loc_type[3:].isdigit():
                return idx == int(loc_type[3:]) - 1
            return False

        if t == "RPG.GameCore.ByHasStanceWeak":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            wt = pred.get("WeakType", {})
            raw_elem = ""
            if type(wt) is dict or isinstance(wt, Mapping):
                if wt.get("SourceType") == "ReadTargetType" and wt.get("ReadTargetType"):
                    src_ids = self._resolve_targets(wt.get("ReadTargetType"), ctx)
                    if src_ids:
                        src_ent = sim.get_entity(src_ids[0])
                        if src_ent is not None:
                            raw_elem = str(getattr(src_ent, "element", "") or "")
                else:
                    raw_elem = str(wt.get("DamageType", "") or "")
            else:
                raw_elem = str(wt)
            elem = normalize_element(raw_elem)
            for tid in targets:
                ent = sim.get_entity(tid)
                if ent is None:
                    continue
                if elem in getattr(ent, "weaknesses", ()) and elem not in getattr(ent, "_protected_weaknesses", ()):
                    return True
            return False

        if t == "RPG.GameCore.ByCompareStance":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
            cmp_type = str(pred.get("CompareType", "Equal"))
            for tid in targets:
                ent = sim.get_entity(tid)
                if ent is not None and _compare_values(
                    float(getattr(ent, "current_toughness", 0.0) or 0.0), rhs, cmp_type
                ):
                    return True
            return False

        if t == "RPG.GameCore.ByInTurnBasedGameModeState":
            return True

        if t == "RPG.GameCore.ByIsGenderType":
            gender = str(pred.get("Gender") or "GENDER_MAN")
            sim_gender = str(getattr(sim, "player_gender", "GENDER_MAN"))
            return gender == sim_gender

        if t == "RPG.GameCore.ByIsTriggeredBlockDamage":
            targets = self._resolve_targets(
                pred.get("TargetType") or {"Alias": "ModifierOwnerEntity"}, ctx
            )
            blocked_set = getattr(rt, "_attack_blocked_targets", ())
            return any(
                bool(getattr(sim.get_entity(tid), "_vm_hit_blocked", False))
                or (tid in blocked_set)
                for tid in targets
            )

        if t == "AGAGMFCPBED":
            targets = self._resolve_targets(pred.get("HILNFHCPEAD") or pred.get("TargetType"), ctx)
            key_str = _format_dynamic_raw_string(rt, pred.get("FHLJGDGMMHK") or pred.get("Key"), ctx)
            if not targets or not key_str:
                return False
            key_h = dotnet_hash(key_str)
            expected = bool(pred.get("EKFIEAALOFF", True))
            val = any(
                bool(rt.get_dynamic_value(tid, key_h, ability_name=ctx.ability_name, local_ctx=ctx))
                for tid in targets
            )
            return val == expected

        if t in ("NDFKINKPKHF", "RPG.GameCore.ByCompareSomatoType"):
            return False

        if t == "RPG.GameCore.ByCompareTurnActionEntityTeamType":
            cur_ent = getattr(sim, "current_turn_entity", None)
            is_dark = bool(cur_ent is not None and getattr(cur_ent, "is_enemy", False))
            want_dark = str(pred.get("Team", "")) == "TeamDark"
            return is_dark == want_dark

        if t == "RPG.GameCore.ByCompareMonsterTemplateID":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            want = int(round(self._eval_num(pred.get("TemplateID") or pred.get("MonsterTemplateID"), ctx, 0.0)))
            return any(int(getattr(sim.get_entity(tid), "monster_template_id", 0)) == want for tid in targets)

        if t == "RPG.GameCore.ByIsCharacterChangeTarget":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            return any(bool(getattr(sim.get_entity(tid), "_is_avatar_change_target", False)) for tid in targets)

        if t == "RPG.GameCore.ByCompareChallengeLeft":
            runner = _get_stage_runner(sim)
            left = (
                max(0, runner.state.challenge_turn_limit - runner.state.challenge_turns_elapsed)
                if (runner is not None and runner.state.challenge_turn_limit > 0)
                else 99
            )
            rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
            return _compare_values(float(left), rhs, str(pred.get("CompareType", "LessEqual")))

        if t == "RPG.GameCore.ByBattleHasCertainResult":
            runner = _get_stage_runner(sim)
            return bool(runner is not None and runner.state.special_outcome is not None)

        if t == "RPG.GameCore.ByCompareMonsterUniqueID":
            targets = (
                self._resolve_targets(pred.get("TargetType"), ctx)
                if "TargetType" in pred
                else [ctx.modifier_owner_id or ctx.caster_id]
            )
            rhs = int(round(self._eval_num(pred.get("TargetMonsterUniqueID"), ctx, 0.0)))
            runner = _get_stage_runner(sim)
            for tid in targets:
                ent = sim.get_entity(tid)
                if ent is not None and int(getattr(ent, "monster_id", 0) or 0) == rhs:
                    return True
                if runner is not None:
                    try:
                        if int(runner.get_enemy_state(tid).blueprint.monster_id) == rhs:
                            return True
                    except KeyError:
                        pass
            return False

        if t == "RPG.GameCore.ByCurrentSkillName":
            wants: List[str] = []
            if "SkillName" in pred:
                w = _str_val(pred.get("SkillName"))
                if w:
                    wants.append(w)
            for item in pred.get("SkillNameList") or ():
                w = _str_val(item)
                if w:
                    wants.append(w)
            cur_sk = str(getattr(rt, "_current_skill_name", "") or "")
            if cur_sk:
                return cur_sk in wants
            ab_name = str(ctx.ability_name or "")
            return any(w in ab_name for w in wants)

        if t == "RPG.GameCore.ByInTimelinePerform":
            return False

        if t == "RPG.GameCore.ByIsInsertAction":
            return bool(ctx.current_attack_type in ("Insert", "Pursued") or getattr(rt, "_in_insert_action", False))

        if t == "RPG.GameCore.ByTargetIsStanceWeak":
            attackers = (
                self._resolve_targets(pred.get("AttackerType"), ctx)
                if "AttackerType" in pred
                else []
            ) or ([ctx.caster_id] if ctx.caster_id else [])
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            for aid in attackers:
                a_ent = sim.get_entity(aid)
                if a_ent is None:
                    continue
                a_elem = normalize_element(str(getattr(a_ent, "element", "")))
                if not a_elem:
                    continue
                for tid in targets:
                    t_ent = sim.get_entity(tid)
                    if t_ent is not None and a_elem in getattr(t_ent, "weaknesses", []):
                        return True
            return False

        if t == "DNILHDGHLGL":
            # 官方贪饕侵蚀目标判定（HILNFHCPEAD = TargetType）
            # 优先查官方 StageInvasionConfig.MonsterInvasionList（按 monster_id 与 LMEBOHHDIAG 周期序列），
            # 再回退至 sim.gluttony_target_provider
            targets = self._resolve_targets(pred.get("HILNFHCPEAD") or pred.get("TargetType"), ctx)
            director = getattr(sim, "_stage_director", None)
            inv_info = (
                getattr(director, "_stage_invasion_info", None) if director is not None else None
            ) or getattr(sim, "_stage_invasion_info", None)
            if (type(inv_info) is dict or isinstance(inv_info, Mapping)) and inv_info.get("monster_rules"):
                rules = inv_info["monster_rules"]
                seen_counts: dict[int, int] = getattr(sim, "_invasion_spawn_counts", None)
                if seen_counts is None:
                    seen_counts = {}
                    setattr(sim, "_invasion_spawn_counts", seen_counts)
                decided: dict[str, bool] = getattr(sim, "_invasion_entity_decided", None)
                if decided is None:
                    decided = {}
                    setattr(sim, "_invasion_entity_decided", decided)
                for tid in targets:
                    if tid in decided:
                        if decided[tid]:
                            return True
                        continue
                    ent = sim.get_entity(tid)
                    if ent is None or not getattr(ent, "is_enemy", False):
                        decided[tid] = False
                        continue
                    mid = int(getattr(ent, "monster_id", 0) or 0)
                    mtid = int(getattr(ent, "monster_template_id", 0) or 0)
                    rule_key = mid if mid in rules else (mtid if mtid in rules else 0)
                    if not rule_key:
                        decided[tid] = False
                        continue
                    pat = rules[rule_key]
                    if not pat:
                        decided[tid] = True
                        return True
                    idx = seen_counts.get(rule_key, 0)
                    seen_counts[rule_key] = idx + 1
                    hit = bool(pat[idx % len(pat)])
                    decided[tid] = hit
                    if hit:
                        return True
                return False
            prov = getattr(sim, "gluttony_target_provider", None)
            if callable(prov):
                return any(bool(prov(tid)) for tid in targets)
            return False

        if t == "RPG.GameCore.ByCompareControlSkillEffectIsDamaging":
            targets = self._resolve_targets(
                pred.get("TargetType") or {"Alias": "ModifierOwnerEntity"}, ctx
            )
            ctrl_type = str(pred.get("ControlSkillType") or "ControlSkill01")
            atk_map = {
                "ControlSkill01": "Normal",
                "ControlSkill02": "BPSkill",
                "ControlSkill03": "Ultra",
            }
            want_atk = atk_map.get(ctrl_type, "Normal")
            damaging_effects = {"SingleAttack", "Blast", "AoEAttack", "Bounce"}
            rt.loader._ensure_avatars()
            rt.loader._ensure_avatar_skills()
            for tid in targets:
                spec = rt.entity_specs.get(tid)
                if spec is None or spec.is_servant:
                    continue
                av = rt.loader.get_avatar_config(int(spec.unit_id), enhanced=getattr(spec, "enhanced", False))
                if not av:
                    continue
                for sid in av.get("SkillList") or ():
                    row = rt.loader._avatar_skills.get((int(sid), 1), {})
                    atk_t = str(
                        row.get("AttackType")
                        or ("Normal" if row.get("SkillTriggerKey") == "Skill01" else "")
                    )
                    if atk_t == want_atk and str(row.get("SkillEffect") or "") in damaging_effects:
                        return True
            return False

        if t == "RPG.GameCore.ByCompareParamString":
            want = _str_val(pred.get("CompareValue"))
            return bool(want and want in ctx.param_strings)

        if t == "RPG.GameCore.ByIsAutoBattle":
            return False

        if t == "RPG.GameCore.ByIsInElationTime":
            return bool(getattr(rt, "in_elation_time", False))

        if t == "RPG.GameCore.ByHasPausedElationTime":
            return bool(getattr(rt, "has_paused_elation_time", False))

        if t == "RPG.GameCore.ByIsCurrentModifierAlive":
            return bool(ctx.modifier_instance is not None and not getattr(ctx.modifier_instance, "_destroyed", False))

        if t == "RPG.GameCore.ByCurrentAudioLanguage":
            return str(pred.get("Language", "")).lower() == "cn"

        if t == "RPG.GameCore.ByCasterAliveOrLimbo":
            cid = ctx.caster_id
            ent = sim.get_entity(cid) if cid else None
            return bool(
                cid
                and (
                    _is_alive(sim, cid)
                    or (
                        ent is not None
                        and (
                            getattr(ent, "_vm_limbo_pending", False)
                            or getattr(ent, "_in_deathrattle_limbo", False)
                        )
                    )
                )
            )

        if t == "RPG.GameCore.ByTargetListAll":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            sub_pred = pred.get("Predicate")
            return bool(targets) and all(
                self.eval_predicate(sub_pred, ctx.clone(param_entity_id=tid)) for tid in targets
            )

        if t == "RPG.GameCore.ByTargetRelationGroupMemberType":
            targets = self._resolve_targets(pred.get("Target") or pred.get("TargetType"), ctx)
            rel = str(pred.get("Relation", "") or "HPShare")
            mtype = str(pred.get("MemberType", ""))
            rel_groups = getattr(rt, "relation_groups", None) or {}
            rel_map = rel_groups.get(rel)
            if rel_map is None and rel == "HPShare":
                rel_map = getattr(rt, "hp_shared_groups", None) or {}
            if not rel_map:
                return False
            mains = set(rel_map.values())
            if mtype == "Main":
                return any(tid in mains for tid in targets)
            if mtype == "Sub":
                return any(tid in rel_map for tid in targets)
            return False

        if t == "RPG.GameCore.ByRelationGroupType":
            rel = str(pred.get("Relation", "") or "HPShare")
            rel_groups = getattr(rt, "relation_groups", None) or {}
            rel_map = rel_groups.get(rel)
            if rel_map is None and rel == "HPShare":
                rel_map = getattr(rt, "hp_shared_groups", None)
            return bool(rel_map)

        if t == "RPG.GameCore.ByCompareModifierCustomEvent":
            ev = pred.get("EventType") or {}
            want = (int(ev.get("EnumIndex", 0) or 0), int(ev.get("Value", 0) or 0))
            return getattr(ctx, "custom_event_type", (0, 0)) == want

        if t == "RPG.GameCore.ByRankActivatedFromLineup":
            aid = int(pred.get("AvatarID", 0) or 0)
            req_rank = int(pred.get("Rank", 0) or 0)
            if any(
                (not spec.is_servant)
                and int(spec.unit_id) == aid
                and (int(spec.eidolon) >= req_rank or req_rank in spec.unlocked_ranks)
                for spec in rt.entity_specs.values()
            ):
                return True
            return any(
                (not getattr(e, "is_enemy", False))
                and not getattr(e, "is_memosprite", False)
                and int(getattr(e, "avatar_id", 0) or 0) == aid
                and int(getattr(e, "eidolon", 0) or 0) >= req_rank
                for e in sim.entities
            )

        if t in ("RPG.GameCore.ByCheckInsertAction", "DCGNLKPJHKF"):
            return False

        if t == "EMGMPMKEKOD":
            aid = int(round(self._eval_num(pred.get("ACCJKGEKHKP"), ctx, 0.0)))
            if any(
                (not spec.is_servant) and int(spec.unit_id) == aid
                for spec in rt.entity_specs.values()
            ):
                return True
            return aid in (getattr(rt, "appended_global_avatar_ids", None) or ())

        if t == "EPJLDNFONEE":
            reasons = {str(r) for r in (pred.get("LJKFAPCKIHF") or ())}
            return bool(ctx.change_reason and ctx.change_reason in reasons)

        if t == "LKAKGGLAHGA":
            return False

        if t == "MDCEMPKNOKN":
            lhs = rt.get_elation_points_for_query(
                ctx.modifier_owner_id or ctx.caster_id,
                pred.get("PICEOEEKCIN"),
            )
            rhs = self._eval_num(pred.get("DPICNGBHFAC"), ctx, 0.0)
            return _compare_values(lhs, rhs, str(pred.get("EHCHAPPGJDJ") or "Equal"))

        if t == "RPG.GameCore.ByCompareSkillUsageLimit":
            sk_key = _str_val(pred.get("IDFromTriggerKey") or pred.get("SkillName"))
            delay_req = int(round(self._eval_num(pred.get("ActionDelay"), ctx, 1.0)))
            ent = sim.get_entity(ctx.caster_id)
            kit = getattr(ent, "kit", None) if ent is not None else None
            global_usage = getattr(sim, "_global_skill_usage_turn", None)
            ai_spec = getattr(kit, "ai_spec", None) if kit is not None else None
            sk_spec = ai_spec.skills_by_key.get(sk_key) if ai_spec is not None else None
            sk_id = int(getattr(sk_spec, "skill_id", 0) or 0) if sk_spec is not None else 0
            tpl_id = int(getattr(ai_spec, "monster_template_id", 0) or 0) if ai_spec is not None else 0
            usage_key: Any = sk_id if sk_id > 0 else (tpl_id, sk_key)
            if (type(global_usage) is dict or isinstance(global_usage, Mapping)) and usage_key in global_usage:
                cur_global_turn = int(getattr(sim, "_turn_id", 0) or 0)
                return (cur_global_turn - int(global_usage[usage_key])) >= max(1, delay_req)
            usage_map = getattr(kit, "_skill_usage_turn", None)
            cur_turn = int(getattr(kit, "_turn_count", 0) or 0)
            if (type(usage_map) is not dict and not isinstance(usage_map, Mapping)) or sk_key not in usage_map:
                return True
            return (cur_turn - int(usage_map[sk_key])) >= max(1, delay_req)

        if t == "RPG.GameCore.ByRandomChance":
            chance = self._eval_num(pred.get("Chance"), ctx, 0.0)
            if chance <= 1e-9:
                return False
            res: Any = None
            prov = getattr(sim, "random_chance_provider", None)
            if callable(prov):
                res = prov(ctx.caster_id, ctx.ability_name, chance)
            if chance >= 1.0 - 1e-9:
                return True
            target_id = ctx.param_entity_id or ctx.modifier_owner_id or ""
            outcome: Optional[bool] = True if res else None
            if outcome is None:
                t_prov = getattr(sim, "random_chance_target_provider", None)
                if callable(t_prov):
                    t_res = t_prov(ctx.caster_id, target_id, ctx.ability_name, chance)
                    if t_res is not None:
                        outcome = bool(t_res)
            if outcome is None:
                outcome = bool(res) if res is not None else bool(chance >= 0.5)
            trace_rec = getattr(sim, "rng_trace_recorder", None)
            if callable(trace_rec) and 0.0 < chance < 1.0:
                trace_rec(
                    "CHANCE",
                    round(float(getattr(sim, "current_av", 0.0)), 2),
                    ctx.caster_id,
                    target_id,
                    ctx.ability_name,
                    [float(chance)],
                    2,
                    1 if outcome else 0,
                )
            return outcome

        if t == "RPG.GameCore.ByStatusCount":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            want_st = str(pred.get("StatusType") or "Debuff")
            caster_filter = (
                set(self._resolve_targets(pred.get("CasterFilter"), ctx))
                if pred.get("CasterFilter") is not None
                else None
            )
            cnt = 0
            for tid in targets:
                for m in me.get_modifiers(tid):
                    if m._destroyed:
                        continue
                    if caster_filter is not None and m.caster_id not in caster_filter:
                        continue
                    if me.get_modifier_status_type(m) == want_st:
                        cnt += 1
            rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
            return _compare_values(float(cnt), rhs, str(pred.get("CompareType", "GreaterEqual")))

        if t == "RPG.GameCore.ByCompareCurrentModifierStatusType":
            want = str(pred.get("TargetStatusType") or "")
            if not want:
                return False
            got = ctx.callback_status_type
            if not got:
                mod = ctx.callback_modifier_instance or ctx.modifier_instance
                if mod is not None:
                    got = me.get_modifier_status_type(mod)
            return got == want

        if t == "RPG.GameCore.ByIsDamageCritical":
            return bool((ctx.damage_data or {}).get("IsCrit", False))

        if t == "RPG.GameCore.ByIsTeammate":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            owner_id = ctx.modifier_owner_id or ctx.caster_id
            if not owner_id or not targets:
                return False
            owner_ent = sim.get_entity(owner_id)
            if owner_ent is not None:
                owner_is_enemy = bool(getattr(owner_ent, "is_enemy", False))
            elif owner_id in getattr(rt, "_entity_is_enemy", {}):
                owner_is_enemy = bool(rt.is_enemy_entity_id(owner_id))
            else:
                return False
            for tid in targets:
                if not tid or tid == "__LEVEL__":
                    continue
                t_ent = sim.get_entity(tid)
                if t_ent is not None:
                    t_is_enemy = bool(getattr(t_ent, "is_enemy", False))
                elif tid in getattr(rt, "_entity_is_enemy", {}):
                    t_is_enemy = bool(rt.is_enemy_entity_id(tid))
                else:
                    continue
                if t_is_enemy == owner_is_enemy:
                    return True
            return False

        if t == "RPG.GameCore.ByCheckModifierCallBackIsSelf":
            if ctx.callback_modifier_instance is not None and ctx.modifier_instance is not None:
                return ctx.callback_modifier_instance is ctx.modifier_instance
            owner_id = ctx.modifier_owner_id or ctx.caster_id
            return bool(owner_id and ctx.param_entity_id == owner_id)

        if t == "RPG.GameCore.ByIsInCharacterIDGroup":
            targets = self._resolve_targets(pred.get("TargetType") or {"Alias": "Caster"}, ctx)
            group_name = str(pred.get("Group") or "")
            group_ids = rt.loader.get_character_id_group(group_name)
            if not group_ids:
                return False
            for tid in targets:
                ent = sim.get_entity(tid)
                eff_tid = getattr(ent, "_avatar_change_source_id", None) or tid if ent is not None else tid
                aid = int(getattr(ent, "avatar_id", 0) or 0) if ent is not None else 0
                if aid <= 0 or eff_tid != tid:
                    spec = rt.entity_specs.get(eff_tid)
                    if spec is None and ent is not None:
                        spec = getattr(getattr(ent, "kit", None), "spec", None)
                    if spec is not None and not spec.is_servant:
                        aid = int(spec.unit_id)
                if aid in group_ids:
                    return True
            return False

        if t == "RPG.GameCore.ByCompareBP":
            lhs = float(sim.sp.current_sp)
            rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
            return _compare_values(lhs, rhs, str(pred.get("CompareType", "Equal")))

        if t == "RPG.GameCore.ByIsSubTargetOfHpSharedGroup":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            hp_map = getattr(rt, "hp_shared_groups", None) or {}
            return any(tid in hp_map for tid in targets)

        if t == "RPG.GameCore.ByIsStageFirstWave":
            return int(getattr(sim, "current_wave", 1) or 1) == 1

        if t == "RPG.GameCore.ByTurnOwnerHasPendingOneMore":
            cur_ent = getattr(sim, "current_turn_entity", None) or getattr(sim, "_current_turn_entity", None)
            return bool(cur_ent is not None and getattr(rt, "_pending_use_skill_one_more", {}).get(cur_ent.name))

        if t == "RPG.GameCore.ByIsForbidChangeOthersActionDelay":
            sources = set(self._resolve_targets(pred.get("TargetType") or {"Alias": "Caster"}, ctx))
            delay_targets = self._resolve_targets(pred.get("ActionDelayTargetType"), ctx)
            for tid in delay_targets:
                ent = sim.get_entity(tid)
                if ent is not None and getattr(ent, "_action_delay_locked", False):
                    wl = getattr(ent, "_action_delay_lock_whitelist", ())
                    if not sources or not any(s in wl for s in sources):
                        return True
            return False

        if t == "RPG.GameCore.ByIsCurrentSkillActive":
            targets = self._resolve_targets(pred.get("TargetType") or {"Alias": "Caster"}, ctx)
            active_types = {"Normal", "BPSkill", "Skill", "Ultra", "Servant", "Elation"}
            return bool(ctx.current_skill_type in active_types and (not targets or ctx.caster_id in targets))

        if t == "RPG.GameCore.ByCurrentSkillTargetType":
            if "IsDynamic" in pred:
                want_dyn = str(pred.get("IsDynamic")).lower() == "true"
                return bool(getattr(rt, "_current_skill_is_dynamic_target", False)) == want_dyn
            want_tt = str(pred.get("TargetType") or "")
            return bool(want_tt and getattr(rt, "_current_skill_target_type", "") == want_tt)

        if t == "RPG.GameCore.ByIsFirstInsertAbilityInQueue":
            sched = getattr(sim, "scheduler", None)
            if sched is None:
                return True
            if getattr(sched, "active_intent", None) is not None:
                return int(getattr(sched, "_drain_executed_count", 1) or 1) <= 1
            return not sched.has_pending()

        if t == "KKGGBIEDPKJ":
            want_tag = str(pred.get("GMPGDEINODK") or "")
            return bool(want_tag and (want_tag in ctx.param_strings or ctx.change_reason == want_tag))

        if t in ("RPG.GameCore.ByIsBodyPart", "RPG.GameCore.ByIsBodyPartClientOnly"):
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            return any(bool(getattr(sim.get_entity(tid), "is_body_part", False)) for tid in targets)

        if t == "RPG.GameCore.ByIsBodyPartOwner":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            return any(bool(getattr(sim.get_entity(tid), "is_body_part_owner", False)) for tid in targets)

        if t in (
            "RPG.GameCore.ByCompareTeamFormationWidth",
            "RPG.GameCore.ByAnimatorParam",
            "RPG.GameCore.ByPreShowStanceBreak",
        ):
            return False

        if t == "RPG.GameCore.ByCompareAliveEnemyNumber":
            cnt = sum(
                1 for e in sim.entities
                if getattr(e, "is_enemy", False)
                and not getattr(e, "is_countdown", False)
                and not getattr(e, "is_battle_event", False)
                and not getattr(e, "is_unselectable", False)
                and _is_alive(sim, e.name)
            )
            rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
            return _compare_values(float(cnt), rhs, str(pred.get("CompareType", "Equal")))

        if t == "RPG.GameCore.ByCheckDarkTeamDestroy":
            return not any(
                getattr(e, "is_enemy", False)
                and not getattr(e, "is_countdown", False)
                and not getattr(e, "is_battle_event", False)
                and not getattr(e, "is_unselectable", False)
                and _is_alive(sim, e.name)
                for e in sim.entities
            )

        if t == "RPG.GameCore.ByCompareStanceRatio":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
            cmp_type = str(pred.get("CompareType", "Equal"))
            inc_red = bool(pred.get("IncludeRedStance", False))
            for tid in targets:
                ent = sim.get_entity(tid)
                if ent is None:
                    continue
                if inc_red and getattr(ent, "red_stance_active", False) and float(getattr(ent, "max_red_stance", 0.0) or 0.0) > 0.0:
                    ratio = float(getattr(ent, "current_red_stance", 0.0) or 0.0) / float(ent.max_red_stance)
                else:
                    max_t = float(getattr(ent, "max_toughness", 0.0) or 0.0)
                    ratio = (float(getattr(ent, "current_toughness", 0.0) or 0.0) / max_t) if max_t > 0.0 else 0.0
                if _compare_values(ratio, rhs, cmp_type):
                    return True
            return False

        if t == "RPG.GameCore.ByTargetLockHP":
            targets = self._resolve_targets(pred.get("TargetType") or {"Alias": "ModifierOwnerEntity"}, ctx)
            lock_key = str(pred.get("LockKey") or "")
            runner = _get_stage_runner(sim)
            for tid in targets:
                ent = sim.get_entity(tid)
                if ent is None:
                    continue
                locks = getattr(ent, "_locked_hp_thresholds", None)
                if isinstance(locks, dict) and locks:
                    if not lock_key or lock_key in locks:
                        return True
                if not lock_key and runner is not None:
                    try:
                        mrs = runner.get_enemy_state(tid)
                        if mrs.lock_hp_ratio is not None and mrs.lock_hp_ratio > 0.0:
                            return True
                    except KeyError:
                        pass
            return False

        if t == "RPG.GameCore.ByIsTopActionDelayTarget":
            targets = set(self._resolve_targets(pred.get("TargetType"), ctx))
            compare_pool = self._resolve_targets(pred.get("CompareTargetType"), ctx)
            if pred.get("ExcludeTargetType"):
                excl = set(self._resolve_targets(pred.get("ExcludeTargetType"), ctx))
                compare_pool = [tid for tid in compare_pool if tid not in excl]
            pool_set: Set[str] = set()
            for tid in compare_pool:
                ent = sim.get_entity(tid)
                if (
                    ent is not None
                    and _is_alive(sim, tid)
                    and not getattr(ent, "is_departed", False)
                    and getattr(ent, "have_action_delay", True)
                ):
                    pool_set.add(tid)
            if hasattr(sim, "get_action_order"):
                ordered = sim.get_action_order()
            else:
                ordered = sorted(
                    (e for e in sim.entities if _is_alive(sim, e.name)),
                    key=lambda e: (
                        float(getattr(e, "remaining_av", 0.0) or 0.0),
                        int(getattr(e, "_spawn_seq", 0) or 0),
                    ),
                )
            top_id: Optional[str] = None
            for ent in ordered:
                if ent.name in pool_set:
                    top_id = ent.name
                    break
            return bool(top_id is not None and top_id in targets)

        if t == "RPG.GameCore.ByCheckTargetHPCanBeDamage":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            runner = _get_stage_runner(sim)
            for tid in targets:
                ent = sim.get_entity(tid)
                if ent is None or not _is_alive(sim, tid):
                    continue
                if getattr(ent, "_vm_limbo_pending", False) or getattr(ent, "_in_deathrattle_limbo", False):
                    continue
                cur_hp = float(getattr(ent, "current_hp", 0.0) or 0.0)
                max_hp = float(getattr(ent, "max_hp", 0.0) or 0.0)
                max_floor = 0.0
                locks = getattr(ent, "_locked_hp_thresholds", None)
                if isinstance(locks, dict) and locks:
                    max_floor = max(max_floor, max(float(v) for v in locks.values()))
                if runner is not None:
                    try:
                        mrs = runner.get_enemy_state(tid)
                        if mrs.lock_hp_ratio is not None and mrs.lock_hp_ratio > 0.0:
                            max_floor = max(max_floor, float(mrs.lock_hp_ratio) * max_hp)
                    except KeyError:
                        pass
                if max_floor > 0.0 and cur_hp <= max_floor + 1e-6:
                    continue
                return True
            return False

        if t == "RPG.GameCore.ByIsEntityActionState":
            targets = self._resolve_targets(pred.get("TargetType") or {"Alias": "ParamEntity"}, ctx)
            return any(
                (ent := sim.get_entity(tid)) is not None and not bool(getattr(ent, "_action_state_false_keys", None))
                for tid in targets
            )

        if t == "RPG.GameCore.ByCompareTeamFormationRowIndex":
            targets = self._resolve_targets(pred.get("TargetType") or {"Alias": "Caster"}, ctx)
            rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
            cmp_type = str(pred.get("CompareType", "Equal"))
            for tid in targets:
                ent = sim.get_entity(tid)
                if ent is None:
                    continue
                row_idx = float(getattr(ent, "formation_row_index", 0) or 0)
                if _compare_values(row_idx, rhs, cmp_type):
                    return True
            return False

        if t == "RPG.GameCore.ByHeroGender":
            gender = str(pred.get("Gender") or "GENDER_MAN")
            return gender == str(getattr(sim, "player_gender", "GENDER_MAN"))

        if t in (
            "RPG.GameCore.ByAttackSkillEffect",
            "RPG.GameCore.ByCurrentSkillEffect",
            "RPG.GameCore.ByCompareSelectSkillEffect",
        ):
            wants = {str(x) for x in (pred.get("SkillEffects") or pred.get("SkillEffectList") or ()) if x}
            if not wants:
                return False
            cur_eff = str(getattr(rt, "_current_skill_effect", "") or "")
            if not cur_eff and ctx.caster_id:
                spec = rt.entity_specs.get(ctx.caster_id)
                if spec is not None:
                    cur_sk = str(getattr(rt, "_current_skill_name", "") or "")
                    if not cur_sk and ctx.ability_name:
                        for item in spec.config.get("SkillAbilityList") or ():
                            if ctx.ability_name in (item.get("AbilityList") or ()):
                                cur_sk = str(item.get("Skill") or "")
                                break
                    if cur_sk:
                        rt.loader._ensure_avatar_skills()
                        av = rt.loader.get_avatar_config(spec.unit_id, enhanced=getattr(spec, "enhanced", False))
                        for sid in (av.get("SkillList") or ()) if av else ():
                            row = rt.loader._avatar_skills.get((int(sid), 1))
                            if row and row.get("SkillTriggerKey") == cur_sk:
                                cur_eff = str(row.get("SkillEffect") or "")
                                break
            return bool(cur_eff and cur_eff in wants)

        if t == "RPG.GameCore.ByTargetIsStanceWeakForCurrentHit":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            dd_elem = normalize_element(str((ctx.damage_data or {}).get("Element", "") or ""))
            elems = [dd_elem] if dd_elem else []
            if not elems:
                atk_ids = (
                    self._resolve_targets(pred.get("AttackerType"), ctx)
                    if "AttackerType" in pred
                    else ([ctx.caster_id] if ctx.caster_id else [])
                )
                for aid in atk_ids:
                    a_ent = sim.get_entity(aid)
                    if a_ent is not None:
                        ae = normalize_element(str(getattr(a_ent, "element", "") or ""))
                        if ae:
                            elems.append(ae)
            for tid in targets:
                t_ent = sim.get_entity(tid)
                if t_ent is None:
                    continue
                weak = getattr(t_ent, "weaknesses", ())
                prot = getattr(t_ent, "_protected_weaknesses", ())
                if any(el in weak and el not in prot for el in elems):
                    return True
            return False

        if t == "RPG.GameCore.ByIsIndirectDamage":
            if ctx.damage_data is not None and "IsIndirect" in ctx.damage_data:
                return bool(ctx.damage_data["IsIndirect"])
            return ctx.current_attack_type in ("DOT", "ElementDamage", "TrueDamage")

        if t == "RPG.GameCore.ByCompareResistChance":
            from ...status import StatType

            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
            cmp_type = str(pred.get("CompareType", "Equal"))
            flags = [str(f) for f in (pred.get("BehaviorFlagList") or ()) if f]
            sm = getattr(sim, "status_mgr", None)
            for tid in targets:
                ent = sim.get_entity(tid)
                if ent is None:
                    continue
                eff_res = (
                    float(sm.calculate_stat(tid, getattr(ent, "base_effect_res", 0.0), StatType.EFFECT_RES))
                    if sm is not None
                    else float(getattr(ent, "base_effect_res", 0.0) or 0.0)
                )
                if flags and any(me.has_behavior_flag(tid, f"Immune_{fl}") for fl in flags):
                    eff_res = 1.0
                if _compare_values(min(1.0, max(0.0, eff_res)), rhs, cmp_type):
                    return True
            return False

        if t == "RPG.GameCore.ByCompareUnusedInsertAbilityCount":
            sched = getattr(sim, "scheduler", None)
            owners = (
                self._resolve_targets(pred.get("AbilityOwnerType"), ctx)
                if "AbilityOwnerType" in pred
                else [ctx.modifier_owner_id or ctx.caster_id]
            )
            ab_name = _str_val(pred.get("AbilityName"))
            cnt = 0
            if sched is not None:
                if ab_name:
                    cnt = sum(sched.count_pending_actions(oid, ab_name) for oid in owners)
                else:
                    from ...actions import ActionScheduleCategory

                    insert_cats = (ActionScheduleCategory.FOLLOW_UP, ActionScheduleCategory.IMMEDIATE_EXTRA_TURN)
                    for q in (
                        sched._staging_intents,
                        sched._immediate_queue,
                        sched._followup_queue,
                        sched._reserved_queue,
                        sched._voyage_queue,
                    ):
                        for it in q:
                            if it.actor_id in owners and it.category in insert_cats:
                                cnt += 1
            rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
            return _compare_values(float(cnt), rhs, str(pred.get("CompareType", "Equal")))

        if t == "RPG.GameCore.ByHasInsertAbilityPending":
            from ...actions import ActionScheduleCategory

            sched = getattr(sim, "scheduler", None)
            if sched is None:
                return False
            insert_cats = (ActionScheduleCategory.FOLLOW_UP, ActionScheduleCategory.IMMEDIATE_EXTRA_TURN)
            return any(
                it.category in insert_cats
                for q in (
                    sched._staging_intents,
                    sched._immediate_queue,
                    sched._followup_queue,
                    sched._reserved_queue,
                    sched._voyage_queue,
                )
                for it in q
            )

        if t == "RPG.GameCore.ByHaveInsertUltraWait":
            from ...actions import ActionKind, ActionScheduleCategory

            sched = getattr(sim, "scheduler", None)
            if sched is None:
                return False
            return any(
                (it.category == ActionScheduleCategory.ULTIMATE or it.action_kind == ActionKind.ULTIMATE)
                for q in (
                    sched._staging_intents,
                    sched._immediate_queue,
                    sched._followup_queue,
                    sched._reserved_queue,
                    sched._voyage_queue,
                )
                for it in q
            )

        if t == "RPG.GameCore.ByTurnOwnerHasActionInTurn":
            return bool(getattr(sim, "_turn_primary_action_done", False))

        if t == "RPG.GameCore.ByCheckIsLimboRevivable":
            targets = (
                self._resolve_targets(pred.get("TargetType"), ctx)
                if "TargetType" in pred
                else [ctx.modifier_owner_id or ctx.caster_id]
            )
            return any(
                (ent := sim.get_entity(tid)) is not None
                and bool(getattr(ent, "_in_deathrattle_limbo", False) or getattr(ent, "_vm_limbo_pending", False))
                for tid in targets
            )

        if t == "RPG.GameCore.ByCheckModifierDeathSource":
            want = str(pred.get("DeathSource") or "")
            return bool(want and getattr(ctx, "modifier_death_source", "") == want)

        if t == "RPG.GameCore.ByCompareSpecialAvatarType":
            targets = self._resolve_targets(pred.get("TargetType"), ctx)
            want = str(pred.get("CompareType") or "")
            return any(
                (ent := sim.get_entity(tid)) is not None
                and str(getattr(ent, "special_avatar_type", "") or "") == want
                for tid in targets
            )

        if t == "RPG.GameCore.ByCompareSkillBPChangePreview":
            lhs = 0.0
            if pred.get("UseCurrentSkill") and ctx.caster_id:
                spec = rt.entity_specs.get(ctx.caster_id)
                cur_sk = str(getattr(rt, "_current_skill_name", "") or "")
                if spec is not None and cur_sk:
                    rt.loader._ensure_avatar_skills()
                    av = rt.loader.get_avatar_config(spec.unit_id, enhanced=getattr(spec, "enhanced", False))
                    for sid in (av.get("SkillList") or ()) if av else ():
                        row = rt.loader._avatar_skills.get((int(sid), 1))
                        if row and row.get("SkillTriggerKey") == cur_sk:
                            bp_need = float(((row.get("BPNeed") or {}).get("Value", 0.0)) if isinstance(row.get("BPNeed"), Mapping) else (row.get("BPNeed") or 0.0))
                            bp_add = float(((row.get("BPAdd") or {}).get("Value", 0.0)) if isinstance(row.get("BPAdd"), Mapping) else (row.get("BPAdd") or 0.0))
                            lhs = bp_add - bp_need
                            break
            rhs = self._eval_num(pred.get("CompareValue"), ctx, 0.0)
            return _compare_values(lhs, rhs, str(pred.get("CompareType", "Equal")))

        if t == "IMNNDJAAKBC":
            return bool(getattr(rt, "_vtuber_in_field", False))

        if t == "RPG.GameCore.ByBattleMissionTalkFinish":
            return True

        if t in (
            "RPG.GameCore.ByAnimStateLogicType",
            "RPG.GameCore.ByIsFirstChallengeBattle",
            "RPG.GameCore.ByCheckCharacterFly",
        ):
            return False

        if t == "RPG.GameCore.ByIsEnableNegativeHP":
            targets = (
                self._resolve_targets(pred.get("TargetType"), ctx)
                if pred.get("TargetType") is not None
                else [ctx.modifier_owner_id or ctx.caster_id]
            )
            return any(
                bool(getattr(sim.get_entity(tid), "_negative_hp_enabled", False))
                for tid in targets
            )

        runner = _get_stage_runner(sim)
        if runner is not None and hasattr(runner, "eval_stage_predicate"):
            try:
                return bool(
                    runner.eval_stage_predicate(
                        pred,
                        caster_name=ctx.caster_id,
                        param_entity_name=ctx.param_entity_id,
                        dynamic_resolver=lambda h: self.rt.resolve_hash(
                            ctx.caster_id, h, ability_name=ctx.ability_name, local_ctx=ctx
                        ),
                    )
                )
            except NotImplementedError:
                pass

        if self.strict:
            raise NotImplementedError(f"未实现的 Predicate 类型: {t}")
        return False
