# coding: utf-8
"""Free-Run 行动轴导出工具（JSON / Markdown / CSV）。

隔离契约：
- 严格仅依赖标准库与 `simulator.freerun` 类型，严禁导入 `simulator.golden`、`simulator.plugins` 或 `simulator.vm.reconcile`。
"""
from __future__ import annotations

import csv
import io
import json
from typing import Any, Dict, Iterable, List, Mapping, Optional, Sequence


def _action_label(action_type: str) -> str:
    low = str(action_type or "").lower()
    if "ultimate" in low:
        return "终结技"
    if "bpskill" in low or low == "skill" or "skill" in low and "servant" not in low:
        return "战技"
    if "normal" in low or "basic" in low:
        return "普攻"
    if "followup" in low or "insert" in low:
        return "追加攻击"
    if "servant" in low or "memo" in low:
        return "忆灵技"
    if "aha" in low or "elation" in low:
        return "阿哈时刻"
    return str(action_type or "行动")


def build_export_payload_from_battle(
    result: Any,
    plan: Optional[Any] = None,
    *,
    stage_name: str = "",
    team_summary: Optional[Sequence[Mapping[str, Any]]] = None,
    reasons: Sequence[Any] = (),
    meta: Optional[Mapping[str, Any]] = None,
) -> Dict[str, Any]:
    """将 `BattleResult` + 可选 `RotationPlan` + `BasicReason` 转为统一可导出的字典载荷。"""
    plan_dict = (
        plan.to_canonical_dict()
        if plan is not None and hasattr(plan, "to_canonical_dict")
        else (dict(plan) if isinstance(plan, Mapping) else None)
    )

    timeline_rows: List[Dict[str, Any]] = []
    for rec in getattr(result, "timeline", ()) or ():
        if isinstance(rec, Mapping):
            timeline_rows.append(dict(rec))
            continue
        is_enemy = bool(getattr(rec, "is_enemy", False))
        timeline_rows.append(
            {
                "seq": int(getattr(rec, "seq", len(timeline_rows) + 1)),
                "av": round(float(getattr(rec, "av", 0.0)), 2),
                "cycle": int(getattr(rec, "cycle", 0)),
                "wave": int(getattr(rec, "wave", 1)),
                "side": "enemy" if is_enemy else "ally",
                "actor": str(getattr(rec, "actor_name", getattr(rec, "actor", ""))),
                "is_enemy": is_enemy,
                "action_type": str(getattr(rec, "action_type", "")),
                "skill_id": int(getattr(rec, "skill_config_id", 0) or 0),
                "skill_name": _action_label(str(getattr(rec, "action_type", ""))),
                "targets": [],
                "damage": round(float(getattr(rec, "damage", 0.0)), 2),
                "note": "",
            }
        )

    reason_rows: List[Dict[str, Any]] = []
    for r in reasons or ():
        if isinstance(r, Mapping):
            reason_rows.append(dict(r))
        else:
            reason_rows.append(
                {
                    "member": str(getattr(r, "member", "")),
                    "category": str(getattr(r, "category", "")),
                    "key": str(getattr(r, "key", "")),
                    "value": str(getattr(r, "value", "")),
                    "reason": str(getattr(r, "reason", "")),
                }
            )

    summary_meta: Dict[str, Any] = {
        "stage_id": int(getattr(result, "stage_id", 0) or 0),
        "stage_name": str(stage_name or ""),
        "cleared": bool(getattr(result, "cleared", False)),
        "team_wiped": bool(getattr(result, "team_wiped", False)),
        "final_av": round(float(getattr(result, "final_av", 0.0)), 2),
        "final_cycle": int(getattr(result, "final_cycle", 0)),
        "final_wave": int(getattr(result, "final_wave", 1)),
        "total_damage": round(float(getattr(result, "total_damage", 0.0)), 2),
        "dpav": round(float(getattr(result, "dpav", 0.0)), 2),
        "hits_taken": int(getattr(result, "hits_taken", 0)),
        "support_skills": int(getattr(result, "support_skills", 0)),
        "crit_mode": str(getattr(result, "crit_mode", "")),
    }
    if meta:
        for k, v in meta.items():
            if k not in summary_meta or not summary_meta[k]:
                summary_meta[k] = v

    damage_by_owner = {
        str(k): round(float(v), 2)
        for k, v in (getattr(result, "damage_by_owner", {}) or {}).items()
    }
    damage_by_type = {
        str(k): round(float(v), 2)
        for k, v in (getattr(result, "damage_by_type", {}) or {}).items()
    }

    return {
        "schema": "astral_axis_v1",
        "meta": summary_meta,
        "team": [dict(m) for m in (team_summary or ())],
        "plan": plan_dict,
        "damage_by_owner": damage_by_owner,
        "damage_by_type": damage_by_type,
        "reasons": reason_rows,
        "timeline": timeline_rows,
    }


def export_timeline_json(payload: Mapping[str, Any]) -> str:
    """导出为格式化的 JSON 文本。"""
    return json.dumps(payload, ensure_ascii=False, indent=2)


