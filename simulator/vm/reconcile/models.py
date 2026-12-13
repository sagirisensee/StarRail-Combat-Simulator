# coding: utf-8
"""对账与插件自动生成器数据模型与公共辅助（从 reconcile_generator.py 拆分）。"""

from __future__ import annotations

import json
import os
import re
from dataclasses import dataclass, field
from typing import Any, Dict, FrozenSet, List, Mapping, Optional, Sequence, Set, Tuple

from simulator.db.character_db import CharacterDB
from simulator.vm.expr import BUILTIN_FUNC_HASHES, eval_dynamic_float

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


@dataclass(frozen=True)
class AbilityRetargetProfile:
    """官方 ConfigAbility AST 解析得到的技能目标命中模式与确定性波次签名。"""

    mode: str  # "pure_deterministic" | "pure_random" | "mixed" | "unknown"
    leading_det_scopes: Tuple[str, ...] = ()
    trailing_det_scopes: Tuple[str, ...] = ()


_ABILITY_RETARGET_PROFILE_CACHE: Dict[Tuple[str, str, str], AbilityRetargetProfile] = {}
_RETARGET_AST_LOADER: Optional[Any] = None

_AST_ATTACK_TYPE_MAP: Dict[str, str] = {
    "ElationDamage": "Elation",
    "Insert": "Follow-Up",
    "Normal": "Basic",
    "BPSkill": "Skill",
    "Ultra": "Ultimate",
    "Servant": "Servant",
    "TrueDamage": "True",
    "ElementDamage": "Break",
    "Dot": "DoT",
}

_AST_AOE_ALIAS_PREFIXES: Tuple[str, ...] = (
    "AllDarkTeam",
    "AllEnemy",
    "AbilityTargetGroup",
    "AttackTargetList",
)

_AST_LOOP_TYPES: Tuple[str, ...] = (
    "RPG.GameCore.LoopExecuteTaskList",
    "RPG.GameCore.LoopExecuteTaskListWithInterval",
    "RPG.GameCore.ConditionLoopExecuteTaskList",
    "RPG.GameCore.ConditionLoopExecuteTaskListWithInterval",
)


def _get_retarget_ast_loader() -> Any:
    global _RETARGET_AST_LOADER
    if _RETARGET_AST_LOADER is None:
        from simulator.vm.loader import GameDataLoader

        ldr = GameDataLoader()
        ldr.ensure_ability_index()
        _RETARGET_AST_LOADER = ldr
    return _RETARGET_AST_LOADER


def _collect_target_aliases(node: Any) -> List[str]:
    aliases: List[str] = []
    if isinstance(node, dict):
        al = node.get("Alias")
        if isinstance(al, str) and al:
            aliases.append(al)
        for k, v in node.items():
            if k != "Alias":
                aliases.extend(_collect_target_aliases(v))
    elif isinstance(node, list):
        for item in node:
            aliases.extend(_collect_target_aliases(item))
    return aliases


def _target_has_shuffle(node: Any) -> bool:
    if isinstance(node, dict):
        if node.get("$type") == "RPG.GameCore.TargetShuffle":
            return True
        return any(_target_has_shuffle(v) for v in node.values())
    if isinstance(node, list):
        return any(_target_has_shuffle(item) for item in node)
    return False


def _scope_from_target(target_node: Any, *, param_scope: str = "") -> str:
    aliases = _collect_target_aliases(target_node)
    if any(al.startswith(_AST_AOE_ALIAS_PREFIXES) for al in aliases):
        return "aoe"
    if "AbilityTargetAndAdjoinEntity" in aliases:
        return "blast"
    if "AbilityTargetAdjoinEntity" in aliases:
        return "blast_adjoin"
    if "AbilityTargetEntity" in aliases:
        return "single"
    if "ParamEntity" in aliases and param_scope:
        return param_scope
    return "other"


