# coding: utf-8
"""Rust vs Python V2 golden-case parity matrix and single-case turn debugger.

Usage:
  python scripts/rust_parity_matrix.py
  python scripts/rust_parity_matrix.py --filter 30126122 --verbose
  python scripts/rust_parity_matrix.py --filter battle_20261130_060208.jsonl --max-turns 30 --verbose
"""

from __future__ import annotations

import argparse
import sys
import time
import traceback
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

ROOT = Path(__file__).resolve().parent.parent
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from simulator.events import DamageAppliedEvent, HPLostEvent, HealAppliedEvent
from simulator.vm.executor import IGNORED_MECHANICAL_TASK_STUBS, IGNORED_OBFUSCATED_TASK_STUBS
from simulator.vm.loader import PRUNABLE_PRESENTATION_TYPES
from simulator.vm.reconcile.golden_cases import GOLDEN_CASES, GoldenCase
from simulator.vm.rust_bridge import build_v2_case_pair, verify_live_stat_parity
from simulator.vm.stage_prunable_types import is_safe_prunable_type


def _semantic_unhandled_tasks(rs_sim: Any) -> Dict[str, int]:
    if not hasattr(rs_sim, "unhandled_task_counts"):
        return {}
    raw = rs_sim.unhandled_task_counts()
    out: Dict[str, int] = {}
    for t, cnt in raw.items():
        if (
            not t
            or t in PRUNABLE_PRESENTATION_TYPES
            or t.endswith("ClientOnly")
            or t in IGNORED_MECHANICAL_TASK_STUBS
            or t in IGNORED_OBFUSCATED_TASK_STUBS
            or is_safe_prunable_type(t)
        ):
            continue
        out[t] = int(cnt)
    return dict(sorted(out.items(), key=lambda kv: (-kv[1], kv[0])))


def _py_has_living(py_sim: Any, is_enemy: bool) -> bool:
    return any(
        e.is_enemy == is_enemy
        and not getattr(e, "is_countdown", False)
        and not getattr(e, "_is_stage_controller", False)
        and (e.current_hp > 0 or getattr(e, "is_infinite_hp", False))
        for e in py_sim.entities
    )


