# coding: utf-8
"""全量实机日志回归矩阵：一条命令并行跑完全部 11 组关卡（23 份 V2 日志），输出汇总表并与基线逐格比对。

用法示例:
  # 1) 运行全量回归矩阵并与 battle_logs/regression_baseline.json 比对
  python scripts/regression_matrix.py

  # 2) 受限环境（如禁止命名管道的沙箱）串行执行（默认并行失败也会自动回退）
  python scripts/regression_matrix.py --serial

  # 3) 运行全量矩阵并刷新基线文件（仅全部 PASS 时允许；失败时需显式 --force）
  python scripts/regression_matrix.py --update-baseline

  # 4) 只跑特定关卡或日志（支持多个过滤词，按 suite / stage / log 子串匹配）
  python scripts/regression_matrix.py --filter 30325 --filter 30510021

  # 5) 仅展示失败或相对基线有变化的条目
  python scripts/regression_matrix.py --only-diff

  # 6) 控制并发数或单例超时
  python scripts/regression_matrix.py -j 6 --timeout 300
"""

from __future__ import annotations

import argparse
import concurrent.futures
import datetime
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import time
from concurrent.futures.process import BrokenProcessPool
from typing import Any, Dict, List, Optional, Sequence, Set, Tuple

ROOT = pathlib.Path(__file__).resolve().parent.parent
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from simulator.vm.reconcile.golden_cases import (  # noqa: E402
    GOLDEN_CASES,
    GoldenCase,
    check_golden_alignment,
)

DEFAULT_BASELINE_PATH = ROOT / "battle_logs" / "regression_baseline.json"
BATTLE_LOGS_DIR = ROOT / "battle_logs"
BASELINE_SCHEMA_VERSION = 2

_NON_EXEC_STATUSES = ("CRASH", "MISSING", "TIMEOUT")

# Worker-local cached DB & Loader (initialized once per worker process)
_WORKER_DB: Any = None
_WORKER_LOADER: Any = None


def _init_worker() -> None:
    global _WORKER_DB, _WORKER_LOADER
    from simulator.db.character_db import CharacterDB
    from simulator.vm.loader import GameDataLoader

    _WORKER_DB = CharacterDB()
    _WORKER_LOADER = GameDataLoader()


def _case_meta_fields(case: GoldenCase) -> Dict[str, Any]:
    return {
        "key": case.key,
        "suite": case.suite,
        "stage_id": case.stage_id,
        "log_file": case.log_file,
        "log_tag": case.log_tag,
        "turn_limit": case.turn_limit,
        "total_limit": case.total_limit,
        "dot_limit": case.dot_limit,
        "check_total": case.check_total,
        "check_dot": case.check_dot,
        "require_dot_diffs": case.require_dot_diffs,
        "check_ult_energy": case.check_ult_energy,
    }


def _make_error_row(case: GoldenCase, status: str, error: str, elapsed_s: float) -> Dict[str, Any]:
    row = _case_meta_fields(case)
    row.update(
        {
            "status": status,
            "error": error,
            "elapsed_s": round(elapsed_s, 3),
        }
    )
    return row