def _try_eval_static_loop_count(spec: Any, local_floats: Mapping[int, float]) -> Optional[int]:
    """静态求值无状态依赖的 MaxLoopCount；存在外部动态哈希时返回 None。"""
    if spec is None:
        return None
    if isinstance(spec, (int, float)):
        return max(0, int(round(float(spec))))
    if not isinstance(spec, Mapping):
        return None
    if "PostfixExpr" in spec and (spec.get("IsDynamic", True) or "FixedValue" not in spec):
        pe = spec["PostfixExpr"]
        if not isinstance(pe, Mapping):
            return None
        for raw_h in pe.get("DynamicHashes") or ():
            h = int(raw_h)
            if h not in local_floats and h not in BUILTIN_FUNC_HASHES:
                return None
        try:
            val = eval_dynamic_float(spec, local_floats)
        except Exception:
            return None
        return max(0, int(round(val)))
    if "FixedValue" in spec:
        fv = spec["FixedValue"]
        val = float(fv.get("Value", 0.0)) if isinstance(fv, Mapping) else float(fv)
        return max(0, int(round(val)))
    if "Value" in spec:
        return max(0, int(round(float(spec["Value"]))))
    return None


def _coalesce_det_scopes(scopes: Sequence[str]) -> Tuple[str, ...]:
    out: List[str] = []
    for sc in scopes:
        star = sc.endswith("*")
        base = sc[:-1] if star else sc
        if base == "blast_adjoin":
            if out and out[-1] in ("single", "single*"):
                out[-1] = "blast*" if (star or out[-1].endswith("*")) else "blast"
            else:
                out.append("blast*" if star else "blast")
        else:
            if out:
                prev = out[-1]
                prev_base = prev[:-1] if prev.endswith("*") else prev
                if prev_base == base and (star or prev.endswith("*")):
                    out[-1] = f"{base}*"
                    continue
            out.append(sc)
    return tuple(out)


def _merge_exclusive_branches(
    branch_results: Sequence[Tuple[bool, bool, Tuple[str, ...], Tuple[str, ...]]],
) -> Tuple[bool, bool, Tuple[str, ...], Tuple[str, ...]]:
    has_det = any(r[0] for r in branch_results)
    has_rand = any(r[1] for r in branch_results)
    leads = [r[2] for r in branch_results if r[2]]
    trails = [r[3] for r in branch_results if r[3]]
    best_lead = max(leads, key=lambda s: (len(s), sum(1 for x in s if x.endswith("*")))) if leads else ()
    best_trail = max(trails, key=lambda s: (len(s), sum(1 for x in s if x.endswith("*")))) if trails else ()
    return has_det, has_rand, best_lead, best_trail


