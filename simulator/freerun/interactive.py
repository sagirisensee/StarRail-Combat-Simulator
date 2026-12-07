# coding: utf-8
"""Free-Run 交互式手操控制器与实时战斗 HUD。

允许用户像实际操作回合制战斗一样在每个合法决策窗口手动决定：
- 自然回合 / 追加回合选择 战技 (`e`) 或 普攻 (`a`) 及任意可选目标；
- 受控忆灵（如死龙）与连续战技连段选择技能与目标；
- 任意终结技可插队窗口（开战、切波、回合初、动作后、多动间隙、回合末前后）决定放谁的大招、顺序及目标，或憋大不放；
- 随时查看实时面板/跑道/韧性 (`s`)、任意单位 Buff/层数/剩余回合 (`m <单位>`)、交由策略接管 (`auto`) 或提前退出 (`q`)。
"""
from __future__ import annotations

from typing import Any, Callable, Dict, List, Mapping, Optional, Sequence, Set, Tuple

from simulator.actions import ActionKind
from simulator.db.character_db import CharacterDB
from simulator.freerun.policy import (
    DecisionContext,
    PolicyController,
    TeamPolicy,
    UltWindow,
    _is_alive,
    _living_allies,
    _living_enemies,
    _norm_key,
    resolve_target,
)
from simulator.freerun.runner import BattleResult, FreeRunConfig, _normalize_policy, run_battle
from simulator.vm.loader import GameDataLoader
from simulator.vm.stage_factory import StageFactory
from simulator.vm.state_bridge import StateBridge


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


def format_battle_hud(
    sim: Any,
    bridge: StateBridge,
    *,
    heading: str = "",
) -> str:
    """格式化当前战场状态 HUD（AV/Cycle/Wave/SP、我方编号表、敌方编号表）。"""
    snap = bridge.get_stage_snapshot()
    cur_av = float(getattr(sim, "current_av", 0.0) or 0.0)
    cur_cyc = int(getattr(sim, "current_cycle", 0) or 0)
    wave_num = (int(snap.wave_index) + 1) if snap is not None else int(getattr(sim, "current_wave", 1) or 1)
    sp_mgr = getattr(sim, "sp", None)
    cur_sp = int(getattr(sp_mgr, "current_sp", 0) or 0)
    max_sp = int(getattr(sp_mgr, "max_sp", 5) or 5)
    el_pt = bridge.get_resource("__LEVEL__", "elation_points")
    in_el = bool(snap.in_elation_time) if snap is not None else False

    lines: List[str] = []
    if heading:
        lines.append(f"=== {heading} ===")
    el_str = f" | 笑点={el_pt:.0f}{'[阿哈时刻]' if in_el else ''}" if (el_pt > 0.0 or in_el) else ""
    lines.append(f"  AV={cur_av:.2f} | Cycle={cur_cyc} | Wave={wave_num} | SP={cur_sp}/{max_sp}{el_str}")

    lines.append("  [我方]")
    for idx, ent in enumerate(_living_allies(sim, include_memosprites=True)):
        max_hp = float(sim.port.max_hp(ent.name)) if hasattr(sim, "port") else float(ent.max_hp)
        cur_hp = float(ent.current_hp)
        hp_pct = (cur_hp / max_hp * 100.0) if max_hp > 0.0 else 0.0
        max_en = float(getattr(ent, "max_energy", 0.0) or 0.0)
        cur_en = float(getattr(ent, "energy", 0.0) or 0.0)
        ready_mark = " ★满能" if hasattr(sim, "can_cast_ultimate") and sim.can_cast_ultimate(ent.name) else ""
        en_str = f"EN={cur_en:.0f}/{max_en:.0f}{ready_mark}" if max_en > 0.0 else "EN=-"
        memo_tag = "[忆]" if getattr(ent, "is_memosprite", False) else ""
        rem_av = float(getattr(ent, "remaining_av", 0.0) or 0.0)
        rem_str = f"{rem_av:.1f}" if rem_av < 1e9 else "∞"
        lines.append(
            f"    [{idx}] {ent.name}{memo_tag:<4s} | HP={cur_hp:,.0f}/{max_hp:,.0f} ({hp_pct:.0f}%) | {en_str} | 距动={rem_str}"
        )

    lines.append("  [敌方]")
    for idx, ent in enumerate(_living_enemies(sim)):
        max_hp = float(sim.port.max_hp(ent.name)) if hasattr(sim, "port") else float(ent.max_hp)
        cur_hp = float(ent.current_hp)
        hp_pct = (cur_hp / max_hp * 100.0) if max_hp > 0.0 else 0.0
        max_t = float(getattr(ent, "max_toughness", 0.0) or 0.0)
        cur_t = float(getattr(ent, "current_toughness", 0.0) or 0.0)
        brk_tag = " [破韧]" if getattr(ent, "is_broken", False) else ""
        boss_tag = " [Boss]" if getattr(ent, "is_boss", False) else ""
        weak = "/".join(getattr(ent, "weaknesses", ()) or ())
        weak_str = f" 弱[{weak}]" if weak else ""
        rem_av = float(getattr(ent, "remaining_av", 0.0) or 0.0)
        rem_str = f"{rem_av:.1f}" if rem_av < 1e9 else "∞"
        lines.append(
            f"    [{idx}] {ent.name}{boss_tag} | HP={cur_hp:,.0f}/{max_hp:,.0f} ({hp_pct:.0f}%) | "
            f"韧={cur_t:.0f}/{max_t:.0f}{brk_tag}{weak_str} | 距动={rem_str}"
        )
    return "\n".join(lines)


