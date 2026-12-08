# coding: utf-8
"""Free-Run 逐步交互式手动排轴控制器（Web 无状态重放 + 断点暂停快照）。"""
from __future__ import annotations

from typing import Any, Dict, List, Mapping, Optional, Sequence, Set, Tuple

from simulator.actions import ActionKind
from simulator.events import ActionExecuteEvent, DamageAppliedEvent, SpiritSummonedEvent
from simulator.freerun.plan import MemberPlan, PlanController, RotationPlan
from simulator.freerun.policy import (
    DecisionContext,
    PolicyController,
    TeamPolicy,
    UltWindow,
    _living_allies,
    _living_enemies,
    _norm_key,
    resolve_target,
)
from simulator.freerun.rng import CritMode, FreeRunRNG
from simulator.freerun.roster import MemberSpec
from simulator.freerun.runner import FreeRunConfig, parse_enemy_retarget_overrides, run_battle

from server.engine_cache import (
    build_roster_from_pre_battle,
    get_engine_assets,
    get_simulation_lock,
)
from server.textmap import get_textmap_dict

_WINDOW_LABELS: Mapping[str, str] = {
    UltWindow.BATTLE_START.value: "开战瞬间 AV=0",
    UltWindow.WAVE_START.value: "新波次入场",
    UltWindow.TURN_BEGIN.value: "回合开始后 / 出招前",
    UltWindow.AFTER_ACTION.value: "动作结算后",
    UltWindow.AFTER_ULTIMATE.value: "终结技结算后",
    UltWindow.AFTER_FOLLOWUP.value: "追击结算后",
    UltWindow.AFTER_INSERT.value: "派生/插入动作结算后",
    UltWindow.SUB_ACTION_END.value: "多动间隙",
    UltWindow.PRE_TURN_END.value: "回合结束前（Buff衰减前）",
    UltWindow.TURN_END.value: "回合结束后",
}


class _ManualPauseSignal(BaseException):
    """继承自 BaseException，确保穿透引擎内部 `except Exception` 安全暂停在决策点。"""

    def __init__(self, snapshot: Dict[str, Any]) -> None:
        super().__init__("manual_pause")
        self.snapshot = snapshot


def _action_label(action_type: str) -> str:
    low = str(action_type or "").lower()
    if "ultimate" in low:
        return "终结技"
    if "bpskill" in low or low == "skill":
        return "战技"
    if "normal" in low or "basic" in low:
        return "普攻"
    if "followup" in low or "insert" in low:
        return "追加攻击"
    if "servant" in low:
        return "忆灵技"
    return str(action_type or "行动")


def _safe_float(val: Any, default: float = 0.0) -> float:
    try:
        v = float(val)
        return v if v == v and abs(v) < 1e30 else default
    except Exception:
        return default


def _candidate_pool(sim: Any, ctrl: PolicyController, actor: Any, kind: ActionKind) -> Tuple[str, List[str]]:
    for_ally = ctrl._is_ally_target_skill(actor, kind)
    if for_ally is None:
        return "none", []
    if for_ally:
        kit = getattr(actor, "kit", None)
        t_infos = getattr(kit, "_skill_target_infos", None) if kit is not None else None
        avoid_self = False
        forbid_sv = False
        if isinstance(t_infos, Mapping) and hasattr(kit, "_resolve_control_skill_key"):
            ctrl_map = {
                ActionKind.BASIC: ("ControlSkill01", "Skill01"),
                ActionKind.SKILL: ("ControlSkill02", "Skill02"),
                ActionKind.ULTIMATE: ("ControlSkill03", "Skill03"),
                ActionKind.MEMOSPRITE_SKILL: ("ControlSkill01", "Skill01"),
            }
            ctrl_t, def_k = ctrl_map.get(kind, ("ControlSkill01", "Skill01"))
            try:
                sk_key = kit._resolve_control_skill_key(ctrl_t, def_k)
                t_info = t_infos.get(sk_key) or {}
                avoid_self = bool(t_info.get("AvoidSelf", False))
                forbid_sv = str(t_info.get("AllowFriendServant", "")) == "Forbidden"
            except Exception:
                pass
        allies = [
            str(e.name)
            for e in _living_allies(sim, include_memosprites=True)
            if (not avoid_self or e.name != actor.name)
            and (not forbid_sv or not getattr(e, "is_memosprite", False))
        ]
        return "ally", allies
    return "enemy", [str(e.name) for e in _living_enemies(sim)]