def export_timeline_markdown(payload: Mapping[str, Any]) -> str:
    """导出为人类可读、适合分享的 Markdown 行动轴战报。"""
    meta = payload.get("meta") or {}
    stage_id = meta.get("stage_id", "")
    stage_name = meta.get("stage_name") or (f"关卡 {stage_id}" if stage_id else "未知关卡")
    cleared = meta.get("cleared")
    status_str = "已通关" if cleared is True else ("团灭" if meta.get("team_wiped") else "实录 / 截断")
    final_av = float(meta.get("final_av") or 0.0)
    final_cycle = int(meta.get("final_cycle") or 0)
    total_dmg = float(meta.get("total_damage") or 0.0)
    dpav = float(meta.get("dpav") or 0.0)

    lines: List[str] = [
        f"# 星穹排轴战报 · {stage_name}",
        "",
        f"- **关卡**: {stage_name} (`{stage_id}`)",
        f"- **战果**: {status_str} · `{final_cycle}T` · `{final_av:.2f} AV`",
        f"- **总伤害**: `{total_dmg:,.0f}` · **DPAV**: `{dpav:,.1f}`",
    ]
    if meta.get("maze_buff_names"):
        lines.append(f"- **关卡增益**: {' / '.join(str(x) for x in meta['maze_buff_names'])}")

    team = payload.get("team") or []
    if team:
        lines.extend(["", "## 参战阵容", "", "| 号位 | 角色 | 星魂 | 光锥 | 遗器套装 | 速度 | 暴击 / 暴伤 |", "|---:|---|---:|---|---|---:|---:|"])
        for idx, ch in enumerate(team, start=1):
            lc = ch.get("light_cone") or {}
            lc_str = f"{lc.get('name', '-')} (叠{lc.get('rank', 1)})" if lc.get("name") or lc.get("id") else "-"
            sets = " + ".join(
                f"{s.get('name', s.get('id'))}×{s.get('count', '')}"
                for s in (ch.get("relic_sets") or ())
            ) or "-"
            stats = ch.get("stats") or {}
            spd_obj = stats.get("spd")
            spd_val = float(spd_obj.get("total", 0.0)) if isinstance(spd_obj, Mapping) else float(spd_obj or 0.0)
            cr = float(stats.get("crit_rate") or 0.0) * 100.0
            cd = float(stats.get("crit_dmg") or 0.0) * 100.0
            lines.append(
                f"| {idx} | {ch.get('name', '')} | {int(ch.get('eidolon', 0))}魂 | {lc_str} | {sets} | {spd_val:.1f} | {cr:.1f}% / {cd:.1f}% |"
            )

    dmg_by_owner = payload.get("damage_by_owner") or {}
    if dmg_by_owner:
        tot = max(1.0, sum(float(v) for v in dmg_by_owner.values()))
        lines.extend(["", "## 伤害贡献", ""])
        for name, dmg in sorted(dmg_by_owner.items(), key=lambda kv: -float(kv[1])):
            val = float(dmg)
            lines.append(f"- **{name}**: `{val:,.0f}` ({val / tot * 100.0:.1f}%)")

    reasons = payload.get("reasons") or []
    if reasons:
        lines.extend(["", "## 关键排轴操作说明", ""])
        for r in reasons:
            lines.append(f"- **[{r.get('member', '')}]** `{r.get('key', '')}={r.get('value', '')}`: {r.get('reason', '')}")

    timeline = payload.get("timeline") or []
    lines.extend(["", "## 逐动行动轴", ""])
    cur_group = None
    for item in timeline:
        cyc = int(item.get("cycle", 0))
        wv = int(item.get("wave", 1))
        grp = (wv, cyc)
        if grp != cur_group:
            cur_group = grp
            lines.extend([
                f"### 第 {wv} 波 · 第 {cyc + 1} 轮 ({cyc}T)",
                "",
                "| # | AV | 阵营 | 行动者 | 类型 | 技能/说明 | 目标 | 伤害 |",
                "|---:|---:|---|---|---|---|---|---:|",
            ])
        side = "敌方" if item.get("is_enemy") or item.get("side") == "enemy" else ("机制" if item.get("side") == "system" else "我方")
        tgts = ", ".join(str(t) for t in (item.get("targets") or ())) or "-"
        dmg_val = float(item.get("damage") or 0.0)
        dmg_str = f"{dmg_val:,.0f}" if dmg_val > 0.0 else "-"
        skill_desc = item.get("skill_name") or item.get("action_type") or ""
        if item.get("note"):
            skill_desc = f"{skill_desc} ({item['note']})" if skill_desc else str(item["note"])
        lines.append(
            f"| {item.get('seq', '')} | {float(item.get('av') or 0.0):.2f} | {side} | {item.get('actor', '')} | {_action_label(str(item.get('action_type', '')))} | {skill_desc} | {tgts} | {dmg_str} |"
        )

    plan = payload.get("plan")
    if plan:
        lines.extend(["", "## 声明式 RotationPlan", "", "```json", json.dumps(plan, ensure_ascii=False, indent=2), "```"])

    return "\n".join(lines) + "\n"


def export_timeline_csv(payload: Mapping[str, Any]) -> str:
    """导出为带 UTF-8 BOM 的 CSV 表格（Excel 直接打开不乱码）。"""
    buf = io.StringIO()
    writer = csv.writer(buf, lineterminator="\n")
    writer.writerow(["seq", "av", "cycle", "wave", "side", "actor", "action_type", "skill_name", "targets", "damage", "note"])
    for item in payload.get("timeline") or ():
        side = "enemy" if item.get("is_enemy") or item.get("side") == "enemy" else str(item.get("side") or "ally")
        tgts = " / ".join(str(t) for t in (item.get("targets") or ()))
        writer.writerow(
            [
                int(item.get("seq") or 0),
                f"{float(item.get('av') or 0.0):.2f}",
                int(item.get("cycle") or 0),
                int(item.get("wave") or 1),
                side,
                str(item.get("actor") or ""),
                str(item.get("action_type") or ""),
                str(item.get("skill_name") or ""),
                tgts,
                f"{float(item.get('damage') or 0.0):.2f}",
                str(item.get("note") or ""),
            ]
        )
    return "\ufeff" + buf.getvalue()
