# coding: utf-8
"""Rust ↔ Python 逐回合行动表探针（定位 actor / AV 分歧）。

比 `rust_parity_matrix.py` 更细一层：跑同一个 golden case，逐回合并排打印
两边 actor、当前 AV、以及**每个实体的 distance_remaining**，用于回答
“为什么这一回合轮到的人不一样”。

用法：
    python scripts/rust_distance_probe.py --case 20261027_012050
    python scripts/rust_distance_probe.py --case 20261027_012050 --turns 10 --top 12
"""

from __future__ import annotations

import argparse
import pathlib
import sys
from typing import Any, Dict, List

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent.parent))

from scripts.rust_parity_matrix import build_v2_case_pair  # noqa: E402
from simulator.vm.reconcile.golden_cases import GOLDEN_CASES  # noqa: E402


def pick_case(needle: str) -> Any:
    for case in GOLDEN_CASES:
        if needle in case.key or needle in case.log_file:
            return case
    keys = "\n  ".join(c.key for c in GOLDEN_CASES)
    raise SystemExit(f"找不到 case: {needle}\n可选:\n  {keys}")


def distances(sim: Any, is_rust: bool) -> Dict[str, float]:
    out: Dict[str, float] = {}
    if is_rust:
        for name in sim.entity_names():
            st = sim.entity_state(name)
            if st is not None:
                out[name] = float(st[3])
        return out
    for ent in sim.entities:
        out[ent.name] = float(getattr(ent, "distance_remaining", float("nan")))
    return out


def py_queues(sim: Any) -> Dict[str, str]:
    """尽力导出 Python 调度器各队列的“谁在等”，字段缺失时退化为空。"""
    out: Dict[str, str] = {}
    sched = getattr(sim, "scheduler", None)
    if sched is None:
        return out
    for attr in (
        "_immediate_queue",
        "_followup_queue",
        "_reserved_queue",
        "_voyage_queue",
        "_staging_intents",
    ):
        queue = getattr(sched, attr, None)
        if queue is None:
            continue
        try:
            names = [
                f"{getattr(it, 'actor_id', '?')}:{getattr(it, 'category', '?')}"
                for it in queue
            ]
        except TypeError:
            names = []
        out[attr] = "[" + ", ".join(names) + "]"
    intent = getattr(sched, "active_intent", None)
    if intent is not None:
        out["active_intent"] = (
            f"{getattr(intent, 'actor_id', '?')}:{getattr(intent, 'category', '?')}"
        )
    if getattr(sched, "continuous_action_hold", False):
        out["continuous_action_hold"] = "True"
    rt = getattr(sim, "vm_runtime", None)
    if rt is not None:
        for attr in (
            "elation_points",
            "in_elation_time",
            "elation_time_units",
            "elation_time_custom_tag",
            "_pending_use_skill_one_more",
            "_current_skill_name",
        ):
            val = getattr(rt, attr, None)
            if val in (None, "", False, [], {}, 0.0):
                continue
            try:
                rendered = str(val)
            except Exception:
                rendered = "<unrepr>"
            out[f"rt.{attr}"] = rendered[:160]
    for attr in ("_elation_points", "current_av"):
        val = getattr(sim, attr, None)
        if val is not None:
            out[f"sim.{attr}"] = str(val)
    cur = getattr(sim, "_current_turn_entity", None)
    if cur is not None:
        out["sim._current_turn_entity"] = getattr(cur, "name", str(cur))
    for attr in ("_turn_primary_action_done", "_turn_owner_sp_consumed"):
        val = getattr(sim, attr, None)
        if val:
            out[f"sim.{attr}"] = str(val)
    pending_reset = getattr(sim, "_pending_turn_reset_distance", None)
    if pending_reset is not None:
        out["sim._pending_turn_reset_distance"] = str(pending_reset)
    flags = []
    for ent in getattr(sim, "entities", []):
        for flag in (
            "_vm_skip_current_turn",
            "_vm_skip_reset_dist_on_turn_end",
            "_vm_turn_set_delay_dist",
            "_vm_immediate_jump",
        ):
            val = getattr(ent, flag, None)
            if val:
                flags.append(f"{ent.name}.{flag}={val}")
    if flags:
        out["entity_flags"] = "; ".join(flags)
    return out