def capture_battlefield_snapshot(
    sim: Any,
    bridge: Any,
    timeline_so_far: Sequence[Mapping[str, Any]],
    total_damage: float,
    prompt: Optional[Dict[str, Any]],
    *,
    cleared: bool = False,
    team_wiped: bool = False,
    tmap: Optional[Mapping[str, Any]] = None,
) -> Dict[str, Any]:
    """抽取当前 VM 战场全量只读快照供暗色战术舞台渲染。"""
    tdict = tmap if tmap is not None else get_textmap_dict()
    avatars_dict = tdict.get("avatars") or {}
    snap = bridge.get_stage_snapshot() if bridge is not None else None
    cur_av = round(_safe_float(getattr(sim, "current_av", 0.0)), 2)
    cur_cyc = int(getattr(sim, "current_cycle", 0) or 0)
    wave_num = (int(snap.wave_index) + 1) if snap is not None else int(getattr(sim, "current_wave", 1) or 1)
    sp_mgr = getattr(sim, "sp", None)
    cur_sp = int(getattr(sp_mgr, "current_sp", 0) or 0)
    max_sp = int(getattr(sp_mgr, "max_sp", 5) or 5)
    el_pt = _safe_float(bridge.get_resource("__LEVEL__", "elation_points") if bridge is not None else 0.0)
    in_el = bool(snap.in_elation_time) if snap is not None else False
    active_ent = getattr(sim, "current_turn_entity", None)
    active_name = str(getattr(active_ent, "name", "") or "")

    allies_out: List[Dict[str, Any]] = []
    enemies_out: List[Dict[str, Any]] = []
    bar_items: List[Dict[str, Any]] = []

    for ent in getattr(sim, "entities", ()) or ():
        if getattr(ent, "_is_stage_controller", False):
            continue
        is_enemy = bool(getattr(ent, "is_enemy", False))
        is_countdown = bool(getattr(ent, "is_countdown", False))
        is_battle_event = bool(getattr(ent, "is_battle_event", False))
        cur_hp = _safe_float(getattr(ent, "current_hp", 0.0))
        max_hp = _safe_float(sim.port.max_hp(ent.name) if hasattr(sim, "port") else getattr(ent, "max_hp", 1.0), 1.0)
        alive = bool(cur_hp > 0.0 or getattr(ent, "is_infinite_hp", False))
        rem_av = _safe_float(getattr(ent, "remaining_av", 0.0))
        spd = _safe_float(getattr(ent, "speed", 0.0))

        if alive and getattr(ent, "have_action_delay", True) and rem_av < 1e8:
            av_meta = avatars_dict.get(str(int(getattr(ent, "avatar_id", 0) or 0))) or {}
            bar_items.append(
                {
                    "name": str(ent.name),
                    "is_enemy": is_enemy,
                    "is_countdown": is_countdown or is_battle_event,
                    "is_memosprite": bool(getattr(ent, "is_memosprite", False)),
                    "remaining_av": round(rem_av, 2),
                    "is_active": ent.name == active_name,
                    "element": str(getattr(ent, "element", "") or av_meta.get("element") or ""),
                    "avatar_id": int(getattr(ent, "avatar_id", 0) or 0),
                }
            )

        if is_countdown or is_battle_event:
            continue

        mods_raw = bridge.get_modifiers(ent.name) if bridge is not None else ()
        mods_out = [
            {
                "name": str(m.name),
                "layer": int(m.layer),
                "max_layer": int(m.max_layer),
                "life_time": round(float(m.life_time), 1) if m.life_time is not None else None,
                "caster": str(m.caster_id),
            }
            for m in mods_raw
        ]

        if not is_enemy:
            aid = int(getattr(ent, "avatar_id", 0) or 0)
            av_meta = avatars_dict.get(str(aid)) or {}
            max_en = _safe_float(getattr(ent, "max_energy", 0.0))
            cur_en = _safe_float(getattr(ent, "energy", 0.0))
            can_ult = bool(alive and hasattr(sim, "can_cast_ultimate") and sim.can_cast_ultimate(ent.name))
            allies_out.append(
                {
                    "name": str(ent.name),
                    "avatar_id": aid,
                    "element": str(getattr(ent, "element", "") or av_meta.get("element") or "Physical"),
                    "path": str(getattr(ent, "path", "") or av_meta.get("path") or "Warrior"),
                    "is_memosprite": bool(getattr(ent, "is_memosprite", False)),
                    "master_name": getattr(ent, "master_name", None),
                    "alive": alive,
                    "current_hp": round(cur_hp, 1),
                    "max_hp": round(max(1.0, max_hp), 1),
                    "shield": round(_safe_float(getattr(ent, "shield", 0.0)), 1),
                    "energy": round(cur_en, 1),
                    "max_energy": round(max_en, 1),
                    "can_ult": can_ult,
                    "speed": round(spd, 2),
                    "remaining_av": round(rem_av, 2) if rem_av < 1e8 else None,
                    "modifiers": mods_out,
                }
            )
        else:
            if not alive:
                continue
            enemies_out.append(
                {
                    "name": str(ent.name),
                    "is_boss": bool(getattr(ent, "is_boss", False)),
                    "alive": alive,
                    "current_hp": round(cur_hp, 1),
                    "max_hp": round(max(1.0, max_hp), 1),
                    "shield": round(_safe_float(getattr(ent, "shield", 0.0)), 1),
                    "current_toughness": round(_safe_float(getattr(ent, "current_toughness", 0.0)), 1),
                    "max_toughness": round(_safe_float(getattr(ent, "max_toughness", 0.0)), 1),
                    "is_broken": bool(getattr(ent, "is_broken", False)),
                    "weaknesses": [str(w) for w in (getattr(ent, "weaknesses", ()) or ())],
                    "speed": round(spd, 2),
                    "remaining_av": round(rem_av, 2) if rem_av < 1e8 else None,
                    "modifiers": mods_out,
                }
            )

    bar_items.sort(key=lambda x: (0 if x["is_active"] else 1, x["remaining_av"]))

    return {
        "av": cur_av,
        "cycle": cur_cyc,
        "wave": wave_num,
        "sp": cur_sp,
        "max_sp": max_sp,
        "elation_points": round(el_pt, 1),
        "in_elation_time": in_el,
        "total_damage": round(total_damage, 2),
        "cleared": bool(cleared),
        "team_wiped": bool(team_wiped),
        "active_actor": active_name,
        "allies": allies_out,
        "enemies": enemies_out,
        "action_bar": bar_items[:12],
        "timeline": list(timeline_so_far),
        "prompt": prompt,
    }


