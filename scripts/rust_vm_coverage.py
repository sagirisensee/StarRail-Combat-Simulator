# coding: utf-8
"""Rust 内核 VM 节点覆盖审计：以 Python 内核已实现的算子集合为基准，反查 Rust 缺口。

Python 侧已有 `simulator.vm.audit_vm_coverage`，但 Rust 内核一直缺少等价工具：
每次只有等某个 golden case 跑歪，才回头翻 `executor.rs` 猜“到底哪个节点没实现”。

本工具纯静态、不编译 Rust、不启动模拟器，回答一个问题：
**Python 能跑、Rust 却没点名实现的算子有哪些？按官方配置引用热度排序。**

数据来源（全部为项目既有单一事实源，不新增口径）：
1. Python 已实现算子：复用 `audit_vm_coverage.extract_executor_supported_types`
   （AST 解析 `executor.py` / `ops/*.py` 的 dispatch 分支），分为 Task 与 Predicate；
2. Rust 已点名算子：扫描 `rust/hsr_kernel/src/**/*.rs` 中的
   `RPG.GameCore.*` 与 8 位以上全大写混淆名（如 `JDOLDFECMPL`）字面量；
3. 引用热度：统计官方配置中 `"$type": "RPG.GameCore.X"` 出现的配置文件数。

用法：
    python scripts/rust_vm_coverage.py                  # Top 30 缺口
    python scripts/rust_vm_coverage.py --top 60
    python scripts/rust_vm_coverage.py --grep Modifier   # 只看含关键字的
    python scripts/rust_vm_coverage.py --tasks-only
    python scripts/rust_vm_coverage.py --write-md .agent-tmp/parity-recon/rust_vm_coverage.md
    python scripts/rust_vm_coverage.py --no-cache        # 忽略磁盘索引重建
"""

from __future__ import annotations

import argparse
import json
import pathlib
import re
import sys
from typing import Dict, List, Optional, Set, Tuple

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

DEFAULT_CONFIG_ROOT = REPO_ROOT / "data" / "TurnBasedGameData" / "Config"
DEFAULT_RUST_ROOT = REPO_ROOT / "rust"
DEFAULT_EXECUTOR = REPO_ROOT / "simulator" / "vm" / "executor.py"
DEFAULT_CACHE = REPO_ROOT / ".agent-tmp" / "parity-recon" / "rust_vm_coverage_heat.json"

DEFAULT_SUBDIRS: Tuple[str, ...] = (
    "ConfigAbility",
    "ConfigGlobalModifier",
    "ConfigGlobalTaskListTemplate",
    "ConfigSummonUnit",
    "ConfigAI",
)

# 只统计作为调度键出现的 `$type`，避免把 AttackData 之类数据块类型名误算成任务。
TYPE_TOKEN = re.compile(r'"\$type"\s*:\s*"RPG\.GameCore\.([A-Za-z_][A-Za-z0-9_]*)"')
RUST_GAMECORE = re.compile(r"RPG\.GameCore\.([A-Za-z_][A-Za-z0-9_]*)")
RUST_OBFUSCATED = re.compile(r'"([A-Z][A-Z0-9_]{7,})"')
CACHE_VERSION = 3


# --------------------------------------------------------------------------- #
# Python 侧：已实现算子集合
# --------------------------------------------------------------------------- #
def python_supported(executor: pathlib.Path) -> Tuple[Set[str], Set[str]]:
    """返回 (tasks, predicates)。直接复用 audit_vm_coverage 的 AST 提取。"""
    from simulator.vm.audit_vm_coverage import extract_executor_supported_types

    tasks, predicates = extract_executor_supported_types(executor)
    return set(tasks), set(predicates)


def _strip(name: str) -> str:
    return name.rsplit(".", 1)[-1]


# --------------------------------------------------------------------------- #
# Rust 侧：已点名算子集合
# --------------------------------------------------------------------------- #
def rust_named(root: pathlib.Path) -> Set[str]:
    names: Set[str] = set()
    for p in root.rglob("*.rs"):
        try:
            text = p.read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        names.update(RUST_GAMECORE.findall(text))
        names.update(RUST_OBFUSCATED.findall(text))
    return names


def rust_corpus(root: pathlib.Path) -> str:
    """把所有 Rust 源码拼成一份语料，用于区分“完全无痕迹”和“疑似换了名字实现”。"""
    chunks: List[str] = []
    for p in root.rglob("*.rs"):
        try:
            chunks.append(p.read_text(encoding="utf-8", errors="replace"))
        except OSError:
            continue
    return "\n".join(chunks)