def format_entity_modifiers(sim: Any, bridge: StateBridge, target_ref: str) -> str:
    """查看指定单位当前激活的 Modifier（Buff/Debuff 层数、剩余回合、来源）。"""
    allies = _living_allies(sim, include_memosprites=True)
    enemies = _living_enemies(sim)
    q = str(target_ref or "").strip()
    ent: Any = None
    low = q.lower()
    if q.isdigit():
        idx = int(q)
        if 0 <= idx < len(allies):
            ent = allies[idx]
        elif 0 <= idx < len(enemies):
            ent = enemies[idx]
    elif low.startswith("e") and low[1:].isdigit():
        idx = int(low[1:])
        if 0 <= idx < len(enemies):
            ent = enemies[idx]
    elif low.startswith("a") and low[1:].isdigit():
        idx = int(low[1:])
        if 0 <= idx < len(allies):
            ent = allies[idx]
    else:
        ent = sim.get_entity(q)
        if ent is None:
            nq = _norm_key(q)
            for cand in allies + enemies:
                if _norm_key(cand.name) == nq or (nq and nq in _norm_key(cand.name)):
                    ent = cand
                    break
    if ent is None:
        return f"  (未找到单位: {target_ref!r}，可用编号 0..{max(0, len(allies)-1)} 或 e0..e{max(0, len(enemies)-1)} 或名字)"

    mods = bridge.get_modifiers(ent.name)
    if not mods:
        return f"  [{ent.name}] 当前无激活 Modifier"
    lines = [f"  [{ent.name}] 当前 Modifier ({len(mods)} 项):"]
    for m in mods:
        life_str = f"{m.life_time:g}" if m.life_time is not None else "∞"
        lines.append(f"    - {m.name} | 层={m.layer}/{m.max_layer} | 剩余={life_str} | 来源={m.caster_id}")
    return "\n".join(lines)