class ManualStepController(PlanController):
    """Web 逐步手操控制器：先重放前缀/已确认决策，再在首个待决策窗口抛出 `_ManualPauseSignal`。"""

    def __init__(
        self,
        *,
        prefix_plan: Optional[RotationPlan] = None,
        prefix_until_seq: int = 0,
        decisions: Sequence[Mapping[str, Any]] = (),
        auto_finish: bool = False,
        tmap: Optional[Mapping[str, Any]] = None,
    ) -> None:
        super().__init__(prefix_plan if prefix_plan is not None else RotationPlan(), base_policy=TeamPolicy())
        self.prefix_plan = prefix_plan
        self.prefix_until_seq = max(0, int(prefix_until_seq))
        self.decisions = [dict(d) for d in (decisions or ())]
        self.auto_finish = bool(auto_finish)
        self.tmap = tmap if tmap is not None else get_textmap_dict()

        self._cursor: int = 0
        self._declined_ult_fingerprints: Set[Tuple[Any, ...]] = set()
        self._executed_action_count: int = 0
        self._total_damage: float = 0.0
        self._timeline_so_far: List[Dict[str, Any]] = []
        self._action_idx_by_aid: Dict[int, int] = {}
        self.recorded_decisions: List[Dict[str, Any]] = []
        self._manual_hook_bus_id: Optional[int] = None

    def bind(self, sim: Any) -> "ManualStepController":
        super().bind(sim)
        bus = getattr(sim, "event_bus", None)
        if bus is not None and id(bus) != self._manual_hook_bus_id:

            def _on_act(ev: ActionExecuteEvent) -> None:
                self._executed_action_count += 1
                ent = sim.get_entity(ev.actor_name) if hasattr(sim, "get_entity") else None
                is_enemy = bool(getattr(ent, "is_enemy", False)) if ent is not None else False
                is_be = bool(getattr(ent, "is_battle_event", False)) if ent is not None else False
                side = "system" if is_be else ("enemy" if is_enemy else "ally")
                sk_id = int(getattr(ev, "skill_config_id", 0) or 0)
                sk_meta = ((self.tmap.get("skills") or {}).get(str(sk_id)) or {}) if sk_id > 0 else {}
                sk_name = str(sk_meta.get("name") or _action_label(str(ev.action_type)))
                sp_mgr = getattr(sim, "sp", None)
                row = {
                    "seq": len(self._timeline_so_far) + 1,
                    "av": round(_safe_float(ev.av), 2),
                    "cycle": int(ev.cycle),
                    "wave": int(getattr(sim, "current_wave", 1) or 1),
                    "side": side,
                    "actor": str(ev.actor_name),
                    "is_enemy": is_enemy,
                    "is_ult": str(ev.action_type).startswith("Ultimate"),
                    "action_type": str(ev.action_type),
                    "skill_id": sk_id,
                    "skill_name": sk_name,
                    "damage": 0.0,
                    "sp_after": int(getattr(sp_mgr, "current_sp", 0) or 0) if sp_mgr is not None else None,
                }
                idx = len(self._timeline_so_far)
                self._timeline_so_far.append(row)
                aid = int(getattr(ev, "action_id", 0) or 0)
                if aid > 0:
                    self._action_idx_by_aid[aid] = idx

            def _on_dmg(ev: DamageAppliedEvent) -> None:
                tgt = sim.get_entity(ev.target_name)
                atk = sim.get_entity(ev.attacker_name)
                if tgt is None or not getattr(tgt, "is_enemy", False):
                    return
                if atk is not None and getattr(atk, "is_enemy", False):
                    return
                dmg = max(0.0, _safe_float(ev.damage))
                if dmg <= 0.0:
                    return
                self._total_damage += dmg
                aid = int(getattr(ev, "action_id", 0) or 0)
                idx = self._action_idx_by_aid.get(aid)
                if idx is not None:
                    self._timeline_so_far[idx]["damage"] = round(self._timeline_so_far[idx]["damage"] + dmg, 2)

            bus.subscribe(ActionExecuteEvent, _on_act)
            bus.subscribe(DamageAppliedEvent, _on_dmg)
            self._manual_hook_bus_id = id(bus)
        return self

    def _in_prefix_mode(self) -> bool:
        return self.prefix_plan is not None and self._executed_action_count < self.prefix_until_seq

    def _pause(self, prompt: Dict[str, Any]) -> None:
        bridge = self._ensure_bridge()
        snap = capture_battlefield_snapshot(
            self.sim,
            bridge,
            self._timeline_so_far,
            self._total_damage,
            prompt,
            tmap=self.tmap,
        )
        raise _ManualPauseSignal(snap)

    def _resolve_target_tuple(
        self,
        actor: Any,
        kind: ActionKind,
        ctx: DecisionContext,
        target_name: Optional[str],
    ) -> Optional[Tuple[str, ...]]:
        side, cands = _candidate_pool(self.sim, self, actor, kind)
        if side == "none" or not cands:
            return None
        if target_name:
            if target_name in cands:
                return (target_name,)
            resolved = resolve_target(target_name, ctx, for_ally=(side == "ally"))
            if resolved and resolved in cands:
                return (resolved,)
        return (cands[0],)

    def _record_decision(self, payload: Dict[str, Any]) -> None:
        self.recorded_decisions.append(payload)

    def decide_turn_action(
        self,
        actor: Any,
        *,
        is_natural_turn: bool = True,
    ) -> Optional[Tuple[Optional[ActionKind], Optional[Tuple[str, ...]]]]:
        if actor is None or getattr(actor, "is_enemy", False) or getattr(actor, "is_countdown", False):
            return None

        if self._in_prefix_mode():
            dec = super().decide_turn_action(actor, is_natural_turn=is_natural_turn)
            if dec is not None and dec[0] is not None:
                self._record_decision(
                    {
                        "kind": "turn",
                        "actor": str(actor.name),
                        "action": "skill" if dec[0] == ActionKind.SKILL else "basic",
                        "target": dec[1][0] if dec[1] else None,
                        "turn_index": self._turn_counts.get(actor.name, 1),
                    }
                )
            return dec

        kit = getattr(actor, "kit", None)
        sp_cost = 1
        if kit is not None:
            try:
                sp_cost = int(kit.definition(ActionKind.SKILL).cost.sp)
            except Exception:
                sp_cost = 1
        can_skill = bool(sp_cost <= 0 or self.sim.can_consume_sp(actor.name, sp_cost))
        skill_side, skill_cands = _candidate_pool(self.sim, self, actor, ActionKind.SKILL)
        basic_side, basic_cands = _candidate_pool(self.sim, self, actor, ActionKind.BASIC)

        if self._cursor < len(self.decisions):
            dec_item = self.decisions[self._cursor]
            if dec_item.get("kind") == "turn":
                self._cursor += 1
                self.global_step += 1
                t_cnt = self._turn_counts.get(actor.name, 0) + 1
                self._turn_counts[actor.name] = t_cnt
                raw_act = str(dec_item.get("action") or "basic").lower()
                kind = ActionKind.SKILL if (raw_act in ("skill", "e") and can_skill) else ActionKind.BASIC
                bridge = self._ensure_bridge()
                ctx = DecisionContext(
                    sim=self.sim,
                    bridge=bridge,
                    actor=actor,
                    turn_count=t_cnt,
                    global_step=self.global_step,
                    is_natural_turn=is_natural_turn,
                    window="turn_action",
                    turn_actor_name=actor.name,
                )
                tgts = self._resolve_target_tuple(actor, kind, ctx, dec_item.get("target"))
                self._record_decision(
                    {
                        "kind": "turn",
                        "actor": str(actor.name),
                        "action": "skill" if kind == ActionKind.SKILL else "basic",
                        "target": tgts[0] if tgts else None,
                        "turn_index": t_cnt,
                    }
                )
                return kind, tgts

        if self.auto_finish:
            dec = super().decide_turn_action(actor, is_natural_turn=is_natural_turn)
            if dec is not None and dec[0] is not None:
                if dec[0] == ActionKind.SKILL and not can_skill:
                    dec = (ActionKind.BASIC, dec[1])
                self._record_decision(
                    {
                        "kind": "turn",
                        "actor": str(actor.name),
                        "action": "skill" if dec[0] == ActionKind.SKILL else "basic",
                        "target": dec[1][0] if dec[1] else None,
                        "turn_index": self._turn_counts.get(actor.name, 1),
                    }
                )
            return dec

        self._pause(
            {
                "kind": "turn_action",
                "actor": str(actor.name),
                "is_natural_turn": bool(is_natural_turn),
                "sp_cost": sp_cost,
                "can_skill": can_skill,
                "skill_target_side": skill_side,
                "skill_targets": skill_cands,
                "basic_target_side": basic_side,
                "basic_targets": basic_cands,
                "turn_index": self._turn_counts.get(actor.name, 0) + 1,
            }
        )
        return None

    def decide_insert_action(
        self,
        actor_name: str,
    ) -> Optional[Tuple[Optional[ActionKind], Optional[Tuple[str, ...]]]]:
        if self.sim is None:
            return None
        ent = self.sim.get_entity(actor_name)
        if ent is None or getattr(ent, "is_battle_event", False):
            return None

        is_ctrl_sv = bool(
            getattr(ent, "is_memosprite", False) and getattr(getattr(ent, "kit", None), "is_player_controlled", False)
        )
        in_hold = bool(getattr(getattr(self.sim, "scheduler", None), "continuous_action_hold", False))
        if not is_ctrl_sv and not in_hold:
            if (
                getattr(ent, "is_enemy", False)
                or getattr(ent, "is_countdown", False)
                or getattr(ent, "is_memosprite", False)
            ):
                return None
            return self.decide_turn_action(ent, is_natural_turn=False)

        if self._in_prefix_mode() or self.auto_finish:
            return PolicyController.decide_insert_action(self, actor_name)

        skill_side, skill_cands = _candidate_pool(self.sim, self, ent, ActionKind.SKILL)
        basic_side, basic_cands = _candidate_pool(self.sim, self, ent, ActionKind.BASIC)

        if self._cursor < len(self.decisions):
            dec_item = self.decisions[self._cursor]
            if dec_item.get("kind") == "insert":
                self._cursor += 1
                raw_act = str(dec_item.get("action") or "stop").lower()
                if in_hold and not is_ctrl_sv and raw_act in ("stop", "n", "pass"):
                    return None
                kind = ActionKind.SKILL if raw_act in ("skill", "e") else ActionKind.BASIC
                bridge = self._ensure_bridge()
                ctx = DecisionContext(
                    sim=self.sim,
                    bridge=bridge,
                    actor=ent,
                    turn_count=self._turn_counts.get(ent.name, 0),
                    global_step=self.global_step,
                    is_natural_turn=False,
                    window="insert_action",
                    turn_actor_name=ent.name,
                )
                tgts = self._resolve_target_tuple(ent, kind, ctx, dec_item.get("target"))
                return kind, tgts

        self._pause(
            {
                "kind": "insert_action",
                "actor": str(ent.name),
                "is_memosprite": is_ctrl_sv,
                "allow_stop": bool(in_hold and not is_ctrl_sv),
                "can_skill": True,
                "skill_target_side": skill_side,
                "skill_targets": skill_cands,
                "basic_target_side": basic_side,
                "basic_targets": basic_cands,
            }
        )
        return None

    def decide_ultimates(
        self,
        ready_entities: Sequence[Any],
    ) -> Optional[Sequence[Tuple[str, Optional[Tuple[str, ...]]]]]:
        if not ready_entities or not getattr(self.sim, "auto_ult", True):
            return []

        if self._in_prefix_mode():
            chosen = super().decide_ultimates(ready_entities) or []
            if chosen:
                window_val = str(getattr(self.sim, "_ult_window", UltWindow.AFTER_ACTION.value) or UltWindow.AFTER_ACTION.value)
                self._record_decision(
                    {
                        "kind": "ult",
                        "window": window_val,
                        "casts": [
                            {"actor": uname, "target": utgt[0] if utgt else None}
                            for uname, utgt in chosen
                        ],
                    }
                )
            return chosen

        window_val = str(getattr(self.sim, "_ult_window", UltWindow.AFTER_ACTION.value) or UltWindow.AFTER_ACTION.value)
        cur_turn_ent = getattr(self.sim, "current_turn_entity", None)
        raw_window_actor = str(getattr(self.sim, "_ult_window_actor", None) or "")
        turn_actor = str(getattr(cur_turn_ent, "name", "") or raw_window_actor)
        trigger_actor = raw_window_actor or turn_actor

        fp = (
            int(getattr(self.sim, "_action_seq", 0) or 0),
            window_val,
            turn_actor,
            trigger_actor,
            tuple((e.name, round(_safe_float(getattr(e, "energy", 0.0)), 1)) for e in ready_entities),
        )
        if fp in self._declined_ult_fingerprints:
            return []

        if self._cursor < len(self.decisions):
            dec_item = self.decisions[self._cursor]
            if dec_item.get("kind") == "ult":
                self._cursor += 1
                raw_casts = dec_item.get("casts") or []
                if not raw_casts:
                    self._declined_ult_fingerprints.add(fp)
                    return []
                bridge = self._ensure_bridge()
                ready_by_name = {e.name: e for e in ready_entities}
                chosen_out: List[Tuple[str, Optional[Tuple[str, ...]]]] = []
                for c in raw_casts:
                    cname = str(c.get("actor") or "")
                    ent = ready_by_name.get(cname)
                    if ent is None:
                        for re in ready_entities:
                            if _norm_key(re.name) == _norm_key(cname):
                                ent = re
                                break
                    if ent is None:
                        continue
                    ctx = DecisionContext(
                        sim=self.sim,
                        bridge=bridge,
                        actor=ent,
                        turn_count=self._turn_counts.get(ent.name, 0),
                        global_step=self.global_step,
                        is_natural_turn=False,
                        window=window_val,
                        turn_actor_name=turn_actor,
                        trigger_actor_name=trigger_actor,
                    )
                    tgt = self._resolve_target_tuple(ent, ActionKind.ULTIMATE, ctx, c.get("target"))
                    chosen_out.append((ent.name, tgt))
                self._record_decision(
                    {
                        "kind": "ult",
                        "window": window_val,
                        "casts": [
                            {"actor": uname, "target": utgt[0] if utgt else None}
                            for uname, utgt in chosen_out
                        ],
                    }
                )
                return chosen_out

        if self.auto_finish:
            chosen = super().decide_ultimates(ready_entities) or []
            if chosen:
                self._record_decision(
                    {
                        "kind": "ult",
                        "window": window_val,
                        "casts": [
                            {"actor": uname, "target": utgt[0] if utgt else None}
                            for uname, utgt in chosen
                        ],
                    }
                )
            return chosen

        ready_opts: List[Dict[str, Any]] = []
        for ent in ready_entities:
            side, cands = _candidate_pool(self.sim, self, ent, ActionKind.ULTIMATE)
            ready_opts.append(
                {
                    "actor": str(ent.name),
                    "energy": round(_safe_float(getattr(ent, "energy", 0.0)), 1),
                    "max_energy": round(_safe_float(getattr(ent, "max_energy", 120.0)), 1),
                    "target_side": side,
                    "candidates": cands,
                }
            )

        self._pause(
            {
                "kind": "ultimate_window",
                "window": window_val,
                "window_label": _WINDOW_LABELS.get(window_val, window_val),
                "turn_actor": turn_actor,
                "trigger_actor": trigger_actor,
                "ready_ults": ready_opts,
            }
        )
        return []