def run_case_parity(
    case: GoldenCase,
    max_turns: int = 120,
    verbose: bool = False,
) -> Dict[str, Any]:
    t0 = time.perf_counter()
    try:
        py_sim, rs_sim, _, _ = build_v2_case_pair(
            case.log_file,
            crit_mode="always",
            sync_modifiers=True,
        )
    except Exception as exc:
        return {
            "case": case.key,
            "log_file": case.log_file,
            "status": "BUILD_ERR",
            "turns": 0,
            "detail": f"{type(exc).__name__}: {exc}",
            "elapsed": time.perf_counter() - t0,
            "traceback": traceback.format_exc() if verbose else "",
        }

    py_sim.auto_ult = False
    rs_sim.set_auto_ult(False)

    py_dmgs: List[Tuple[str, str, float]] = []
    py_hp_evs: List[str] = []
    py_sim.event_bus.subscribe(
        DamageAppliedEvent,
        lambda ev: py_dmgs.append((
            getattr(getattr(ev, "source", None), "name", str(getattr(ev, "source", ""))),
            getattr(getattr(ev, "target", None), "name", str(getattr(ev, "target", ""))),
            float(ev.damage),
        )),
    )
    if verbose:
        py_sim.event_bus.subscribe(
            HealAppliedEvent,
            lambda ev: py_hp_evs.append(
                f"HEAL {ev.source_name} -> {ev.target_name}: {float(ev.amount):.4f}"
            ),
        )
        py_sim.event_bus.subscribe(
            HPLostEvent,
            lambda ev: py_hp_evs.append(
                f"LOST {ev.entity_name}({ev.cause}): {float(ev.amount):.4f}"
            ),
        )

    turns_ok = 0
    for turn in range(1, max_turns + 1):
        if not _py_has_living(py_sim, True) or not _py_has_living(py_sim, False):
            return {
                "case": case.key,
                "log_file": case.log_file,
                "status": "PASS",
                "turns": turns_ok,
                "detail": f"full battle ({turns_ok} turns, AV={py_sim.current_av:.2f})",
                "elapsed": time.perf_counter() - t0,
            }

        py_before = len(py_dmgs)
        py_hp_evs.clear()
        rs_before = len(rs_sim.damage_log_records())
        try:
            py_ent = py_sim.step()
        except Exception as exc:
            return {
                "case": case.key,
                "log_file": case.log_file,
                "status": "PY_ERR",
                "turns": turns_ok,
                "detail": f"T{turn} {type(exc).__name__}: {exc}",
                "elapsed": time.perf_counter() - t0,
                "traceback": traceback.format_exc() if verbose else "",
            }
        try:
            rs_actor = rs_sim.step()
        except Exception as exc:
            return {
                "case": case.key,
                "log_file": case.log_file,
                "status": "RS_ERR",
                "turns": turns_ok,
                "detail": f"T{turn} {type(exc).__name__}: {exc}",
                "elapsed": time.perf_counter() - t0,
                "traceback": traceback.format_exc() if verbose else "",
            }

        if py_ent is None and rs_actor is None:
            return {
                "case": case.key,
                "log_file": case.log_file,
                "status": "PASS",
                "turns": turns_ok,
                "detail": f"full battle ({turns_ok} turns, AV={py_sim.current_av:.2f})",
                "elapsed": time.perf_counter() - t0,
            }

        py_actor = py_ent.name if hasattr(py_ent, "name") else str(py_ent)
        py_turn_recs = py_dmgs[py_before:]
        rs_turn_recs = rs_sim.damage_log_records()[rs_before:]
        py_turn = [r[2] for r in py_turn_recs]
        rs_turn = [rec[5] for rec in rs_turn_recs]
        py_sum = sum(py_turn)
        rs_sum = sum(rs_turn)

        if verbose:
            hp_notes = []
            for e in py_sim.entities:
                rs_st = rs_sim.entity_state(e.name)
                if rs_st is not None and abs(e.current_hp - rs_st[0]) > 1e-3:
                    hp_notes.append(f"{e.name}:py={e.current_hp:.2f}/rs={rs_st[0]:.2f}")
            hp_sfx = f" [HP_DIFF: {', '.join(hp_notes)}]" if hp_notes else ""
            print(
                f"  T{turn:02d} py={py_actor}({py_sim.current_av:.4f},SP={py_sim.sp.current_sp},hits={len(py_turn)},dmg={py_sum:.2f}) "
                f"rs={rs_actor}({rs_sim.current_av:.4f},SP={rs_sim.current_sp},hits={len(rs_turn)},dmg={rs_sum:.2f}){hp_sfx}"
            )
            if py_hp_evs:
                print(f"    HP_EVS: {'; '.join(py_hp_evs)}")

        mismatch: Optional[str] = None
        if rs_actor != py_actor:
            mismatch = f"T{turn} actor py={py_actor} vs rs={rs_actor} (py_av={py_sim.current_av:.4f}, rs_av={rs_sim.current_av:.4f})"
        elif abs(rs_sim.current_av - py_sim.current_av) >= 1e-4:
            mismatch = f"T{turn} ({py_actor}) AV py={py_sim.current_av:.6f} vs rs={rs_sim.current_av:.6f}"
        elif rs_sim.current_sp != py_sim.sp.current_sp:
            mismatch = f"T{turn} ({py_actor}) SP py={py_sim.sp.current_sp} vs rs={rs_sim.current_sp}"
        elif len(rs_turn) != len(py_turn):
            mismatch = f"T{turn} ({py_actor}) hits py={len(py_turn)} vs rs={len(rs_turn)} (py_sum={py_sum:.2f}, rs_sum={rs_sum:.2f})"
        elif py_sum > 0.0 or rs_sum > 0.0:
            rel_err = abs(rs_sum - py_sum) / max(abs(py_sum), 1e-12)
            if rel_err >= 1e-6:
                ratio = (py_sum / rs_sum) if abs(rs_sum) > 1e-12 else float("inf")
                mismatch = (
                    f"T{turn} ({py_actor}) dmg py={py_sum:.4f} vs rs={rs_sum:.4f} "
                    f"(rel={rel_err:.6%}, py/rs={ratio:.6f})"
                )

        if mismatch:
            if verbose:
                print("  --- PY HITS ---")
                for idx, (atk, tgt, dmg) in enumerate(py_turn_recs, 1):
                    print(f"    #{idx}: {atk} -> {tgt}: {dmg:.6f}")
                print("  --- RS HITS ---")
                rs_bds = rs_sim.damage_log_breakdowns()[rs_before:]
                for idx, rec in enumerate(rs_turn_recs, 1):
                    bd_str = ""
                    if idx - 1 < len(rs_bds):
                        bd = rs_bds[idx - 1][3]
                        bd_str = f" | base={bd.base_dmg:.4f} dmg%={bd.dmg_boost_mult:.4f} def={bd.def_mult:.4f} res={bd.res_mult:.4f} vuln={bd.vuln_mult:.4f} red={bd.reduction_mult:.4f} bar={bd.barrier_mult:.4f} fat={bd.fatigue_mult:.4f} crit={bd.crit_mult:.4f}"
                    print(f"    #{idx}: {rec[0]} -> {rec[1]} [{rec[2]}]: {rec[5]:.6f}{bd_str}")
                stat_res = verify_live_stat_parity(py_sim, rs_sim)
                if stat_res.get("mismatches"):
                    print("  --- LIVE STAT MISMATCHES ---")
                    for mm in stat_res["mismatches"]:
                        print(f"    {mm}")
                print("  --- HP DIFFS ---")
                for e in py_sim.entities:
                    rs_st = rs_sim.entity_state(e.name)
                    if rs_st is not None:
                        rs_hp, rs_max_hp = rs_st[0], rs_st[1]
                        if abs(e.current_hp - rs_hp) > 1e-4 or abs(e.max_hp - rs_max_hp) > 1e-4:
                            print(f"    {e.name}: py_hp={e.current_hp:.4f}/{e.max_hp:.4f} vs rs_hp={rs_hp:.4f}/{rs_max_hp:.4f}")
                unhandled = _semantic_unhandled_tasks(rs_sim)
                if unhandled:
                    print(f"  --- UNHANDLED SEMANTIC TASKS ({len(unhandled)} types) ---")
                    for ut, cnt in unhandled.items():
                        print(f"    {ut}: {cnt}")
            return {
                "case": case.key,
                "log_file": case.log_file,
                "status": "DIFF",
                "turns": turns_ok,
                "detail": mismatch,
                "unhandled_tasks": _semantic_unhandled_tasks(rs_sim),
                "elapsed": time.perf_counter() - t0,
            }

        turns_ok = turn

    return {
        "case": case.key,
        "log_file": case.log_file,
        "status": "CAP",
        "turns": turns_ok,
        "detail": f"matched up to cap ({turns_ok} turns, AV={py_sim.current_av:.2f})",
        "unhandled_tasks": _semantic_unhandled_tasks(rs_sim),
        "elapsed": time.perf_counter() - t0,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description="Rust vs Python V2 golden-case parity matrix")
    parser.add_argument("--filter", action="append", default=[], help="Substring filter on stage/log key")
    parser.add_argument("--max-turns", type=int, default=120, help="Max turns per case")
    parser.add_argument("--verbose", action="store_true", help="Print turn-by-turn log and hit breakdown on diff")
    args = parser.parse_args()

    cases = list(GOLDEN_CASES)
    if args.filter:
        cases = [
            c for c in cases
            if any(f in c.key or f in c.log_file or f in c.suite for f in args.filter)
        ]

    passed = 0
    agg_unhandled: Dict[str, int] = {}
    agg_case_hits: Dict[str, int] = {}
    for idx, case in enumerate(cases, 1):
        if args.verbose:
            print(f"\n[{idx}/{len(cases)}] {case.key} ({case.log_file})")
        res = run_case_parity(case, max_turns=args.max_turns, verbose=args.verbose)
        if res["status"] == "PASS":
            passed += 1
        uh = res.get("unhandled_tasks") or {}
        for ut, cnt in uh.items():
            agg_unhandled[ut] = agg_unhandled.get(ut, 0) + cnt
            agg_case_hits[ut] = agg_case_hits.get(ut, 0) + 1
        uh_note = ""
        if uh:
            top3 = ", ".join(f"{k.split('.')[-1]}({v})" for k, v in list(uh.items())[:3])
            uh_note = f" | unhandled={len(uh)} [{top3}]"
        print(
            f"[{idx:02d}/{len(cases):02d}] {res['status']:9s} {res['case']:25s} "
            f"({res['elapsed']:5.2f}s) | {res['detail']}{uh_note}"
        )
        if args.verbose and res.get("traceback"):
            print(res["traceback"])

    print(f"\nSummary: {passed}/{len(cases)} full-battle 0-diff")
    if agg_unhandled:
        print(f"\nUnhandled semantic task types across {len(cases)} cases ({len(agg_unhandled)} unique):")
        for ut, cnt in sorted(agg_unhandled.items(), key=lambda kv: (-agg_case_hits[kv[0]], -kv[1], kv[0])):
            print(f"  {ut}: {agg_case_hits[ut]} cases, {cnt} calls")
    return 0 if passed == len(cases) else 1


if __name__ == "__main__":
    raise SystemExit(main())