def _run_single_case(payload: Tuple[GoldenCase, Optional[float]]) -> Dict[str, Any]:
    case, av_budget = payload
    global _WORKER_DB, _WORKER_LOADER
    if _WORKER_DB is None or _WORKER_LOADER is None:
        _init_worker()

    from simulator.vm.reconcile.runner import reconcile_log

    log_path = BATTLE_LOGS_DIR / case.log_file
    t0 = time.perf_counter()
    if not log_path.exists():
        return _make_error_row(case, "MISSING", f"Log file not found: {log_path}", time.perf_counter() - t0)

    try:
        rep = reconcile_log(
            str(log_path),
            db=_WORKER_DB,
            loader=_WORKER_LOADER,
            loadouts=case.loadouts,
            force_data_driven=True,
            av_budget=av_budget,
            skill_levels_by_uid=case.skill_levels_by_uid,
            disabled_traces_by_uid=case.disabled_traces_by_uid,
        )
    except Exception as exc:
        return _make_error_row(case, "CRASH", f"{type(exc).__name__}: {exc}", time.perf_counter() - t0)

    elapsed = time.perf_counter() - t0
    max_dot_err = max((d.err for d in rep.dot_diffs), default=0.0)
    worst_turn = max(rep.turn_diffs, key=lambda d: d.err) if rep.turn_diffs else None
    first_bad_turn = next((d for d in rep.turn_diffs if d.err >= case.turn_limit), None)
    first_bad_dot = (
        next((d for d in rep.dot_diffs if d.err >= case.dot_limit), None)
        if case.dot_limit is not None
        else None
    )

    passed, failure_reasons = check_golden_alignment(rep, case)
    row = _case_meta_fields(case)
    row.update(
        {
            "status": "PASS" if passed else "FAIL",
            "failure_reasons": failure_reasons,
            "total_err": float(rep.total_err),
            "max_turn_err": float(rep.max_turn_err),
            "worst_turn_av": round(float(worst_turn.av), 2) if worst_turn is not None else None,
            "first_bad_av": (
                round(float(first_bad_turn.av), 2)
                if first_bad_turn is not None
                else (round(float(first_bad_dot.av), 2) if first_bad_dot is not None else None)
            ),
            "max_dot_err": float(max_dot_err),
            "dot_count": len(rep.dot_diffs),
            "turn_matched": int(rep.turn_matched),
            "turn_total": int(rep.turn_total),
            "ult_matched": int(rep.ult_matched),
            "ult_total": int(rep.ult_total),
            "hit_mismatches": len(rep.enemy_hit_mismatches),
            "sp_granted": int(rep.sp_granted),
            "ult_energy_granted": float(rep.ult_energy_granted),
            "memoria_granted": float(rep.memoria_granted),
            "presence_grants": int(rep.presence_grants),
            "forced_or_failed": int(rep.forced_or_failed),
            "golden_total_damage": round(float(rep.golden_total_damage), 2),
            "sim_total_damage": round(float(rep.sim_total_damage), 2),
            "elapsed_s": round(elapsed, 3),
        }
    )
    return row


def _git_info() -> Tuple[str, bool]:
    try:
        commit = subprocess.check_output(  # noqa: S603,S607
            ["git", "rev-parse", "--short", "HEAD"],
            cwd=str(ROOT),
            stderr=subprocess.DEVNULL,
            text=True,
        ).strip()
    except Exception:
        return "unknown", False

    dirty = False
    try:
        status_out = subprocess.check_output(  # noqa: S603,S607
            ["git", "status", "--porcelain"],
            cwd=str(ROOT),
            stderr=subprocess.DEVNULL,
            text=True,
        )
        registered_logs = {c.log_file for c in GOLDEN_CASES}
        dirty_lines = []
        for raw_line in status_out.splitlines():
            if not raw_line.strip():
                continue
            if raw_line.startswith("?? battle_logs/"):
                fname = raw_line[len("?? battle_logs/") :].strip()
                if fname.endswith(".jsonl") and fname not in registered_logs:
                    continue
            dirty_lines.append(raw_line)
        dirty = bool(dirty_lines)
    except Exception:
        dirty = False

    label = f"{commit}-dirty" if dirty else commit
    return label, dirty


def _format_pct(val: Optional[float]) -> str:
    if val is None:
        return "-"
    return f"{val * 100.0:.6f}%"


def _format_grants(row: Dict[str, Any]) -> str:
    if row.get("status") in _NON_EXEC_STATUSES:
        return "-"
    parts: List[str] = []
    if row.get("sp_granted", 0):
        parts.append(f"sp={row['sp_granted']}")
    if abs(row.get("ult_energy_granted", 0.0)) > 1e-9:
        parts.append(f"en={row['ult_energy_granted']:.1f}")
    if abs(row.get("memoria_granted", 0.0)) > 1e-9:
        parts.append(f"mem={row['memoria_granted']:.1f}")
    if row.get("presence_grants", 0):
        parts.append(f"pr={row['presence_grants']}")
    if row.get("forced_or_failed", 0):
        parts.append(f"fail={row['forced_or_failed']}")
    return ",".join(parts) if parts else "ok"