def synthesize_plan_from_manual_decisions(
    team_names: Sequence[str],
    recorded_decisions: Sequence[Mapping[str, Any]],
    *,
    base_plan: Optional[RotationPlan] = None,
) -> Dict[str, Any]:
    """将手操过程中确认的操作转译为结构化 `RotationPlan`（可带回行动轴工坊继续精调/优化）。"""
    turn_actions: Dict[str, Dict[int, str]] = {str(n): {} for n in team_names}
    turn_targets: Dict[str, Dict[int, str]] = {str(n): {} for n in team_names}
    ult_targets: Dict[str, Dict[int, str]] = {str(n): {} for n in team_names}
    turn_counters: Dict[str, int] = {}
    ult_counters: Dict[str, int] = {}

    for item in recorded_decisions or ():
        kind = str(item.get("kind") or "")
        if kind == "turn":
            actor = str(item.get("actor") or "")
            if actor not in turn_actions:
                continue
            idx = int(item.get("turn_index") or (turn_counters.get(actor, 0) + 1))
            turn_counters[actor] = idx
            turn_actions[actor][idx] = "skill" if str(item.get("action")).lower() in ("skill", "e") else "basic"
            if item.get("target"):
                turn_targets[actor][idx] = str(item["target"])
        elif kind == "ult":
            for cast in item.get("casts") or ():
                actor = str(cast.get("actor") or "")
                if actor not in ult_targets:
                    continue
                uidx = ult_counters.get(actor, 0) + 1
                ult_counters[actor] = uidx
                if cast.get("target"):
                    ult_targets[actor][uidx] = str(cast["target"])

    members: List[MemberPlan] = []
    for name in team_names:
        base_mp = base_plan.get_member(name) if base_plan is not None else None
        merged_actions = dict(base_mp.actions) if base_mp is not None else {}
        merged_actions.update(turn_actions.get(name, {}))
        merged_targets = dict(base_mp.targets) if base_mp is not None else {}
        merged_targets.update(turn_targets.get(name, {}))
        merged_ut = dict(base_mp.ult_targets) if base_mp is not None else {}
        merged_ut.update(ult_targets.get(name, {}))
        members.append(
            MemberPlan(
                member=name,
                rotation=base_mp.rotation if base_mp is not None else "skill-every-3",
                actions=merged_actions,
                targets=merged_targets,
                default_target=base_mp.default_target if base_mp is not None else None,
                ult_targets=merged_ut,
                ult_delays=dict(base_mp.ult_delays) if base_mp is not None else {},
                auto_ult=base_mp.auto_ult if base_mp is not None else True,
            )
        )

    plan = RotationPlan(
        members=tuple(members),
        aim=base_plan.aim if base_plan is not None else "boss",
        ult_order=base_plan.ult_order if base_plan is not None else None,
        lock=base_plan.lock if base_plan is not None else None,
    )
    return plan.to_canonical_dict()