def _analyze_ast_node(
    node: Any,
    *,
    ldr: Any,
    target_dtype: str,
    in_random: bool,
    param_seqs: Mapping[str, Any],
    seen_tpls: FrozenSet[str],
    seen_rand_before: bool,
    param_scope: str = "",
    local_floats: Optional[Mapping[int, float]] = None,
) -> Tuple[bool, bool, Tuple[str, ...], Tuple[str, ...]]:
    """递归遍历官方 AST 任务节点，返回 (has_det, has_rand, leading_scopes, trailing_scopes)。"""
    lf: Mapping[int, float] = local_floats if local_floats is not None else {}
    if isinstance(node, list):
        has_det = False
        has_rand = False
        lead: List[str] = []
        trail: List[str] = []
        for item in node:
            prior_rand = seen_rand_before or has_rand
            c_det, c_rand, c_lead, c_trail = _analyze_ast_node(
                item,
                ldr=ldr,
                target_dtype=target_dtype,
                in_random=in_random,
                param_seqs=param_seqs,
                seen_tpls=seen_tpls,
                seen_rand_before=prior_rand,
                param_scope=param_scope,
                local_floats=lf,
            )
            if not prior_rand:
                lead.extend(c_lead)
                if c_rand:
                    trail = list(c_trail)
            elif not c_rand:
                trail.extend(c_lead)
            else:
                trail = list(c_trail)
            has_det = has_det or c_det
            has_rand = has_rand or c_rand
        return has_det, has_rand, _coalesce_det_scopes(lead), _coalesce_det_scopes(trail)

    if not isinstance(node, dict):
        return False, False, (), ()

    nt = str(node.get("$type") or "")

    if nt == "RPG.GameCore.IncludeTaskListTemplate":
        tpl_name = str(node.get("Name") or "")
        if not tpl_name or tpl_name in seen_tpls:
            return False, False, (), ()
        tpl = ldr.get_global_template(tpl_name)
        if not tpl:
            return False, False, (), ()
        sub_params = node.get("TemplateParamSequences")
        next_params = sub_params if isinstance(sub_params, Mapping) else {}
        pt = node.get("ParamTarget")
        next_param_scope = _scope_from_target(pt, param_scope=param_scope) if pt is not None else param_scope
        if next_param_scope == "other" and param_scope:
            next_param_scope = param_scope
        return _analyze_ast_node(
            tpl,
            ldr=ldr,
            target_dtype=target_dtype,
            in_random=in_random,
            param_seqs=next_params,
            seen_tpls=seen_tpls | {tpl_name},
            seen_rand_before=seen_rand_before,
            param_scope=next_param_scope,
            local_floats=lf,
        )

    if nt == "RPG.GameCore.TaskTemplateFetchParamSequence":
        pname = str(node.get("ParamName") or "")
        pseq = param_seqs.get(pname)
        if not isinstance(pseq, Mapping):
            return False, False, (), ()
        return _analyze_ast_node(
            pseq.get("TaskList") or (),
            ldr=ldr,
            target_dtype=target_dtype,
            in_random=in_random,
            param_seqs=param_seqs,
            seen_tpls=seen_tpls,
            seen_rand_before=seen_rand_before,
            param_scope=param_scope,
            local_floats=lf,
        )

    if nt == "RPG.GameCore.DamageByAttackProperty":
        ap = node.get("AttackProperty") or {}
        if not isinstance(ap, Mapping):
            return False, False, (), ()
        ftype = str(ap.get("FormulaType") or "")
        if ftype in ("ByBreakDamage", "ByPureDamage"):
            return False, False, (), ()
        raw_atype = str(ap.get("AttackType") or "")
        norm_atype = _AST_ATTACK_TYPE_MAP.get(raw_atype, raw_atype)
        if norm_atype in ("True", "Break", "DoT"):
            return False, False, (), ()
        if target_dtype and norm_atype and norm_atype != target_dtype:
            return False, False, (), ()
        tgt_node = node.get("TargetType")
        if in_random or _target_has_shuffle(tgt_node):
            return False, True, (), ()
        sc = _scope_from_target(tgt_node, param_scope=param_scope)
        return True, False, (sc,), ()

    if nt in ("RPG.GameCore.Retarget", "GLOABNLLLEL"):
        tgt_node = node.get("TargetType")
        is_rand = (bool(node.get("ByRandom")) and "MaxNumber" in node) or _target_has_shuffle(tgt_node)
        sub_scope = _scope_from_target(tgt_node, param_scope=param_scope) if tgt_node is not None else param_scope
        if sub_scope == "other" and param_scope:
            sub_scope = param_scope
        branches: List[Tuple[bool, bool, Tuple[str, ...], Tuple[str, ...]]] = []
        for bkey, b_rand, b_scope in (
            ("TaskList", in_random or is_rand, sub_scope),
            ("FailedTaskList", in_random, param_scope),
        ):
            tlist = node.get(bkey)
            if tlist:
                branches.append(
                    _analyze_ast_node(
                        tlist,
                        ldr=ldr,
                        target_dtype=target_dtype,
                        in_random=b_rand,
                        param_seqs=param_seqs,
                        seen_tpls=seen_tpls,
                        seen_rand_before=seen_rand_before,
                        param_scope=b_scope,
                        local_floats=lf,
                    )
                )
        return _merge_exclusive_branches(branches) if branches else (False, False, (), ())

    if nt in _AST_LOOP_TYPES:
        body = node.get("TaskList") or ()
        if not body:
            return False, False, (), ()
        c_det, c_rand, c_lead, c_trail = _analyze_ast_node(
            body,
            ldr=ldr,
            target_dtype=target_dtype,
            in_random=in_random,
            param_seqs=param_seqs,
            seen_tpls=seen_tpls,
            seen_rand_before=seen_rand_before,
            param_scope=param_scope,
            local_floats=lf,
        )
        if not c_det and not c_rand:
            return False, False, (), ()
        if c_det and not c_rand:
            if nt in ("RPG.GameCore.LoopExecuteTaskList", "RPG.GameCore.LoopExecuteTaskListWithInterval"):
                n_static = _try_eval_static_loop_count(node.get("MaxLoopCount"), lf)
                if n_static is not None:
                    if n_static <= 0:
                        return False, False, (), ()
                    if n_static <= 16:
                        return True, False, _coalesce_det_scopes(c_lead * n_static), ()
            rep_lead = tuple(sc if sc.endswith("*") else f"{sc}*" for sc in c_lead)
            return True, False, _coalesce_det_scopes(rep_lead), ()
        if c_rand and not c_det:
            return False, True, (), ()
        return True, True, c_lead, c_trail

    if nt == "RPG.GameCore.PredicateTaskList":
        branches = []
        for bkey in ("SuccessTaskList", "FailedTaskList"):
            tlist = node.get(bkey)
            if tlist:
                branches.append(
                    _analyze_ast_node(
                        tlist,
                        ldr=ldr,
                        target_dtype=target_dtype,
                        in_random=in_random,
                        param_seqs=param_seqs,
                        seen_tpls=seen_tpls,
                        seen_rand_before=seen_rand_before,
                        param_scope=param_scope,
                        local_floats=lf,
                    )
                )
        return _merge_exclusive_branches(branches) if branches else (False, False, (), ())

    if nt == "RPG.GameCore.SwitchCase":
        branches = []
        for item in node.get("TaskList") or ():
            if isinstance(item, Mapping) and item.get("SuccessTaskList"):
                branches.append(
                    _analyze_ast_node(
                        item["SuccessTaskList"],
                        ldr=ldr,
                        target_dtype=target_dtype,
                        in_random=in_random,
                        param_seqs=param_seqs,
                        seen_tpls=seen_tpls,
                        seen_rand_before=seen_rand_before,
                        param_scope=param_scope,
                        local_floats=lf,
                    )
                )
        if node.get("DefaultTaskList"):
            branches.append(
                _analyze_ast_node(
                    node["DefaultTaskList"],
                    ldr=ldr,
                    target_dtype=target_dtype,
                    in_random=in_random,
                    param_seqs=param_seqs,
                    seen_tpls=seen_tpls,
                    seen_rand_before=seen_rand_before,
                    param_scope=param_scope,
                    local_floats=lf,
                )
            )
        return _merge_exclusive_branches(branches) if branches else (False, False, (), ())

    if nt == "RPG.GameCore.SwitchCaseByDynamicValue":
        branches = []
        for item in node.get("CaseTaskList") or ():
            if isinstance(item, Mapping) and item.get("TaskList"):
                branches.append(
                    _analyze_ast_node(
                        item["TaskList"],
                        ldr=ldr,
                        target_dtype=target_dtype,
                        in_random=in_random,
                        param_seqs=param_seqs,
                        seen_tpls=seen_tpls,
                        seen_rand_before=seen_rand_before,
                        param_scope=param_scope,
                        local_floats=lf,
                    )
                )
        if node.get("DefaultTaskList"):
            branches.append(
                _analyze_ast_node(
                    node["DefaultTaskList"],
                    ldr=ldr,
                    target_dtype=target_dtype,
                    in_random=in_random,
                    param_seqs=param_seqs,
                    seen_tpls=seen_tpls,
                    seen_rand_before=seen_rand_before,
                    param_scope=param_scope,
                    local_floats=lf,
                )
            )
        return _merge_exclusive_branches(branches) if branches else (False, False, (), ())

    if nt == "RPG.GameCore.RandomConfig":
        branches = []
        for rc_item in node.get("TaskList") or ():
            branches.append(
                _analyze_ast_node(
                    rc_item,
                    ldr=ldr,
                    target_dtype=target_dtype,
                    in_random=in_random,
                    param_seqs=param_seqs,
                    seen_tpls=seen_tpls,
                    seen_rand_before=seen_rand_before,
                    param_scope=param_scope,
                    local_floats=lf,
                )
            )
        return _merge_exclusive_branches(branches) if branches else (False, False, (), ())

    seq_parts: List[Any] = []
    for skey in ("OnStart", "TaskList", "ExecuteTaskList", "SuccessTaskList", "FailedTaskList", "DefaultTaskList"):
        sub = node.get(skey)
        if isinstance(sub, list):
            seq_parts.extend(sub)
        elif isinstance(sub, dict):
            seq_parts.append(sub)
    if not seq_parts:
        return False, False, (), ()
    return _analyze_ast_node(
        seq_parts,
        ldr=ldr,
        target_dtype=target_dtype,
        in_random=in_random,
        param_seqs=param_seqs,
        seen_tpls=seen_tpls,
        seen_rand_before=seen_rand_before,
        param_scope=param_scope,
        local_floats=lf,
    )