def _compare_with_baseline(
    row: Dict[str, Any],
    base: Optional[Dict[str, Any]],
) -> Tuple[str, List[str]]:
    """返回 (diff_badge, 变更明细列表)。badge 为 '=' / 'REGRESS' / 'IMPROVE' / 'CHANGED' / 'NEW'。"""
    if base is None:
        return "NEW", ["not in baseline"]

    changes: List[str] = []
    regressed = False
    improved = False

    cur_status = row.get("status")
    base_status = base.get("status")
    if cur_status != base_status:
        changes.append(f"status {base_status} -> {cur_status}")
        if cur_status != "PASS":
            regressed = True
        elif base_status != "PASS":
            improved = True

    if cur_status in _NON_EXEC_STATUSES or base_status in _NON_EXEC_STATUSES:
        return ("REGRESS" if regressed else ("IMPROVE" if improved else "CHANGED")), changes

    # 限额与断言开关变化比对（放宽限额或关闭断言视为 REGRESS）
    for limit_field in ("turn_limit", "total_limit", "dot_limit"):
        if limit_field not in base:
            continue
        cv = row.get(limit_field)
        bv = base.get(limit_field)
        if cv == bv:
            continue
        if bv is not None and cv is None:
            changes.append(f"{limit_field} {bv:g} -> None")
            regressed = True
        elif bv is None and cv is not None:
            changes.append(f"{limit_field} None -> {cv:g}")
            improved = True
        elif cv is not None and bv is not None and abs(float(cv) - float(bv)) > 1e-12:
            changes.append(f"{limit_field} {float(bv):g} -> {float(cv):g}")
            if float(cv) > float(bv):
                regressed = True
            else:
                improved = True

    for flag_field in ("check_total", "check_dot", "require_dot_diffs", "check_ult_energy"):
        if flag_field not in base:
            continue
        cv = bool(row.get(flag_field))
        bv = bool(base.get(flag_field))
        if cv != bv:
            changes.append(f"{flag_field} {bv} -> {cv}")
            if bv and not cv:
                regressed = True
            elif cv and not bv:
                improved = True

    # GT 总伤解析哨兵（防止 GT 解析漂移但相对误差比值不变）
    if "golden_total_damage" in row and "golden_total_damage" in base:
        cur_gt = float(row["golden_total_damage"])
        base_gt = float(base["golden_total_damage"])
        if abs(cur_gt - base_gt) >= 0.5:
            changes.append(f"golden_total_damage {base_gt:.2f} -> {cur_gt:.2f}")
            regressed = True

    # Exact integer / structural counters
    for field_name in (
        "turn_matched",
        "turn_total",
        "ult_matched",
        "ult_total",
        "hit_mismatches",
        "sp_granted",
        "presence_grants",
        "forced_or_failed",
    ):
        cv = row.get(field_name)
        bv = base.get(field_name)
        if cv != bv:
            changes.append(f"{field_name} {bv} -> {cv}")
            if field_name in ("hit_mismatches", "sp_granted", "presence_grants", "forced_or_failed"):
                if (cv or 0) > (bv or 0):
                    regressed = True
                else:
                    improved = True
            elif field_name in ("turn_matched", "ult_matched"):
                if (cv or 0) < (bv or 0):
                    regressed = True
                else:
                    improved = True

    # Float grant counters (any increase vs baseline is a regression)
    for field_name in ("ult_energy_granted", "memoria_granted"):
        cv = float(row.get(field_name, 0.0))
        bv = float(base.get(field_name, 0.0))
        if abs(cv - bv) > 1e-6:
            changes.append(f"{field_name} {bv:.2f} -> {cv:.2f}")
            if cv > bv + 1e-6:
                regressed = True
            elif cv + 1e-6 < bv:
                improved = True

    # Float error metrics (eps = max(1e-9, limit * 1e-3) 避免跨机器/构建末位浮点抖动误报)
    turn_limit = float(row.get("turn_limit") or 1e-6)
    total_limit = float(row.get("total_limit") or turn_limit)
    dot_limit = float(row.get("dot_limit") or turn_limit)
    metric_specs = (
        ("total_err", total_limit),
        ("max_turn_err", turn_limit),
        ("max_dot_err", dot_limit),
    )
    for field_name, metric_limit in metric_specs:
        if field_name == "max_dot_err" and not row.get("check_dot"):
            continue
        err_eps = max(1e-9, metric_limit * 1e-3)
        cv = float(row.get(field_name, 0.0))
        bv = float(base.get(field_name, 0.0))
        if abs(cv - bv) > err_eps:
            changes.append(f"{field_name} {_format_pct(bv)} -> {_format_pct(cv)}")
            if cv > bv + err_eps:
                regressed = True
            elif cv + err_eps < bv:
                improved = True

    if not changes:
        return "=", []
    if regressed:
        return "REGRESS", changes
    if improved:
        return "IMPROVE", changes
    return "CHANGED", changes