def main() -> int:
    parser = argparse.ArgumentParser(description="Rust vs Python per-turn distance probe")
    parser.add_argument("--case", required=True, help="case key 或 log 文件名片段")
    parser.add_argument("--turns", type=int, default=9, help="跑到第几回合（含）")
    parser.add_argument("--top", type=int, default=10, help="每回合最多打印多少实体")
    parser.add_argument("--only-diff", action="store_true", help="只打印 distance 不一致的实体")
    parser.add_argument("--queues", action="store_true", help="每回合附一行调度队列摘要")
    args = parser.parse_args()

    case = pick_case(args.case)
    print(f"case: {case.key}  log: {case.log_file}")
    py_sim, rs_sim, _, _ = build_v2_case_pair(
        case.log_file,
        crit_mode="always",
        sync_modifiers=True,
    )
    py_sim.auto_ult = False
    rs_sim.set_auto_ult(False)

    from simulator.effects import DamageAppliedEvent
    from simulator.events import ActionExecuteEvent

    py_actions: List[Any] = []
    rt = py_sim.vm_runtime

    def _on_action(ev: Any) -> None:
        py_actions.append(
            (
                ev.actor_name,
                ev.action_type,
                getattr(ev.action_kind, "name", str(ev.action_kind)),
                int(getattr(ev, "skill_config_id", 0)),
                tuple(getattr(ev, "target_ids", ()) or ()),
                str(getattr(rt, "_current_skill_name", "") or ""),
                float(getattr(rt, "elation_points", 0.0) or 0.0),
                bool(getattr(rt, "in_elation_time", False)),
            )
        )

    py_sim.event_bus.subscribe(ActionExecuteEvent, _on_action)

    py_dmgs: List[Any] = []
    py_sim.event_bus.subscribe(
        DamageAppliedEvent,
        lambda ev: py_dmgs.append(
            (
                getattr(getattr(ev, "source", None), "name", "?"),
                getattr(getattr(ev, "target", None), "name", "?"),
                float(ev.damage),
            )
        ),
    )

    rows: List[str] = []
    prev_py_q: Dict[str, str] = {}
    prev_rs_q: List[Any] = []
    prev_py_d: Dict[str, float] = {}
    prev_rs_d: Dict[str, float] = {}
    for turn in range(1, args.turns + 1):
        # 记录“动之前”的快照：分歧时真正要看的是上一回合结束时两边的待办队列。
        prev_py_q = py_queues(py_sim)
        prev_rs_q = rs_sim.debug_pending() if hasattr(rs_sim, "debug_pending") else []
        prev_py_d = distances(py_sim, is_rust=False)
        prev_rs_d = distances(rs_sim, is_rust=True)

        py_before = len(py_dmgs)
        py_act_before = len(py_actions)
        py_ent = py_sim.step()
        py_new = py_dmgs[py_before:]
        rs_actor = rs_sim.step()
        py_actor = getattr(py_ent, "name", None)
        py_av = float(py_sim.current_av)
        rs_av = float(rs_sim.current_av)
        flag = "" if py_actor == rs_actor and abs(py_av - rs_av) < 1e-4 else "  <<< DIVERGE"
        rows.append(
            f"T{turn:02d} py={py_actor}@{py_av:.4f}  rs={rs_actor}@{rs_av:.4f}{flag}"
        )
        if args.queues:
            q = py_queues(py_sim)
            brief = ", ".join(
                f"{k.replace('_queue', '')}={v}"
                for k, v in q.items()
                if v not in ("[]", "{}", "None")
            )
            rs_meta = (
                dict(rs_sim.debug_pending()) if hasattr(rs_sim, "debug_pending") else {}
            )
            rows.append(f"     pyQ: {brief or '-'}")
            py_acts = py_actions[py_act_before:]
            rs_ev = None
            if hasattr(rs_sim, "recent_turn_events"):
                evs = rs_sim.recent_turn_events(1)
                rs_ev = evs[-1] if evs else None
            rows.append(
                "     act: py={} | rs={}".format(
                    " ".join(
                        f"{a[0]}/{a[1]}/kind={a[2]}/skid={a[3]}/skill={a[5]}"
                        f"/elp={a[6]:.1f}/elT={a[7]}"
                        for a in py_acts
                    )
                    or "-",
                    (
                        f"{rs_ev[1]}/{rs_ev[3]}/abil={rs_ev[4]}/"
                        f"av={rs_ev[2]:.4f}/dmg={rs_ev[5]:.1f}"
                        if rs_ev
                        else "-"
                    ),
                )
            )
        if flag:
            rows.append("    --- 上一步结束时的 distance ---")
            names = sorted(set(prev_py_d) | set(prev_rs_d), key=lambda n: prev_py_d.get(n, 1e18))
            for name in names[: args.top]:
                a, b = prev_py_d.get(name), prev_rs_d.get(name)
                if a is None or b is None:
                    rows.append(f"      {name:<20} py={a} rs={b}  (仅一侧存在)")
                    continue
                if args.only_diff and abs(a - b) < 1e-4:
                    continue
                mark = "" if abs(a - b) < 1e-4 else "  <-- diff"
                rows.append(f"      {name:<20} py={a:12.4f}  rs={b:12.4f}{mark}")
            rows.append("    --- 上一步结束时的排队状态 ---")
            for key, val in sorted(prev_py_q.items()):
                rows.append(f"      py.{key} = {val}")
            for key, val in prev_rs_q:
                rows.append(f"      rs.{key} = {val}")
            rows.append(f"    --- 本回合 py 伤害事件 ({len(py_new)}) ---")
            for src, tgt, dmg in py_new[:12]:
                rows.append(f"      py {src} -> {tgt}: {dmg:.4f}")
            break

    print("\n".join(rows))
    return 0


if __name__ == "__main__":
    sys.exit(main())
