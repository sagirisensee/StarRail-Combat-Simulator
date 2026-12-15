#!/usr/bin/env python3
"""Structural diff between Python-bridge and Pure-Rust kernel input snapshots."""

from __future__ import annotations

import json
import sys
from pathlib import Path
from typing import Any, Dict, List, Tuple


def _fmt_val(v: Any) -> str:
    if isinstance(v, float):
        return f"{v:.6g}"
    if isinstance(v, (list, dict)) and len(json.dumps(v, ensure_ascii=False)) > 120:
        if isinstance(v, list):
            return f"<list len={len(v)}>"
        return f"<dict keys={len(v)}>"
    return json.dumps(v, ensure_ascii=False)


def _diff_dict(
    a: Dict[str, Any],
    b: Dict[str, Any],
    prefix: str,
    diffs: List[str],
    *,
    ignore_keys: Tuple[str, ...] = (),
    float_tol: float = 1e-4,
) -> None:
    keys = sorted(set(a.keys()) | set(b.keys()))
    for k in keys:
        if k in ignore_keys:
            continue
        p = f"{prefix}.{k}" if prefix else k
        if k not in a:
            diffs.append(f"+ [RS_ONLY] {p} = {_fmt_val(b[k])}")
            continue
        if k not in b:
            diffs.append(f"- [PY_ONLY] {p} = {_fmt_val(a[k])}")
            continue
        va, vb = a[k], b[k]
        if isinstance(va, (int, float)) and isinstance(vb, (int, float)) and not isinstance(va, bool):
            if abs(float(va) - float(vb)) > float_tol:
                diffs.append(f"~ [DIFF]    {p}: PY={_fmt_val(va)} vs RS={_fmt_val(vb)}")
        elif isinstance(va, dict) and isinstance(vb, dict):
            _diff_dict(va, vb, p, diffs, float_tol=float_tol)
        elif isinstance(va, list) and isinstance(vb, list):
            if va != vb:
                if len(va) != len(vb):
                    diffs.append(f"~ [LEN]     {p}: PY len={len(va)} vs RS len={len(vb)}")
                sa = set(json.dumps(x, sort_keys=True, ensure_ascii=False) for x in va)
                sb = set(json.dumps(x, sort_keys=True, ensure_ascii=False) for x in vb)
                only_a = sorted(sa - sb)
                only_b = sorted(sb - sa)
                for x in only_a[:8]:
                    diffs.append(f"  - [PY_ITEM] {p}: {x}")
                if len(only_a) > 8:
                    diffs.append(f"  - [PY_ITEM] {p}: ... (+{len(only_a) - 8} more)")
                for x in only_b[:8]:
                    diffs.append(f"  + [RS_ITEM] {p}: {x}")
                if len(only_b) > 8:
                    diffs.append(f"  + [RS_ITEM] {p}: ... (+{len(only_b) - 8} more)")
        elif va != vb:
            diffs.append(f"~ [DIFF]    {p}: PY={_fmt_val(va)} vs RS={_fmt_val(vb)}")


def _diff_modifiers(py_mods: List[Dict[str, Any]], rs_mods: List[Dict[str, Any]], prefix: str, diffs: List[str]) -> None:
    def _key(m: Dict[str, Any]) -> Tuple[str, str, str]:
        return (str(m.get("name", "")), str(m.get("ability_name", "")), str(m.get("caster_id", "")))

    py_map: Dict[Tuple[str, str, str], Dict[str, Any]] = {}
    for m in py_mods:
        py_map[_key(m)] = m
    rs_map: Dict[Tuple[str, str, str], Dict[str, Any]] = {}
    for m in rs_mods:
        rs_map[_key(m)] = m

    for k in sorted(set(py_map.keys()) | set(rs_map.keys())):
        m_label = f"{prefix}.mod[{k[0]} | ab={k[1]} | caster={k[2]}]"
        if k not in rs_map:
            diffs.append(f"- [PY_ONLY] {m_label}")
            continue
        if k not in py_map:
            diffs.append(f"+ [RS_ONLY] {m_label}")
            continue
        _diff_dict(py_map[k], rs_map[k], m_label, diffs, ignore_keys=("name", "ability_name", "caster_id"))


