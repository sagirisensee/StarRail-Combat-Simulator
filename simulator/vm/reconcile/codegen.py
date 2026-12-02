# coding: utf-8
"""对账报告格式化与单元测试代码生成器（从 reconcile_generator.py 拆分）。"""

from __future__ import annotations

import os
from typing import Optional

from .models import ROOT_DIR, ReconcileReport


def format_report(report: ReconcileReport, *, threshold: float = 0.0001, verbose: bool = False) -> str:
    """将 ReconcileReport 格式化为可读的终端诊断报告。"""
    over = [td for td in report.turn_diffs if td.err >= threshold]
    lines = [
        f"=== VM Reconcile Report: {os.path.basename(report.meta.log_path)} ===",
        f"Stage      : {report.meta.stage_id} ({report.stage_mode})",
        f"Team       : {report.meta.team_names} (UIDs={report.meta.team_uids})",
        f"RNG Plugin : {report.plugin_mode}",
        f"Trajectory : turns={report.turn_matched}/{report.turn_total} ults={report.ult_matched}/{report.ult_total} "
        f"sp_grant={report.sp_granted} mem_grant={report.memoria_granted:.1f} forced/failed={report.forced_or_failed}",
        f"Damage     : GT={report.golden_total_damage:,.2f}  SIM={report.sim_total_damage:,.2f}  "
        f"total_err={report.total_err:.4%}  max_turn_err={report.max_turn_err:.4%}  over_{threshold:.2%}={len(over)}/{len(report.turn_diffs)}",
    ]
    if report.inferred_memosprite_hits:
        lines.append("Memosprite / skip inferences:")
        for hit in report.inferred_memosprite_hits:
            lines.append(
                f"  AV={hit.av:6.2f} enemy={hit.enemy_uid} kind={hit.kind:7s} -> {list(hit.targets)} [{hit.source}]"
            )
    if report.enemy_hit_mismatches:
        lines.append(f"Enemy hit mismatches ({len(report.enemy_hit_mismatches)}):")
        for mm in report.enemy_hit_mismatches:
            sk_info = f" {mm.skill_key}({mm.skill_id}/{mm.expected_scope})" if mm.skill_id else ""
            exp_info = f" expected={list(mm.expected_hits)}" if mm.expected_hits else ""
            lines.append(
                f"  [HIT MISMATCH] AV={mm.av:6.2f} {mm.enemy_name}{sk_info}:{exp_info} sim={list(mm.sim_hits)} log={list(mm.log_hits)}"
            )
    rows = report.turn_diffs if verbose else over
    if rows:
        lines.append("")
        lines.append(f"Per-turn breakdown ({'ALL' if verbose else f'>= {threshold:.2%}'}):")
        for td in rows:
            lines.append(
                f"  AV={td.av:6.2f}  err={td.err:7.3%}  GT={td.gt_total:11.2f}  SIM={td.sim_total:11.2f}  "
                f"diff={td.sim_total - td.gt_total:+10.2f}  atks={td.attackers}"
            )
            for cat, (gv, sv) in td.breakdown.items():
                if abs(sv - gv) > 1.0:
                    ce = (sv - gv) / gv if gv > 0 else 1.0
                    lines.append(f"      {cat:28s} GT={gv:10.2f} SIM={sv:10.2f} ({ce:+.3%})")
    return "\n".join(lines)


def emit_alignment_test(
    report: ReconcileReport,
    *,
    output_path: Optional[str] = None,
    force_data_driven: bool = False,
) -> str:
    """根据对账报告生成标准 unittest 对账脚本并返回写入路径。"""
    meta = report.meta
    if output_path is None:
        fname = f"test_vm_{meta.stage_id}_{meta.tag}_alignment.py"
        output_path = os.path.join(ROOT_DIR, "simulator", "vm", fname)

    team_literal = repr(meta.team_names)
    rel_log = os.path.basename(meta.log_path)
    code = f'''# coding: utf-8
"""自动生成的 VM 对账测试：stage={meta.stage_id}, log={rel_log}。"""

import os
import unittest

from simulator.vm.reconcile_generator import reconcile_log

ROOT_DIR = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


class TestVMStage{meta.stage_id}_{meta.tag}Alignment(unittest.TestCase):
    def test_alignment(self) -> None:
        log_path = os.path.join(ROOT_DIR, "battle_logs", {rel_log!r})
        rep = reconcile_log(log_path)
        self.assertEqual(rep.turn_matched, rep.turn_total)
        self.assertEqual(rep.ult_matched, rep.ult_total)
        self.assertEqual(rep.sp_granted, 0)
        self.assertEqual(rep.memoria_granted, 0.0)
        self.assertEqual(rep.forced_or_failed, 0)
        self.assertEqual(rep.enemy_hit_mismatches, [])
        self.assertLess(rep.total_err, 0.0001, f"总伤偏差过大: {{rep.total_err:.4%}}")
        for td in rep.turn_diffs:
            self.assertLess(
                td.err,
                0.0001,
                f"AV={{td.av:.2f}} 单动偏差过大: {{td.err:.3%}} (GT={{td.gt_total:.2f}}, SIM={{td.sim_total:.2f}})",
            )


if __name__ == "__main__":
    unittest.main()
'''
    os.makedirs(os.path.dirname(os.path.abspath(output_path)), exist_ok=True)
    with open(output_path, "w", encoding="utf-8") as fh:
        fh.write(code)
    return output_path