# --------------------------------------------------------------------------- #
# 热度：官方配置引用数
# --------------------------------------------------------------------------- #
def _subdir_stamp(base: pathlib.Path) -> float:
    return round(max((p.stat().st_mtime for p in base.rglob("*.json")), default=0.0), 3)


def scan_heat(config_root: pathlib.Path, subdirs: Tuple[str, ...]) -> Dict[str, int]:
    counts: Dict[str, int] = {}
    for sub in subdirs:
        base = config_root / sub
        if not base.is_dir():
            print(f"[warn] 缺少配置目录，已跳过: {base}", file=sys.stderr)
            continue
        for p in base.rglob("*.json"):
            try:
                text = p.read_text(encoding="utf-8", errors="replace")
            except OSError as exc:
                print(f"[warn] 读取失败 {p}: {exc}", file=sys.stderr)
                continue
            for name in set(TYPE_TOKEN.findall(text)):
                counts[name] = counts.get(name, 0) + 1
    return counts


def load_cache(path: pathlib.Path, fingerprint: Dict[str, float]) -> Optional[Dict[str, int]]:
    if not path.is_file():
        return None
    try:
        blob = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    if blob.get("fingerprint") != fingerprint:
        return None
    counts = blob.get("counts")
    return counts if isinstance(counts, dict) else None


def save_cache(path: pathlib.Path, fingerprint: Dict[str, float], counts: Dict[str, int]) -> None:
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(
            json.dumps({"fingerprint": fingerprint, "counts": counts}, ensure_ascii=False),
            encoding="utf-8",
        )
    except OSError as exc:  # 缓存只是加速
        print(f"[warn] 写入缓存失败: {exc}", file=sys.stderr)


# --------------------------------------------------------------------------- #
# 报告
# --------------------------------------------------------------------------- #
def _rows(missing: Set[str], heat: Dict[str, int]) -> List[Tuple[str, int]]:
    rows = [(n, heat.get(n, 0)) for n in missing]
    rows.sort(key=lambda kv: (-kv[1], kv[0]))
    return rows


