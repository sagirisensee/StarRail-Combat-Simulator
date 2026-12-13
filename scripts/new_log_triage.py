#!/usr/bin/env python3
# coding: utf-8
"""新日志对账分流：一条命令判定"这份新日志为什么对不上"。

用法::

    python scripts/new_log_triage.py battle_logs/battle_20261213_120000.jsonl
    python scripts/new_log_triage.py battle_logs/*.jsonl --json
    python scripts/new_log_triage.py <log> --av-budget 30 --team 档案A,档案B,档案C,档案D

退出码：全部 `aligned` 为 0；存在未对齐的日志为 2（可直接挂 CI / 批量预检）。
"""

from __future__ import annotations

import argparse
import json
import os
import sys
from typing import List, Optional, Sequence

ROOT_DIR = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
if ROOT_DIR not in sys.path:
    sys.path.insert(0, ROOT_DIR)

from simulator.db.character_db import CharacterDB  # noqa: E402
from simulator.vm.loader import GameDataLoader  # noqa: E402
from simulator.vm.reconcile.models import (  # noqa: E402
    DEFAULT_CHAR_DB_PATH,
    load_optional_char_db,
)
from simulator.vm.reconcile.triage import (  # noqa: E402
    CATEGORY_ALIGNED,
    CATEGORY_LABELS,
    TriageResult,
    triage_log,
)


def _print_result(result: TriageResult, *, verbose: bool) -> None:
    print(f"\n=== {os.path.basename(result.log_path) or result.log_path} ===")
    print(f"  判定: [{CATEGORY_LABELS.get(result.category, result.category)}] "
          f"confidence={result.confidence}")
    print(f"  结论: {result.summary}")
    if verbose:
        for line in result.evidence:
            print(f"  · {line}")
        if result.next_steps:
            print("  下一步:")
            for step in result.next_steps:
                print(f"    - {step}")


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = argparse.ArgumentParser(description="新日志对账分流（首个分歧四分类）")
    parser.add_argument("logs", nargs="+", help="一个或多个 battle_logs/*.jsonl")
    parser.add_argument("--threshold", type=float, default=1e-6, help="误差阈值（默认 1e-6）")
    parser.add_argument("--av-budget", type=float, default=None, help="截断模拟最大 AV（调试提速）")
    parser.add_argument("--extra-maze-buffs", default="", help="逗号分隔的额外 MazeBuff ID")
    parser.add_argument("--team", default="", help="逗号分隔的队伍档案名覆盖（按 1..4 号位）")
    parser.add_argument("--json", action="store_true", help="按行输出 JSON，便于批量统计一次过率")
    parser.add_argument("--quiet", action="store_true", help="只输出判定与结论")
    args = parser.parse_args(argv)

    extra_buffs = [int(x) for x in args.extra_maze_buffs.split(",") if x.strip()]
    team_override = [x for x in (t.strip() for t in args.team.split(",")) if x] or None
    char_db = load_optional_char_db(DEFAULT_CHAR_DB_PATH) if team_override else CharacterDB()
    loader = GameDataLoader()

    results: List[TriageResult] = []
    for log_path in args.logs:
        if not os.path.exists(log_path):
            print(f"跳过不存在的日志: {log_path}", file=sys.stderr)
            continue
        result = triage_log(
            log_path,
            threshold=args.threshold,
            av_budget=args.av_budget,
            extra_maze_buff_ids=extra_buffs,
            team_override=team_override,
            db=char_db,
            loader=loader,
        )
        results.append(result)
        if args.json:
            print(json.dumps(result.to_dict(), ensure_ascii=False, sort_keys=True))
        else:
            _print_result(result, verbose=not args.quiet)

    if not args.json and results:
        aligned = sum(1 for r in results if r.category == CATEGORY_ALIGNED)
        print(f"\n合计: {aligned}/{len(results)} 份一次对齐")
        for r in results:
            if r.category != CATEGORY_ALIGNED:
                print(f"  - {os.path.basename(r.log_path)}: "
                      f"{CATEGORY_LABELS.get(r.category, r.category)}")

    return 0 if all(r.category == CATEGORY_ALIGNED for r in results) else 2


if __name__ == "__main__":
    raise SystemExit(main())