def _lookup_modifier_callbacks(ldr: Any, modifier_name: str, ability_name: str = "") -> Optional[List[Any]]:
    mod_dict = ldr.get_global_modifier(modifier_name)
    if not isinstance(mod_dict, Mapping):
        inner = ldr.get_inner_modifier(modifier_name)
        if inner and len(inner) >= 3 and isinstance(inner[2], Mapping):
            mod_dict = inner[2]
    if not isinstance(mod_dict, Mapping) and ability_name:
        ab = ldr.get_ability(ability_name)
        if isinstance(ab, Mapping):
            cand = (ab.get("Modifiers") or {}).get(modifier_name)
            if isinstance(cand, Mapping):
                mod_dict = cand
    if not isinstance(mod_dict, Mapping):
        return None
    cbs = mod_dict.get("_CallbackList") or ()
    return [cb.get("CallbackConfig") or () for cb in cbs if isinstance(cb, Mapping) and cb.get("CallbackConfig")]


def get_ability_retarget_profile(
    ability_name: str,
    modifier_name: str = "",
    damage_type: str = "",
) -> AbilityRetargetProfile:
    """按官方 ConfigAbility / GlobalModifier / GlobalTemplate AST 静态分类命中模式（纯确定性/纯随机/混合）。"""
    key = (str(ability_name or ""), str(modifier_name or ""), str(damage_type or ""))
    if key in _ABILITY_RETARGET_PROFILE_CACHE:
        return _ABILITY_RETARGET_PROFILE_CACHE[key]

    ldr = _get_retarget_ast_loader()
    found_ast = False
    res: Optional[Tuple[bool, bool, Tuple[str, ...], Tuple[str, ...]]] = None

    if key[1]:
        cb_lists = _lookup_modifier_callbacks(ldr, key[1], key[0])
        if cb_lists is not None:
            found_ast = True
            cb_res = [
                _analyze_ast_node(
                    cbl,
                    ldr=ldr,
                    target_dtype=key[2],
                    in_random=False,
                    param_seqs={},
                    seen_tpls=frozenset(),
                    seen_rand_before=False,
                )
                for cbl in cb_lists
            ]
            merged = _merge_exclusive_branches(cb_res) if cb_res else (False, False, (), ())
            if merged[0] or merged[1]:
                res = merged

    if res is None and key[0]:
        ab = ldr.get_ability(key[0])
        if isinstance(ab, Mapping):
            found_ast = True
            ab_floats = ldr.resolve_ability_local_dynamic_floats(ab)
            res = _analyze_ast_node(
                ab.get("OnStart") or (),
                ldr=ldr,
                target_dtype=key[2],
                in_random=False,
                param_seqs={},
                seen_tpls=frozenset(),
                seen_rand_before=False,
                local_floats=ab_floats,
            )
        else:
            cb_lists_ab = _lookup_modifier_callbacks(ldr, key[0])
            if cb_lists_ab is not None:
                found_ast = True
                cb_res = [
                    _analyze_ast_node(
                        cbl,
                        ldr=ldr,
                        target_dtype=key[2],
                        in_random=False,
                        param_seqs={},
                        seen_tpls=frozenset(),
                        seen_rand_before=False,
                    )
                    for cbl in cb_lists_ab
                ]
                res = _merge_exclusive_branches(cb_res) if cb_res else (False, False, (), ())
            else:
                tpl = ldr.get_global_template(key[0])
                if tpl is not None:
                    found_ast = True
                    res = _analyze_ast_node(
                        tpl,
                        ldr=ldr,
                        target_dtype=key[2],
                        in_random=False,
                        param_seqs={},
                        seen_tpls=frozenset({key[0]}),
                        seen_rand_before=False,
                    )

    if not found_ast or res is None:
        prof = AbilityRetargetProfile(mode="unknown")
    else:
        has_det, has_rand, leading, trailing = res
        if has_rand and not has_det:
            prof = AbilityRetargetProfile(mode="pure_random")
        elif has_det and not has_rand:
            prof = AbilityRetargetProfile(mode="pure_deterministic")
        elif has_rand and has_det:
            prof = AbilityRetargetProfile(
                mode="mixed",
                leading_det_scopes=leading,
                trailing_det_scopes=trailing,
            )
        else:
            prof = AbilityRetargetProfile(mode="pure_deterministic")

    _ABILITY_RETARGET_PROFILE_CACHE[key] = prof
    return prof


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
    v2_action_id: Optional[int] = None