def render_md(
    py_tasks: Set[str],
    py_preds: Set[str],
    rs_named: Set[str],
    miss_tasks: Set[str],
    miss_preds: Set[str],
    heat: Dict[str, int],
    top: int,
    corpus: str = "",
) -> str:
    task_rows = _rows(miss_tasks, heat)[:top]
    pred_rows = _rows(miss_preds, heat)[:top]
    hot = sum(heat.get(n, 0) for n in miss_tasks | miss_preds)
    allhot = sum(heat.values())
    lines = [
        "# Rust 内核 VM 算子覆盖审计",
        "",
        "基准：Python 内核已实现算子（`simulator/vm/executor.py` + `ops/*.py` AST 提取）。",
        "",
        "| 项 | 数量 |",
        "|---|---:|",
        f"| Python 已实现 Task | {len(py_tasks)} |",
        f"| Python 已实现 Predicate | {len(py_preds)} |",
        f"| Rust 已点名算子（含混淆名） | {len(rs_named)} |",
        f"| **Rust 缺口 Task** | **{len(miss_tasks)}** |",
        f"| **Rust 缺口 Predicate** | **{len(miss_preds)}** |",
        f"| 缺口引用权重 | {100.0 * hot / max(allhot, 1):.1f}%（{hot}/{allhot}） |",
        "",
        "> Rust 中未实现节点当前多数会静默 no-op（`Ok(())`），因此本表每一行都是"
        "“可能少做一步而不报错”的候选；确认以 `scripts/rust_parity_matrix.py` "
        "的未处理节点遥测为准。",
        "",
        "## 缺口 Task（按引用热度降序）",
        "",
        "| # | 节点 | 引用文件数 | 痕迹 |",
        "|---:|---|---:|---|",
    ]
    for i, (n, c) in enumerate(task_rows, 1):
        mark = "◐ 疑似" if n in corpus else "✗ 无"
        lines.append(f"| {i} | `{n}` | {c} | {mark} |")
    lines += [
        "",
        "## 缺口 Predicate（按引用热度降序）",
        "",
        "| # | 节点 | 引用文件数 | 痕迹 |",
        "|---:|---|---:|---|",
    ]
    for i, (n, c) in enumerate(pred_rows, 1):
        mark = "◐ 疑似" if n in corpus else "✗ 无"
        lines.append(f"| {i} | `{n}` | {c} | {mark} |")
    return "\n".join(lines) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description="Rust kernel VM operator coverage audit")
    parser.add_argument("--config-root", type=pathlib.Path, default=DEFAULT_CONFIG_ROOT)
    parser.add_argument("--rust-root", type=pathlib.Path, default=DEFAULT_RUST_ROOT)
    parser.add_argument("--executor", type=pathlib.Path, default=DEFAULT_EXECUTOR)
    parser.add_argument("--subdir", action="append", dest="subdirs", metavar="DIR")
    parser.add_argument("--top", type=int, default=30, help="每类展示条目数，默认 30")
    parser.add_argument("--min-refs", type=int, default=1, help="仅显示引用数 ≥ N")
    parser.add_argument("--grep", type=str, default=None, help="仅保留名称含该子串")
    parser.add_argument("--tasks-only", action="store_true")
    parser.add_argument("--preds-only", action="store_true")
    parser.add_argument("--write-md", type=pathlib.Path, default=None)
    parser.add_argument("--json", type=pathlib.Path, default=None)
    parser.add_argument("--no-cache", action="store_true")
    args = parser.parse_args()

    subdirs: Tuple[str, ...] = tuple(args.subdirs) if args.subdirs else DEFAULT_SUBDIRS
    if not args.executor.is_file():
        print(f"找不到 executor.py: {args.executor}", file=sys.stderr)
        return 2
    if not args.rust_root.is_dir():
        print(f"Rust 根目录不存在: {args.rust_root}", file=sys.stderr)
        return 2

    py_tasks, py_preds = python_supported(args.executor)
    py_tasks = {_strip(n) for n in py_tasks}
    py_preds = {_strip(n) for n in py_preds}
    rs_named = rust_named(args.rust_root)
    corpus = rust_corpus(args.rust_root)

    miss_tasks = py_tasks - rs_named
    miss_preds = py_preds - rs_named

    heat: Dict[str, int] = {}
    if args.config_root.is_dir():
        fingerprint = {"__v": CACHE_VERSION}
        for sub in subdirs:
            base = args.config_root / sub
            fingerprint[sub] = _subdir_stamp(base) if base.is_dir() else 0.0
        cached = None if args.no_cache else load_cache(DEFAULT_CACHE, fingerprint)
        if cached is None:
            cached = scan_heat(args.config_root, subdirs)
            save_cache(DEFAULT_CACHE, fingerprint, cached)
        heat = cached
    else:
        print(f"[warn] 配置根目录不存在，跳过热度统计: {args.config_root}", file=sys.stderr)

    hot = sum(heat.get(n, 0) for n in miss_tasks | miss_preds)
    allhot = sum(heat.values())
    print(f"Python 已实现: Task {len(py_tasks)} / Predicate {len(py_preds)}")
    print(f"Rust 已点名: {len(rs_named)}")
    print(f"Rust 缺口: Task {len(miss_tasks)} / Predicate {len(miss_preds)}")
    if allhot:
        print(f"缺口引用权重: {100.0 * hot / allhot:.1f}% ({hot}/{allhot})")

    def dump(title: str, missing: Set[str]) -> None:
        rows = _rows(missing, heat)
        rows = [(n, c) for n, c in rows if c >= args.min_refs]
        if args.grep:
            rows = [(n, c) for n, c in rows if args.grep.lower() in n.lower()]
        if not rows:
            return
        print(f"\n{title}（共 {len(rows)} 项）")
        print(f"{'痕迹':<4}{'节点':<38}{'引用文件数':>10}")
        print("-" * 54)
        for n, c in rows[: args.top]:
            mark = "◐" if n in corpus else "✗"
            print(f"{mark:<4}{n:<38}{c:>10}")
        if len(rows) > args.top:
            print(f"... 使用 --top {len(rows)} 查看全部")
        print("◐=Rust 源码出现过同名标识符（疑似换了名字实现，需人工确认）  ✗=完全无痕迹")

    if not args.preds_only:
        dump("缺口 Task", miss_tasks)
    if not args.tasks_only:
        dump("缺口 Predicate", miss_preds)

    if args.write_md:
        args.write_md.parent.mkdir(parents=True, exist_ok=True)
        args.write_md.write_text(
            render_md(py_tasks, py_preds, rs_named, miss_tasks, miss_preds, heat, max(args.top, 120), corpus),
            encoding="utf-8",
        )
        print(f"\nMarkdown 报告: {args.write_md}")

    if args.json:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(
            json.dumps(
                {
                    "python_tasks": sorted(py_tasks),
                    "python_predicates": sorted(py_preds),
                    "rust_named": sorted(rs_named),
                    "missing_tasks": [{"name": n, "files": heat.get(n, 0)} for n in sorted(miss_tasks)],
                    "missing_predicates": [{"name": n, "files": heat.get(n, 0)} for n in sorted(miss_preds)],
                },
                ensure_ascii=False,
                indent=2,
            ),
            encoding="utf-8",
        )
        print(f"JSON 报告: {args.json}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