def _load_baseline(path: pathlib.Path) -> Optional[Dict[str, Any]]:
    if not path.exists():
        return None
    with path.open("r", encoding="utf-8") as f:
        doc = json.load(f)
    version = doc.get("schema_version")
    if version != BASELINE_SCHEMA_VERSION:
        print(
            f"[WARN] 基线 schema_version={version} 与当前 {BASELINE_SCHEMA_VERSION} 不一致，"
            f"限额/断言开关对比可能被跳过；建议提交后在干净工作区执行 --update-baseline 刷新。",
            file=sys.stderr,
        )
    return doc


def _write_json_atomic(path: pathlib.Path, payload: Dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp", dir=str(path.parent))
    tmp_path = pathlib.Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8", newline="\n") as f:
            json.dump(payload, f, ensure_ascii=False, indent=2)
            f.write("\n")
            f.flush()
            os.fsync(f.fileno())
        os.replace(str(tmp_path), str(path))
    except BaseException:
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            pass
        raise


def _save_baseline(path: pathlib.Path, rows: Sequence[Dict[str, Any]]) -> Tuple[str, bool]:
    git_commit, git_dirty = _git_info()
    if git_dirty:
        print(
            "[WARN] 当前工作区存在未提交改动，基线将记录为 <commit>-dirty；"
            "建议提交后在干净工作区重刷基线。",
            file=sys.stderr,
        )
    cases_map: Dict[str, Any] = {}
    for r in rows:
        entry = dict(r)
        entry.pop("elapsed_s", None)
        entry.pop("failure_reasons", None)
        cases_map[r["key"]] = entry
    payload = {
        "schema_version": BASELINE_SCHEMA_VERSION,
        "git_commit": git_commit,
        "git_dirty": git_dirty,
        "updated_at": datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds"),
        "suite_count": len({r["suite"] for r in rows}),
        "log_count": len(rows),
        "cases": cases_map,
    }
    _write_json_atomic(path, payload)
    return git_commit, git_dirty


def _find_unregistered_logs() -> List[str]:
    registered = {c.log_file for c in GOLDEN_CASES}
    if not BATTLE_LOGS_DIR.exists():
        return []
    found = sorted(p.name for p in BATTLE_LOGS_DIR.glob("battle_*.jsonl"))
    return [name for name in found if name not in registered]


def _render_table(rows: Sequence[Dict[str, Any]], headers: Sequence[str], alignments: Sequence[str]) -> str:
    widths = [len(h) for h in headers]
    str_rows: List[List[str]] = []
    for r in rows:
        cells = [str(r[h]) for h in headers]
        for i, c in enumerate(cells):
            if len(c) > widths[i]:
                widths[i] = len(c)
        str_rows.append(cells)

    def fmt_line(cells: Sequence[str]) -> str:
        parts = []
        for c, w, align in zip(cells, widths, alignments):
            parts.append(c.rjust(w) if align == "r" else c.ljust(w))
        return " | ".join(parts)

    sep = "-+-".join("-" * w for w in widths)
    lines = [fmt_line(headers), sep]
    lines.extend(fmt_line(c) for c in str_rows)
    return "\n".join(lines)


def _run_serial(
    payloads: Sequence[Tuple[GoldenCase, Optional[float]]],
) -> Dict[str, Dict[str, Any]]:
    _init_worker()
    results: Dict[str, Dict[str, Any]] = {}
    for payload in payloads:
        res = _run_single_case(payload)
        results[res["key"]] = res
    return results


def _terminate_pool_workers(pool: concurrent.futures.ProcessPoolExecutor) -> None:
    """超时后强杀 worker 进程。

    ProcessPoolExecutor 没有公开的 terminate API，且 Future.cancel() 只能取消尚未启动的
    任务、无法打断正在挂起的模拟；这里直接终止 ``_processes`` 中的子进程（CPython 3.9+
    的私有属性），随后 shutdown 会走 BrokenProcessPool 的清理路径。
    """
    processes = getattr(pool, "_processes", None)
    if not isinstance(processes, dict):
        return
    for proc in list(processes.values()):
        try:
            proc.terminate()
        except Exception:
            pass


def _run_parallel(
    payloads: Sequence[Tuple[GoldenCase, Optional[float]]],
    workers: int,
    case_timeout: float,
) -> Dict[str, Dict[str, Any]]:
    results: Dict[str, Dict[str, Any]] = {}
    pool = concurrent.futures.ProcessPoolExecutor(
        max_workers=workers,
        initializer=_init_worker,
    )
    timed_out = False
    try:
        future_to_case: Dict[concurrent.futures.Future[Dict[str, Any]], GoldenCase] = {}
        for payload in payloads:
            case = payload[0]
            fut = pool.submit(_run_single_case, payload)
            future_to_case[fut] = case

        pending: Set[concurrent.futures.Future[Dict[str, Any]]] = set(future_to_case.keys())
        wait_timeout = case_timeout if case_timeout > 0 else None
        t_last_progress = time.perf_counter()

        while pending:
            done, pending = concurrent.futures.wait(
                pending,
                timeout=wait_timeout,
                return_when=concurrent.futures.FIRST_COMPLETED,
            )
            if not done:
                timed_out = True
                elapsed = time.perf_counter() - t_last_progress
                print(
                    f"[WARN] 并行阶段 {case_timeout:.1f}s 无进展，"
                    f"终止剩余 {len(pending)} 个用例并强杀 worker 进程。",
                    file=sys.stderr,
                )
                for fut in pending:
                    case = future_to_case[fut]
                    if fut.done():
                        try:
                            results[case.key] = fut.result()
                        except BrokenProcessPool:
                            raise
                        except Exception as exc:
                            results[case.key] = _make_error_row(
                                case, "CRASH", f"{type(exc).__name__}: {exc}", 0.0
                            )
                        continue
                    fut.cancel()
                    results[case.key] = _make_error_row(
                        case,
                        "TIMEOUT",
                        f"Timed out after {case_timeout:.1f}s without progress",
                        elapsed,
                    )
                break
            t_last_progress = time.perf_counter()
            for fut in done:
                case = future_to_case[fut]
                try:
                    res = fut.result()
                except BrokenProcessPool:
                    raise
                except Exception as exc:
                    res = _make_error_row(case, "CRASH", f"{type(exc).__name__}: {exc}", 0.0)
                results[case.key] = res
    finally:
        if timed_out:
            _terminate_pool_workers(pool)
        try:
            pool.shutdown(wait=True, cancel_futures=timed_out)
        except Exception:
            # 强杀 worker 后 manager 线程可能抛出 BrokenProcessPool，此处只负责清理。
            pass
    return results


def main(argv: Optional[Sequence[str]] = None) -> int:
    if hasattr(sys.stdout, "reconfigure"):
        try:
            sys.stdout.reconfigure(encoding="utf-8")
        except Exception:
            pass

    parser = argparse.ArgumentParser(description="全量实机日志回归矩阵与基线比对工具")
    parser.add_argument(
        "--filter",
        action="append",
        default=[],
        help="按 suite / stage_id / log 文件名子串过滤（可重复传入）",
    )
    parser.add_argument(
        "-j",
        "--workers",
        type=int,
        default=0,
        help="并行进程数（默认自动 min(cpu_count, 8)；传 1 等同 --serial）",
    )
    parser.add_argument("--serial", action="store_true", help="单进程串行执行")
    parser.add_argument(
        "--timeout",
        type=float,
        default=300.0,
        help="并行模式单阶段无进展超时秒数（默认 300s，传 0 禁用）",
    )
    parser.add_argument("--av-budget", type=float, default=None, help="可选 AV 截断上限（仅用于快速冒烟，自动跳过基线比对）")
    parser.add_argument(
        "--baseline",
        type=pathlib.Path,
        default=DEFAULT_BASELINE_PATH,
        help=f"基线 JSON 路径（默认: {DEFAULT_BASELINE_PATH.relative_to(ROOT)}）",
    )
    parser.add_argument("--no-baseline", action="store_true", help="跳过与基线比对")
    parser.add_argument("--update-baseline", action="store_true", help="将本次全量结果写入基线文件")
    parser.add_argument("--force", action="store_true", help="与 --update-baseline 连用，允许在存在非 PASS 条目时强制覆盖基线")
    parser.add_argument("--only-diff", action="store_true", help="表格仅显示失败或相对基线有变化的条目")
    parser.add_argument("--json", type=pathlib.Path, default=None, help="将本次完整结果另存为 JSON")
    args = parser.parse_args(argv)

    selected: List[GoldenCase] = list(GOLDEN_CASES)
    if args.filter:
        needles = [f.lower() for f in args.filter]
        selected = [
            c
            for c in selected
            if any(
                n in c.suite.lower() or n in str(c.stage_id) or n in c.log_file.lower()
                for n in needles
            )
        ]
        if not selected:
            print(f"未匹配到任何回归用例: filter={args.filter}", file=sys.stderr)
            return 2

    if args.update_baseline and (args.filter or args.av_budget is not None):
        print("错误: --update-baseline 必须在无 --filter 且无 --av-budget 的全量运行下使用。", file=sys.stderr)
        return 2

    skip_baseline = args.no_baseline
    if args.av_budget is not None and not skip_baseline:
        skip_baseline = True
        print(f"[INFO] 已启用 --av-budget={args.av_budget}，自动跳过与全量基线的比对。", file=sys.stderr)

    # 主进程预先确保磁盘索引就绪，避免多进程首次并发构建 .cache/vm_ability_index_v1*.pkl
    from simulator.vm.loader import GameDataLoader

    GameDataLoader().ensure_ability_index()

    t_all = time.perf_counter()
    workers = 1 if args.serial else (args.workers if args.workers > 0 else min(os.cpu_count() or 4, 8, len(selected)))

    def _log_size(c: GoldenCase) -> int:
        p = BATTLE_LOGS_DIR / c.log_file
        try:
            return p.stat().st_size
        except OSError:
            return 0

    dispatch_order = sorted(selected, key=_log_size, reverse=True) if workers > 1 else selected
    payloads = [(c, args.av_budget) for c in dispatch_order]

    if workers <= 1:
        results_by_key = _run_serial(payloads)
    else:
        try:
            results_by_key = _run_parallel(
                payloads,
                workers=workers,
                case_timeout=args.timeout,
            )
        except (OSError, BrokenProcessPool) as exc:
            print(
                f"[WARN] 多进程池不可用或已崩溃 ({type(exc).__name__}: {exc})，"
                f"自动回退 --serial 串行执行。",
                file=sys.stderr,
            )
            workers = 1
            results_by_key = _run_serial(
                [(c, args.av_budget) for c in selected],
            )

    case_by_key = {c.key: c for c in selected}
    rows = [results_by_key[c.key] for c in selected]
    wall_s = time.perf_counter() - t_all

    baseline_doc = None if skip_baseline else _load_baseline(args.baseline)
    baseline_cases: Dict[str, Any] = (baseline_doc or {}).get("cases", {}) if baseline_doc else {}

    table_rows: List[Dict[str, str]] = []
    regressions: List[Tuple[Dict[str, Any], List[str]]] = []
    changes_all: List[Tuple[Dict[str, Any], str, List[str]]] = []
    failed_rows: List[Dict[str, Any]] = []

    for r in rows:
        if r["status"] != "PASS":
            failed_rows.append(r)

        if baseline_doc is not None:
            badge, diff_items = _compare_with_baseline(r, baseline_cases.get(r["key"]))
        else:
            badge, diff_items = "", []

        if badge == "REGRESS":
            regressions.append((r, diff_items))
        if badge and badge != "=":
            changes_all.append((r, badge, diff_items))

        if args.only_diff and r["status"] == "PASS" and badge in ("", "="):
            continue

        if r["status"] in _NON_EXEC_STATUSES:
            status_col = f"{r['status']} [{badge}]" if badge else r["status"]
            table_rows.append(
                {
                    "Suite": r["suite"],
                    "Stage": str(r["stage_id"]),
                    "Log": r["log_tag"],
                    "total_err": "-",
                    "max_turn_err": "-",
                    "turn": "-",
                    "ult": "-",
                    "hits": "-",
                    "grants": "-",
                    "time": f"{r['elapsed_s']:.1f}s",
                    "Status": status_col,
                }
            )
        else:
            max_turn_str = _format_pct(r["max_turn_err"])
            if r["max_turn_err"] >= r["turn_limit"] and r.get("worst_turn_av") is not None:
                max_turn_str += f" @{r['worst_turn_av']:.2f}"
            status_col = r["status"]
            dot_limit = r.get("dot_limit")
            if dot_limit is not None and r.get("max_dot_err", 0.0) >= dot_limit:
                status_col += f"(dot={_format_pct(r['max_dot_err'])})"
            if badge and badge != "=":
                status_col += f" [{badge}]"
            elif badge == "=":
                status_col += " [=]"
            table_rows.append(
                {
                    "Suite": r["suite"],
                    "Stage": str(r["stage_id"]),
                    "Log": r["log_tag"],
                    "total_err": _format_pct(r["total_err"]),
                    "max_turn_err": max_turn_str,
                    "turn": f"{r['turn_matched']}/{r['turn_total']}",
                    "ult": f"{r['ult_matched']}/{r['ult_total']}",
                    "hits": str(r["hit_mismatches"]),
                    "grants": _format_grants(r),
                    "time": f"{r['elapsed_s']:.1f}s",
                    "Status": status_col,
                }
            )

    headers = ["Suite", "Stage", "Log", "total_err", "max_turn_err", "turn", "ult", "hits", "grants", "time", "Status"]
    aligns = ["l", "r", "l", "r", "r", "r", "r", "r", "l", "r", "l"]

    suite_count = len({r["suite"] for r in rows})
    pass_count = sum(1 for r in rows if r["status"] == "PASS")
    print(
        f"=== Battle Log Regression Matrix ({pass_count}/{len(rows)} logs PASS, "
        f"{suite_count} suites, workers={workers}, wall={wall_s:.2f}s) ==="
    )
    if table_rows:
        print(_render_table(table_rows, headers, aligns))
    else:
        print("(No diffs or failures to display)")

    if baseline_doc is not None:
        base_commit = baseline_doc.get("git_commit", "?")
        base_time = baseline_doc.get("updated_at", "?")
        rel_base = args.baseline.relative_to(ROOT) if args.baseline.is_relative_to(ROOT) else args.baseline
        print(
            f"\nBaseline ({rel_base}, commit={base_commit}, updated={base_time}): "
            f"{len(regressions)} regressions, {len(changes_all)} changed rows."
        )
        for r, badge, diff_items in changes_all:
            diff_text = "; ".join(diff_items)
            print(f"  [{badge}] {r['key']}: {diff_text}")
    elif not skip_baseline:
        print(f"\nBaseline not found at {args.baseline}. Run with --update-baseline to record baseline.")

    if failed_rows:
        print("\nFailures / Quick Triage:")
        for r in failed_rows:
            if r["status"] in _NON_EXEC_STATUSES:
                print(f"  - {r['key']} ({r['status']}): {r.get('error', '')}")
            else:
                case = case_by_key[r["key"]]
                loadout_arg = f" --loadouts {case.loadouts_cli}" if case.loadouts_cli else ""
                av = r.get("first_bad_av")
                if av is not None:
                    hint = (
                        f"python scripts/diff_log_turn.py battle_logs/{r['log_file']}{loadout_arg} "
                        f"--av {av:.2f} --av-budget {av + 1.0:.2f} --timeline --summary"
                    )
                else:
                    hint = f"python scripts/diff_log_turn.py battle_logs/{r['log_file']}{loadout_arg} --summary"
                reasons_str = ", ".join(r.get("failure_reasons") or [])
                suffix = f"  # {reasons_str}" if reasons_str else ""
                print(f"  - {r['key']}: {hint}{suffix}")

    unregistered = _find_unregistered_logs()
    if unregistered:
        print(f"\n[WARN] Unregistered logs in battle_logs/: {', '.join(unregistered)}")

    if args.json is not None:
        git_commit, git_dirty = _git_info()
        _write_json_atomic(
            args.json,
            {
                "git_commit": git_commit,
                "git_dirty": git_dirty,
                "wall_s": round(wall_s, 3),
                "rows": rows,
            },
        )
        print(f"\nWrote run JSON to {args.json}")

    if args.update_baseline:
        bad = [r for r in rows if r["status"] != "PASS"]
        if bad and not args.force:
            print(f"错误: {len(bad)} 条非 PASS，拒绝刷新基线（可用 --force 覆盖）", file=sys.stderr)
            return 2
        git_commit, _ = _save_baseline(args.baseline, rows)
        rel = args.baseline.relative_to(ROOT) if args.baseline.is_relative_to(ROOT) else args.baseline
        print(f"\nUpdated baseline: {rel} ({len(rows)} logs, commit={git_commit})")

    return 0 if (not failed_rows and not regressions) else 1


if __name__ == "__main__":
    raise SystemExit(main())