@dataclass
class AhaTurnRecord:
    """从实机日志自动提取的阿哈回合（敌方弹射扣血 + 我方伴生微伤）。"""

    av: float
    enemy_damages: List[Tuple[int, float]] = field(default_factory=list)
    ally_chip_hits: List[str] = field(default_factory=list)
    ally_sp_gain_counts: Dict[str, int] = field(default_factory=dict)
    lethal_enemy_uids: Set[int] = field(default_factory=set)
    shielded_enemy_uids: Set[int] = field(default_factory=set)
    # 弹射序列（事件同序）：("dark", 敌方UID) / ("light", (我方名, UID, 是否忆灵))
    bounce_seq: List[Tuple[str, Any]] = field(default_factory=list)
    resolved_bounces: List[Tuple[str, str, bool]] = field(default_factory=list)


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
    # 阿哈弹射真值序列（按 OnDamage 时间顺序）：(kind, 目标名, 是否忆灵)
    v2_aha_bounces: Dict[float, List[Tuple[str, str, bool]]] = field(default_factory=dict)
    windwalk_enemy_uids: Set[int] = field(default_factory=set)
    windwalk_events: List[Tuple[float, int]] = field(default_factory=list)
    enemy_hp_at_turn_end: Dict[Tuple[float, str], float] = field(default_factory=dict)
    enemy_spawns: List[Tuple[float, int, str]] = field(default_factory=list)
    gluttony_enemy_names: Set[str] = field(default_factory=set)
    entry_element: Optional[str] = None
    entry_toughness: float = 10.0
    team_leader_name: Optional[str] = None
    player_obs_speeds: Dict[int, List[float]] = field(default_factory=dict)
    random_chance_triggers: List[Tuple[float, int]] = field(default_factory=list)
    enhanced_avatars: Set[int] = field(default_factory=set)
    enemy_action_delay_deltas: List[Tuple[float, int, float]] = field(default_factory=list)
    v2_enemy_advance_avs: Tuple[float, ...] = ()
    elation_rt_diags: List[Tuple[float, int, str, str]] = field(default_factory=list)
    enemy_shield_avs: Tuple[float, ...] = ()
    player_shield_avs: Tuple[float, ...] = ()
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
    gt_action_ids: Tuple[int, ...] = ()
    sim_action_ids: Tuple[int, ...] = ()
    ability_breakdown: Dict[str, Tuple[float, float]] = field(default_factory=dict)


@dataclass
class ActionDiffEntry:
    """按 (av, action_id) 分组的单动作伤害对比条目。"""

    av: float
    gt_action_id: Optional[int]
    sim_action_id: Optional[int]
    gt_total: float
    sim_total: float
    err: float
    gt_hits: int
    sim_hits: int
    attackers: List[str] = field(default_factory=list)
    abilities: List[str] = field(default_factory=list)
    breakdown: Dict[str, Tuple[float, float]] = field(default_factory=dict)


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
    action_diffs: List[ActionDiffEntry] = field(default_factory=list)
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