def diff_snapshots(py_path: Path, rs_path: Path, *, focus: bool = False) -> int:
    py = json.loads(py_path.read_text(encoding="utf-8"))
    rs = json.loads(rs_path.read_text(encoding="utf-8"))

    diffs: List[str] = []

    # 1. Meta
    _diff_dict(
        py.get("meta", {}),
        rs.get("meta", {}),
        "meta",
        diffs,
        ignore_keys=("hard_level_ratios",) if focus else (),
    )

    # 2. Entities (match by name)
    py_ents = {e["name"]: e for e in py.get("entities", [])}
    rs_ents = {e["name"]: e for e in rs.get("entities", [])}
    ent_ignore = ("id", "active_modifiers", "rank_activated_count")
    if focus:
        ent_ignore = ent_ignore + ("path", "policy", "battle_event_sub_type")
    for ename in sorted(set(py_ents.keys()) | set(rs_ents.keys())):
        if ename not in rs_ents:
            diffs.append(f"- [PY_ONLY] entity.{ename}")
            continue
        if ename not in py_ents:
            diffs.append(f"+ [RS_ONLY] entity.{ename}")
            continue
        pe, re = py_ents[ename], rs_ents[ename]
        if focus:
            pe = dict(pe)
            re = dict(re)
            # Filter out harmless 0.0 default entries in equip_dynamics
            for obj in (pe, re):
                if isinstance(obj.get("equip_dynamics"), dict):
                    obj["equip_dynamics"] = {
                        k: v for k, v in obj["equip_dynamics"].items() if abs(float(v)) > 1e-9
                    }
        _diff_dict(
            pe,
            re,
            f"entity.{ename}",
            diffs,
            ignore_keys=ent_ignore,
        )
        _diff_modifiers(
            pe.get("active_modifiers", []),
            re.get("active_modifiers", []),
            f"entity.{ename}",
            diffs,
        )

    # 3. __LEVEL__ state
    pl = py.get("level_state", {})
    rl = rs.get("level_state", {})
    _diff_dict(pl, rl, "level_state", diffs, ignore_keys=("active_modifiers",))
    _diff_modifiers(pl.get("active_modifiers", []), rl.get("active_modifiers", []), "level_state", diffs)

    # 4. Blueprints & Pending Waves
    _diff_dict(
        py.get("blueprints", {}),
        rs.get("blueprints", {}),
        "blueprints",
        diffs,
        ignore_keys=("bundle_abilities_count", "battle_event_blueprints") if focus else ("bundle_abilities_count",),
    )
    if py.get("pending_waves", []) != rs.get("pending_waves", []):
        pw_py = py.get("pending_waves", [])
        pw_rs = rs.get("pending_waves", [])
        if len(pw_py) != len(pw_rs):
            diffs.append(f"~ [LEN]     pending_waves: PY={len(pw_py)} vs RS={len(pw_rs)}")
        for idx in range(min(len(pw_py), len(pw_rs))):
            _diff_dict(pw_py[idx], pw_rs[idx], f"pending_waves[{idx}]", diffs)

    # 5. Replay & Oracle
    _diff_dict(py.get("replay_and_oracle", {}), rs.get("replay_and_oracle", {}), "replay_and_oracle", diffs)

    if not diffs:
        print("OK: 0 differences between Python-bridge and Pure-Rust kernel snapshots!")
        return 0

    print(f"Found {len(diffs)} snapshot differences{' (focus mode)' if focus else ''}:")
    for d in diffs:
        print(d)
    return 1


if __name__ == "__main__":
    argv = [a for a in sys.argv[1:] if a != "--focus"]
    focus_mode = "--focus" in sys.argv[1:]
    if len(argv) != 2:
        print("Usage: diff_kernel_snapshots.py [--focus] <py_snapshot.json> <rs_snapshot.json>")
        sys.exit(2)
    sys.exit(diff_snapshots(Path(argv[0]), Path(argv[1]), focus=focus_mode))