class InteractiveController(PolicyController):
    """逐步交互式手动战斗控制器（可嵌入 CLI 或测试替身 I/O）。"""

    def __init__(
        self,
        team_policy: Optional[TeamPolicy] = None,
        *,
        input_fn: Callable[[str], str] = input,
        output_fn: Callable[[str], None] = print,
        auto_skip_single_target: bool = True,
    ) -> None:
        super().__init__(team_policy)
        self.input_fn = input_fn
        self.output_fn = output_fn
        self.auto_skip_single_target = bool(auto_skip_single_target)
        self.auto_takeover: bool = False
        self.should_stop: bool = False
        self.recorded_decisions: List[Dict[str, Any]] = []
        self._declined_ult_fingerprints: Set[Tuple[Any, ...]] = set()

    def _safe_input(self, prompt: str) -> Optional[str]:
        try:
            return self.input_fn(prompt)
        except EOFError:
            self.auto_takeover = True
            self.output_fn("[输入结束，后续交由自动策略接管]")
            return None

    def _candidate_pool(self, actor: Any, kind: ActionKind) -> Tuple[Optional[bool], List[Any]]:
        for_ally = self._is_ally_target_skill(actor, kind)
        if for_ally is None:
            return None, []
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
                sk_key = kit._resolve_control_skill_key(ctrl_t, def_k)
                t_info = t_infos.get(sk_key) or {}
                avoid_self = bool(t_info.get("AvoidSelf", False))
                forbid_sv = str(t_info.get("AllowFriendServant", "")) == "Forbidden"
            allies = [
                e
                for e in _living_allies(self.sim, include_memosprites=True)
                if (not avoid_self or e.name != actor.name)
                and (not forbid_sv or not getattr(e, "is_memosprite", False))
            ]
            return True, allies
        return False, _living_enemies(self.sim)

    def _resolve_interactive_target(
        self,
        actor: Any,
        kind: ActionKind,
        ctx: DecisionContext,
        inline_token: Optional[str],
    ) -> Optional[Tuple[str, ...]]:
        for_ally, cands = self._candidate_pool(actor, kind)
        if for_ally is None or not cands:
            return None

        if inline_token is not None and inline_token.strip():
            tok = inline_token.strip()
            if tok.isdigit():
                idx = int(tok)
                if 0 <= idx < len(cands):
                    return (str(cands[idx].name),)
            resolved = resolve_target(tok, ctx, for_ally=for_ally)
            if resolved and any(c.name == resolved for c in cands):
                return (resolved,)
            self.output_fn(f"  [提示] 目标 {tok!r} 无效，请重新选择。")

        if len(cands) == 1 and self.auto_skip_single_target and not inline_token:
            return (str(cands[0].name),)

        side_label = "友方目标" if for_ally else "敌方目标"
        opts = "  ".join(f"[{i}] {e.name}" for i, e in enumerate(cands))
        self.output_fn(f"  请选择{side_label}: {opts}")
        bridge = self._ensure_bridge()
        while True:
            raw = self._safe_input("  目标编号/名称 (回车默认 [0]): ")
            if raw is None or self.auto_takeover:
                return (str(cands[0].name),)
            s = raw.strip()
            low = s.lower()
            if not s:
                return (str(cands[0].name),)
            if low in ("q", "quit", "exit"):
                self.should_stop = True
                return (str(cands[0].name),)
            if low == "auto":
                self.auto_takeover = True
                return (str(cands[0].name),)
            if low in ("s", "stat", "status", "hud"):
                self.output_fn(format_battle_hud(self.sim, bridge))
                continue
            if low.startswith(("m ", "mods ")):
                self.output_fn(format_entity_modifiers(self.sim, bridge, s.split(None, 1)[1]))
                continue
            if s.isdigit():
                idx = int(s)
                if 0 <= idx < len(cands):
                    return (str(cands[idx].name),)
            resolved = resolve_target(s, ctx, for_ally=for_ally)
            if resolved and any(c.name == resolved for c in cands):
                return (resolved,)
            self.output_fn(f"  [无效目标] 请输入 0..{len(cands)-1} 或单位名: {opts}")

    def _record(
        self,
        *,
        window: str,
        actor: str,
        action: str,
        targets: Optional[Tuple[str, ...]],
    ) -> None:
        self.recorded_decisions.append(
            {
                "av": round(float(getattr(self.sim, "current_av", 0.0) or 0.0), 4),
                "cycle": int(getattr(self.sim, "current_cycle", 0) or 0),
                "window": window,
                "actor": actor,
                "action": action,
                "targets": tuple(targets) if targets else (),
            }
        )

    def decide_turn_action(
        self,
        actor: Any,
        *,
        is_natural_turn: bool = True,
    ) -> Optional[Tuple[Optional[ActionKind], Optional[Tuple[str, ...]]]]:
        if actor is None or getattr(actor, "is_enemy", False) or getattr(actor, "is_countdown", False):
            return None
        if self.auto_takeover or self.should_stop:
            return super().decide_turn_action(actor, is_natural_turn=is_natural_turn)

        bridge = self._ensure_bridge()
        tag = "自然回合" if is_natural_turn else "追加回合"
        self.output_fn(format_battle_hud(self.sim, bridge, heading=f"[{actor.name}] {tag}"))

        kit = getattr(actor, "kit", None)
        sp_cost = 1
        if kit is not None:
            try:
                sp_cost = int(kit.definition(ActionKind.SKILL).cost.sp)
            except Exception:
                sp_cost = 1
        can_e = bool(sp_cost <= 0 or self.sim.can_consume_sp(actor.name, sp_cost))

        while True:
            sp_hint = f"(消耗{sp_cost}点)" if can_e else "(SP不足)"
            raw = self._safe_input(
                f"  [{actor.name}] 指令: [e 目标]战技{sp_hint} / [a 目标]普攻 / 回车默认 / [s]状态 / [m 单位]Buff / [auto]托管 / [q]退出: "
            )
            if raw is None or self.auto_takeover:
                dec = super().decide_turn_action(actor, is_natural_turn=is_natural_turn)
                if dec is not None and dec[0] is not None:
                    self._record(window="turn_action", actor=actor.name, action=dec[0].name, targets=dec[1])
                return dec

            s = raw.strip()
            low = s.lower()
            if not s:
                dec = super().decide_turn_action(actor, is_natural_turn=is_natural_turn)
                if dec is not None and dec[0] is not None:
                    self._record(window="turn_action", actor=actor.name, action=dec[0].name, targets=dec[1])
                return dec
            if low in ("q", "quit", "exit"):
                self.should_stop = True
                dec = super().decide_turn_action(actor, is_natural_turn=is_natural_turn)
                return dec
            if low == "auto":
                self.auto_takeover = True
                dec = super().decide_turn_action(actor, is_natural_turn=is_natural_turn)
                if dec is not None and dec[0] is not None:
                    self._record(window="turn_action", actor=actor.name, action=dec[0].name, targets=dec[1])
                return dec
            if low in ("s", "stat", "status", "hud"):
                self.output_fn(format_battle_hud(self.sim, bridge))
                continue
            if low.startswith(("m ", "mods ")):
                self.output_fn(format_entity_modifiers(self.sim, bridge, s.split(None, 1)[1]))
                continue

            parts = s.split(None, 1)
            cmd = parts[0].lower()
            inline_tgt = parts[1] if len(parts) > 1 else None
            if cmd in ("e", "skill", "战技"):
                if not can_e:
                    self.output_fn(f"  [提示] SP 不足（需要 {sp_cost}），无法施放战技，请选择 a 或其他指令。")
                    continue
                kind = ActionKind.SKILL
            elif cmd in ("a", "basic", "普攻"):
                kind = ActionKind.BASIC
            else:
                self.output_fn(f"  [未知指令] {s!r}，请输入 e / a / 回车 / s / m <单位> / auto / q。")
                continue

            self.global_step += 1
            t_cnt = self._turn_counts.get(actor.name, 0) + 1
            self._turn_counts[actor.name] = t_cnt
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
            tgts = self._resolve_interactive_target(actor, kind, ctx, inline_tgt)
            self._record(window="turn_action", actor=actor.name, action=kind.name, targets=tgts)
            return kind, tgts

    def decide_insert_action(
        self,
        actor_name: str,
    ) -> Optional[Tuple[Optional[ActionKind], Optional[Tuple[str, ...]]]]:
        if self.auto_takeover or self.should_stop or self.sim is None:
            return super().decide_insert_action(actor_name)

        ent = self.sim.get_entity(actor_name)
        if ent is None or getattr(ent, "is_battle_event", False):
            return None

        is_ctrl_sv = bool(
            getattr(ent, "is_memosprite", False) and getattr(getattr(ent, "kit", None), "is_player_controlled", False)
        )
        in_hold = bool(getattr(getattr(self.sim, "scheduler", None), "continuous_action_hold", False))
        if not is_ctrl_sv and not in_hold:
            return None

        bridge = self._ensure_bridge()
        self.output_fn(format_battle_hud(self.sim, bridge, heading=f"[{ent.name}] 插入/连动决策"))
        while True:
            prompt = (
                f"  [{ent.name}] 连动继续？[e 目标]继续战技 / 回车或[n]结束连段 / [auto]托管 / [q]退出: "
                if in_hold and not is_ctrl_sv
                else f"  [{ent.name}] 忆灵动作: [e 目标]Skill02 / [a 目标]Skill01 / 回车默认 / [auto]托管 / [q]退出: "
            )
            raw = self._safe_input(prompt)
            if raw is None or self.auto_takeover:
                return super().decide_insert_action(actor_name)
            s = raw.strip()
            low = s.lower()
            if low in ("q", "quit", "exit"):
                self.should_stop = True
                return super().decide_insert_action(actor_name)
            if low == "auto":
                self.auto_takeover = True
                return super().decide_insert_action(actor_name)
            if low in ("s", "stat", "status", "hud"):
                self.output_fn(format_battle_hud(self.sim, bridge))
                continue
            if low.startswith(("m ", "mods ")):
                self.output_fn(format_entity_modifiers(self.sim, bridge, s.split(None, 1)[1]))
                continue
            if in_hold and not is_ctrl_sv and (not s or low in ("n", "no", "stop", "skip")):
                self._record(window="insert_action", actor=ent.name, action="STOP_HOLD", targets=None)
                return None
            if not s:
                return super().decide_insert_action(actor_name)

            parts = s.split(None, 1)
            cmd = parts[0].lower()
            inline_tgt = parts[1] if len(parts) > 1 else None
            if cmd in ("e", "skill", "战技"):
                kind = ActionKind.SKILL
            elif cmd in ("a", "basic", "普攻"):
                kind = ActionKind.BASIC
            else:
                self.output_fn(f"  [未知指令] {s!r}")
                continue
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
            tgts = self._resolve_interactive_target(ent, kind, ctx, inline_tgt)
            self._record(window="insert_action", actor=ent.name, action=kind.name, targets=tgts)
            return kind, tgts

    def decide_ultimates(
        self,
        ready_entities: Sequence[Any],
    ) -> Optional[Sequence[Tuple[str, Optional[Tuple[str, ...]]]]]:
        if self.auto_takeover:
            return super().decide_ultimates(ready_entities)
        if not ready_entities or self.should_stop or not getattr(self.sim, "auto_ult", True):
            return []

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
            tuple((e.name, round(float(getattr(e, "energy", 0.0) or 0.0), 1)) for e in ready_entities),
        )
        if fp in self._declined_ult_fingerprints:
            return []

        bridge = self._ensure_bridge()
        w_label = _WINDOW_LABELS.get(window_val, window_val)
        notes: List[str] = []
        if trigger_actor and trigger_actor != turn_actor:
            notes.append(f"刚结算={trigger_actor}")
        if turn_actor:
            notes.append(f"当前回合={turn_actor}")
        elif trigger_actor:
            notes.append(f"触发={trigger_actor}")
        actor_note = f" ({' | '.join(notes)})" if notes else ""
        self.output_fn(f"\n[大招窗口: {w_label}{actor_note} | AV={float(self.sim.current_av):.2f}]")
        ready_opts = "  ".join(
            f"[{i}] {e.name} ({float(e.energy):.0f}/{float(e.max_energy):.0f})"
            for i, e in enumerate(ready_entities)
        )
        self.output_fn(f"  可释放终结技: {ready_opts}")

        while True:
            raw = self._safe_input(
                "  选择释放编号(如 0 / 0 1 / 0,1 按序连大) / 回车或[n]憋大跳过 / [s]状态 / [m 单位]Buff / [auto]托管 / [q]退出: "
            )
            if raw is None or self.auto_takeover:
                return super().decide_ultimates(ready_entities)
            s = raw.strip()
            low = s.lower()
            if not s or low in ("n", "no", "skip", "pass", "憋"):
                self._declined_ult_fingerprints.add(fp)
                return []
            if low in ("q", "quit", "exit"):
                self.should_stop = True
                return []
            if low == "auto":
                self.auto_takeover = True
                return super().decide_ultimates(ready_entities)
            if low in ("s", "stat", "status", "hud"):
                self.output_fn(format_battle_hud(self.sim, bridge))
                continue
            if low.startswith(("m ", "mods ")):
                self.output_fn(format_entity_modifiers(self.sim, bridge, s.split(None, 1)[1]))
                continue

            # 支持逗号分隔多个大招按序施放（如 "1,0" 或 "0 boss, 1"），也支持单个 "0 1"（第0号大招打1号目标）
            chosen: List[Tuple[str, Optional[Tuple[str, ...]]]] = []
            seen_names: Set[str] = set()
            valid = True
            chunks = [c.strip() for c in s.split(",") if c.strip()]
            for ch in chunks:
                toks = ch.split(None, 1)
                idx_tok = toks[0]
                inline_tgt = toks[1] if len(toks) > 1 else None
                target_ent: Any = None
                if idx_tok.isdigit():
                    idx = int(idx_tok)
                    if 0 <= idx < len(ready_entities):
                        target_ent = ready_entities[idx]
                else:
                    nq = _norm_key(idx_tok)
                    for e in ready_entities:
                        if e.name == idx_tok or _norm_key(e.name) == nq:
                            target_ent = e
                            break
                if target_ent is None:
                    self.output_fn(f"  [无效选择] {ch!r} 不在可释放列表中: {ready_opts}")
                    valid = False
                    break
                if target_ent.name in seen_names:
                    continue
                seen_names.add(target_ent.name)
                ctx = DecisionContext(
                    sim=self.sim,
                    bridge=bridge,
                    actor=target_ent,
                    turn_count=self._turn_counts.get(target_ent.name, 0),
                    global_step=self.global_step,
                    is_natural_turn=False,
                    window=window_val,
                    turn_actor_name=turn_actor,
                    trigger_actor_name=trigger_actor,
                )
                tgt = self._resolve_interactive_target(target_ent, ActionKind.ULTIMATE, ctx, inline_tgt)
                chosen.append((target_ent.name, tgt))

            if not valid:
                continue
            for uname, utgt in chosen:
                self._record(window=window_val, actor=uname, action="ULTIMATE", targets=utgt)
            return chosen


def run_interactive_battle(
    config: FreeRunConfig,
    *,
    roster: Optional[Any] = None,
    db: Optional[CharacterDB] = None,
    loader: Optional[GameDataLoader] = None,
    stage_factory: Optional[StageFactory] = None,
    input_fn: Callable[[str], str] = input,
    output_fn: Callable[[str], None] = print,
) -> Tuple[BattleResult, List[Dict[str, Any]]]:
    """以逐步交互方式运行一场无日志自由战斗，返回 ``(BattleResult, recorded_decisions)``。"""
    ctrl = InteractiveController(
        _normalize_policy(config),
        input_fn=input_fn,
        output_fn=output_fn,
    )
    res = run_battle(
        config,
        roster=roster,
        db=db,
        loader=loader,
        stage_factory=stage_factory,
        controller=ctrl,
    )
    return res, ctrl.recorded_decisions
