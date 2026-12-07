# coding: utf-8
"""Milestone 1D-2：阿哈（BattleEvent 70001）原生 Skill41 执行驱动。

Layer 4 只负责「何时轮到阿哈行动」与「每一跳的弹射真值顺序」；伤害、护盾吸收、
受击回能、纠缠/亡语等全部由官方 BattleEventAbility_Elation_00_Skill41_Phase1 ->
Phase2（LoopExecuteTaskListWithInterval + RandomConfig + Bounce_SelectTarget
+ DamageByAttackProperty + ModifySPNew）在 VM 内原生结算，不再手写 HP / 回能数学。
"""

from __future__ import annotations

from typing import Any, Callable, List, Optional, Tuple

from simulator.events import TurnBeginEvent
from simulator.lifecycle import AbilityFrameSpec, emit_sim_event
from simulator.vm.reconcile.models import AhaTurnRecord, LogMetadata
from simulator.vm.target_alias import ExecutionContext


class AhaTurnDriver:
    """V2 回放期阿哈回合的原生 Skill41 驱动（仅弹射顺序与行动时点来自日志真值）。"""

    BE_EVENT_ID: int = 70001
    ABILITY: str = "BattleEventAbility_Elation_00_Skill41_Phase1"
    ACTOR_NAME: str = "阿哈"

    def __init__(self, sim: Any, meta: LogMetadata) -> None:
        self.sim = sim
        self.meta = meta
        self._triggered: set[int] = set()
        self._checked: set[int] = set()
        self._in_dispatch: bool = False
        self._be_name: Optional[str] = None
        self._installed: bool = False
        self._active: bool = False
        self._queue: List[Tuple[str, str, bool]] = []
        self._cursor: int = 0
        self._prev_rc: Optional[Callable[..., Any]] = None
        self._prev_ally: Optional[Callable[..., Any]] = None
        self._prev_enemy: Optional[Callable[..., Any]] = None
        self._published_avs: set[float] = set()

    # ------------------------------------------------------------------ 时钟跳点
    def peek_next_av(self, now0: float, landing_av: float) -> Optional[float]:
        """返回 (now0, landing_av) 区间内最早的未触发阿哈行动 AV。"""
        best: Optional[float] = None
        for idx, rec in enumerate(self.meta.aha_turns):
            if idx in self._triggered or idx in self._checked:
                continue
            cand_f = float(rec.av)
            if now0 + 1e-6 < cand_f < landing_av - 1e-6:
                if best is None or cand_f < best:
                    best = cand_f
        return best

    def on_av_reached(self, av: float, director: Any) -> None:
        """时钟推进到检查点后按序兑现到期的阿哈行动。"""
        for idx, rec in enumerate(self.meta.aha_turns):
            if abs(float(rec.av) - av) <= 1e-5:
                self._checked.add(idx)
        if self._in_dispatch:
            return
        self._in_dispatch = True
        try:
            for idx, rec in enumerate(self.meta.aha_turns):
                if idx in self._triggered:
                    continue
                if av >= float(rec.av) - 1e-6:
                    self._triggered.add(idx)
                    self._run_turn(rec, director)
        finally:
            self._in_dispatch = False

    # ------------------------------------------------------------------ 原生执行
    def _run_turn(self, rec: AhaTurnRecord, director: Any = None) -> None:
        sim = self.sim
        rt = getattr(sim, "vm_runtime", None)
        if rt is None:
            return
        be_name = self._ensure_battle_event()
        if be_name is None or sim.get_entity(be_name) is None:
            return
        self._install_providers()
        av_key = round(float(sim.current_av), 2)
        self._queue = list(self.meta.v2_aha_bounces.get(round(float(rec.av), 2), ()))
        self._cursor = 0
        if hasattr(sim, "_action_seq"):
            sim._action_seq += 1
        self._begin_turn(av_key)
        prev_in_elation = bool(getattr(rt, "in_elation_time", False))
        prev_override = float(getattr(rt, "elation_time_override_points", 0.0) or 0.0)
        cycle_points = self._cycle_fixed_points(director, float(sim.current_av))
        if cycle_points > 0.0:
            rt.in_elation_time = True
            rt.elation_time_override_points = cycle_points
        try:
            self._active = True
            rt.lifecycle.run_ability_frame(
                AbilityFrameSpec(
                    caster_id=be_name,
                    ability_name=self.ABILITY,
                    target_ids=(be_name,),
                    skill_target_ids=(be_name,),
                    skill_type="Elation",
                    attack_type="ElationDamage",
                    skill_name="Skill41",
                    emit_before_skill=True,
                    emit_listen_before_skill=True,
                    emit_after_skill=True,
                    emit_action_end_hooks=True,
                    emit_settle_callback=True,
                    frame_end_callback=self._dispatch_turn_phase_end,
                )
            )
        finally:
            self._active = False
            rt.in_elation_time = prev_in_elation
            rt.elation_time_override_points = prev_override
            self._end_turn()

    @staticmethod
    def _cycle_fixed_points(director: Any, av: float) -> float:
        """周期阿哈额外回合固定计入的笑点（来自关卡导演记录的官方 BattleEvent 参数）。"""
        for rec in getattr(director, "aha_extra_turns", ()) or ():
            try:
                if abs(float(rec.get("av", -1.0)) - av) <= 0.05:
                    return float(rec.get("fixed_laugh_points", 0.0) or 0.0)
            except (TypeError, ValueError):
                continue
        return 0.0

    def _begin_turn(self, av_key: float) -> None:
        sim = self.sim
        if av_key in self._published_avs:
            return
        self._published_avs.add(av_key)
        sim._turn_seq = getattr(sim, "_turn_seq", 0) + 1
        emit_sim_event(
            sim,
            TurnBeginEvent(
                av=av_key,
                cycle=int(sim.current_cycle),
                actor_id=self.ACTOR_NAME,
                actor_name=self.ACTOR_NAME,
                speed=0.0,
                turn_id=sim._turn_seq,
            ),
        )

    def _dispatch_turn_phase_end(self) -> None:
        """帧内（技能后置钩子之前）结算回合阶段一结束被动，保证掉血计入技能窗口。"""
        rt = getattr(self.sim, "vm_runtime", None)
        if rt is None:
            return
        rt.modifier_engine.dispatch_event("OnListenBeforeTurnPhase1End", param_entity_id="__LEVEL__")

    def _end_turn(self) -> None:
        rt = getattr(self.sim, "vm_runtime", None)
        if rt is None:
            return
        me = rt.modifier_engine
        rt.end_being_attacked(self.ACTOR_NAME)
        me.dispatch_event("OnListenTurnEnd", param_entity_id=self.ACTOR_NAME)
        cur_ent = getattr(self.sim, "_current_turn_entity", None)
        if cur_ent is not None:
            me.dispatch_event("OnListenTurnBegin", param_entity_id=cur_ent.name)

    def _ensure_battle_event(self) -> Optional[str]:
        sim = self.sim
        rt = getattr(sim, "vm_runtime", None)
        if rt is None:
            return None
        if self._be_name and sim.get_entity(self._be_name) is not None:
            return self._be_name
        for ent in getattr(sim, "entities", ()):
            if getattr(ent, "is_battle_event", False) and int(getattr(ent, "avatar_id", 0) or 0) == self.BE_EVENT_ID:
                self._be_name = str(ent.name)
                return self._be_name
        ctx = ExecutionContext(runtime=rt, caster_id="__LEVEL__", ability_name="__aha_driver__")
        rt.executor.execute_tasks(
            [
                {
                    "$type": "RPG.GameCore.CreateBattleEvent",
                    "EventID": {"IsDynamic": False, "FixedValue": {"Value": self.BE_EVENT_ID}},
                }
            ],
            ctx,
        )
        for ent in getattr(sim, "entities", ()):
            if getattr(ent, "is_battle_event", False) and int(getattr(ent, "avatar_id", 0) or 0) == self.BE_EVENT_ID:
                self._be_name = str(ent.name)
                return self._be_name
        return None

    # ------------------------------------------------------------------ 弹射真值
    def _install_providers(self) -> None:
        if self._installed:
            return
        sim = self.sim
        self._prev_rc = getattr(sim, "random_config_provider", None)
        self._prev_ally = getattr(sim, "ally_retarget_provider", None)
        self._prev_enemy = getattr(sim, "enemy_retarget_provider", None)

        def _next_kind() -> Optional[str]:
            if self._cursor < len(self._queue):
                return self._queue[self._cursor][0]
            return None

        def _rc_provider(caster_id: str, ability_name: str, tlist: List[Any], weights: List[float]) -> Optional[int]:
            if self._active:
                kind = _next_kind()
                if kind is not None:
                    branch = 0 if kind == "light" else 1
                    if branch < len(tlist):
                        return branch
            if callable(self._prev_rc):
                return self._prev_rc(caster_id, ability_name, tlist, weights)
            return None

        def _ally_provider(caster: Any, candidates: List[Any]) -> Any:
            if self._active and _next_kind() == "light":
                want = self._queue[self._cursor][1]
                is_servant = bool(self._queue[self._cursor][2])
                if is_servant:
                    for cand in candidates:
                        if not getattr(cand, "is_memosprite", False):
                            continue
                        aliases = {
                            str(getattr(cand, "master_name", "") or ""),
                            str(getattr(cand, "owner_name", "") or ""),
                            str(getattr(cand, "summoner_name", "") or ""),
                        }
                        if want in aliases:
                            self._cursor += 1
                            return cand
                    for cand in candidates:
                        if getattr(cand, "name", "") == want:
                            self._cursor += 1
                            return cand
                else:
                    for cand in candidates:
                        if getattr(cand, "name", "") == want and not getattr(cand, "is_memosprite", False):
                            self._cursor += 1
                            return cand
            if callable(self._prev_ally):
                return self._prev_ally(caster, candidates)
            return None

        def _enemy_provider(caster: Any, candidates: List[Any]) -> Any:
            if self._active and _next_kind() == "dark":
                want = self._queue[self._cursor][1]
                for cand in candidates:
                    if getattr(cand, "name", "") == want:
                        self._cursor += 1
                        return cand
            if callable(self._prev_enemy):
                return self._prev_enemy(caster, candidates)
            return None

        sim.random_config_provider = _rc_provider
        sim.ally_retarget_provider = _ally_provider
        sim.enemy_retarget_provider = _enemy_provider
        self._installed = True