def run_manual_until_pause(request_data: Mapping[str, Any]) -> Dict[str, Any]:
    """按前缀计划与已选决策列表推进单场手动战斗，直至下一个待决策断点或战斗结束。"""
    assets = get_engine_assets()
    tmap = get_textmap_dict()
    stage_id = int(request_data["stage_id"])
    pre_battle_team = request_data.get("pre_battle_team") or []
    roster = build_roster_from_pre_battle(pre_battle_team, source="manual")
    member_names = [str(pb.get("name") or f"UID_{pb.get('uid')}") for pb in pre_battle_team if isinstance(pb, Mapping)]
    if not member_names:
        raise ValueError("pre_battle_team 不能为空。")

    extra_buffs = tuple(int(x) for x in (request_data.get("extra_maze_buff_ids") or ()))
    seed = int(request_data.get("seed") or 42)
    crit_mode_str = str(request_data.get("crit_mode") or "expected").lower()
    crit_mode = CritMode(crit_mode_str) if crit_mode_str in ("expected", "sample", "always", "never") else CritMode.EXPECTED
    av_budget = float(request_data.get("av_budget") or 450.0)
    max_cycles_raw = request_data.get("max_cycles")
    max_cycles = int(max_cycles_raw) if max_cycles_raw is not None else None
    entry_element = request_data.get("entry_element")
    entry_toughness = float(request_data["entry_toughness"]) if request_data.get("entry_toughness") is not None else 10.0
    team_leader = str(request_data.get("team_leader") or "").strip() or None
    enemy_retarget_overrides = parse_enemy_retarget_overrides(request_data.get("enemy_retarget_overrides"))

    raw_prefix_plan = request_data.get("prefix_plan")
    prefix_plan = RotationPlan.from_dict(raw_prefix_plan) if isinstance(raw_prefix_plan, Mapping) else None
    prefix_until_seq = int(request_data.get("prefix_until_seq") or 0)
    decisions = request_data.get("decisions") or ()
    auto_finish = bool(request_data.get("auto_finish", False))

    ctrl = ManualStepController(
        prefix_plan=prefix_plan,
        prefix_until_seq=prefix_until_seq,
        decisions=decisions,
        auto_finish=auto_finish,
        tmap=tmap,
    )
    tech_raw = request_data.get("technique_users")
    tech_set = {str(x) for x in tech_raw} if isinstance(tech_raw, list) else None
    member_specs = tuple(
        MemberSpec(
            member=name,
            use_technique=(name in tech_set) if tech_set is not None else True,
        )
        for name in member_names
    )
    cfg = FreeRunConfig(
        stage_id=stage_id,
        members=member_specs,
        extra_maze_buff_ids=extra_buffs,
        crit_mode=crit_mode,
        seed=seed,
        av_budget=av_budget,
        max_cycles=max_cycles,
        use_v2_roster=False,
        entry_element=entry_element,
        entry_toughness=entry_toughness,
        team_leader=team_leader,
        enemy_retarget_overrides=enemy_retarget_overrides,
    )

    with get_simulation_lock():
        try:
            res = run_battle(
                cfg,
                roster=roster,
                db=assets.char_db,
                loader=assets.loader,
                stage_factory=assets.stage_factory,
                controller=ctrl,
                rng_ctrl=FreeRunRNG(seed=seed, crit_mode=crit_mode),
            )
            bridge = ctrl._ensure_bridge()
            snap = capture_battlefield_snapshot(
                ctrl.sim,
                bridge,
                ctrl._timeline_so_far,
                ctrl._total_damage,
                None,
                cleared=res.cleared,
                team_wiped=res.team_wiped,
                tmap=tmap,
            )
            return {
                "status": "finished",
                "state": snap,
                "decisions_consumed": ctrl._cursor,
                "recorded_decisions": ctrl.recorded_decisions,
                "derived_plan": synthesize_plan_from_manual_decisions(
                    member_names,
                    ctrl.recorded_decisions,
                    base_plan=prefix_plan,
                ),
            }
        except _ManualPauseSignal as paused:
            return {
                "status": "awaiting_decision",
                "state": paused.snapshot,
                "decisions_consumed": ctrl._cursor,
                "recorded_decisions": ctrl.recorded_decisions,
                "derived_plan": synthesize_plan_from_manual_decisions(
                    member_names,
                    ctrl.recorded_decisions,
                    base_plan=prefix_plan,
                ),
            }
