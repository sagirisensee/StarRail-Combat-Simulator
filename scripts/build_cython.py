# coding: utf-8
"""将高频微内核与 VM 热点模块局部编译为 CPython 原生扩展 (.pyd / .so)。

用法示例：
    python scripts/build_cython.py                        # 编译全部 13 个核心热点模块
    python scripts/build_cython.py --modules expr,target_alias
    python scripts/build_cython.py --status               # 检查各模块当前加载的是原生扩展还是纯 Python
    python scripts/build_cython.py --clean                # 清理已编译扩展与 build/cython 中间产物
"""
from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import sysconfig
import time
from typing import Dict, List, Optional, Sequence, Tuple


ROOT = Path(__file__).resolve().parent.parent
BUILD_DIR = ROOT / "build" / "cython"

# 按 cProfile 热点 tottime 排序的核心热路径模块清单（共 13 个，覆盖 ~85% 纯 Python 耗时）
HOT_MODULES: Tuple[str, ...] = (
    "simulator/vm/expr.py",
    "simulator/vm/target_alias.py",
    "simulator/vm/modifier_engine.py",
    "simulator/vm/executor.py",
    "simulator/vm/ops/predicates.py",
    "simulator/vm/runtime.py",
    "simulator/core.py",
    "simulator/vm/ops/dynamic_ops.py",
    "simulator/vm/ops/combat_ops.py",
    "simulator/vm/ops/modifier_ops.py",
    "simulator/status.py",
    "simulator/combat_port.py",
    "simulator/entity.py",
)

COMPILER_DIRECTIVES: Dict[str, object] = {
    "language_level": 3,
    "binding": True,
    # 保持纯 Python 签名动态兼容性（如 get_entity(name_or_id: str) 偶发接收 int/None）
    "annotation_typing": False,
    "boundscheck": False,
    "wraparound": True,
    "cdivision": False,
    "initializedcheck": False,
    "nonecheck": False,
    "embedsignature": False,
}


def _module_dotted_name(rel_py: Path) -> str:
    return ".".join(rel_py.with_suffix("").parts)


def _select_modules(modules_arg: Optional[str]) -> List[Path]:
    if not modules_arg:
        return [Path(p) for p in HOT_MODULES]
    tokens = [t.strip().replace("\\", "/") for t in modules_arg.split(",") if t.strip()]
    available = [Path(p) for p in HOT_MODULES]
    selected: List[Path] = []
    seen: set[Path] = set()
    for tok in tokens:
        matched = [
            p
            for p in available
            if tok == p.stem
            or tok == _module_dotted_name(p)
            or tok == p.as_posix()
            or p.as_posix().endswith(f"/{tok}")
        ]
        if not matched:
            known = ", ".join(p.stem for p in available)
            raise ValueError(f"未知热点模块筛选条件: {tok!r}（可选: {known}）")
        for m in matched:
            if m not in seen:
                seen.add(m)
                selected.append(m)
    return selected


def _resolve_compiler(preference: str) -> str:
    pref = preference.lower()
    if pref != "auto":
        return pref
    if shutil.which("cl"):
        return "msvc"
    if sys.platform == "win32" and importlib.util.find_spec("ziglang") is not None:
        return "zig"
    if shutil.which("gcc"):
        return "gcc"
    if shutil.which("clang"):
        return "clang"
    if importlib.util.find_spec("ziglang") is not None:
        return "zig"
    raise RuntimeError(
        "未检测到可用 C 编译器。请安装 ziglang (`python -m pip install ziglang`) "
        "或配置 MSVC Build Tools / gcc / clang。"
    )


def _find_python_link_libs() -> List[Path]:
    ver = f"{sys.version_info.major}{sys.version_info.minor}"
    base = Path(str(sysconfig.get_config_var("base") or sys.base_prefix))
    candidates: List[Path] = []
    if sys.platform == "win32":
        lib_file = base / "libs" / f"python{ver}.lib"
        dll_file = base / f"python{ver}.dll"
        if lib_file.exists():
            candidates.append(lib_file)
        if dll_file.exists():
            candidates.append(dll_file)
    else:
        libdir = Path(str(sysconfig.get_config_var("LIBDIR") or ""))
        ldlib = str(sysconfig.get_config_var("LDLIBRARY") or "")
        if ldlib and (libdir / ldlib).exists():
            candidates.append(libdir / ldlib)
    return candidates


def _cythonize_one(rel_py: Path) -> Path:
    try:
        from Cython.Compiler.Main import CompilationOptions, compile as cython_compile, default_options
    except ImportError as exc:
        raise RuntimeError("未安装 Cython，请先运行: python -m pip install cython") from exc

    src_path = ROOT / rel_py
    if not src_path.is_file():
        raise FileNotFoundError(f"源码文件不存在: {src_path}")

    out_c = BUILD_DIR / rel_py.with_suffix(".c")
    out_c.parent.mkdir(parents=True, exist_ok=True)
    mod_name = _module_dotted_name(rel_py)

    opts = CompilationOptions(
        default_options,
        output_file=str(out_c),
        include_path=[str(ROOT)],
        working_path=str(ROOT),
        language_level=3,
        compiler_directives=dict(COMPILER_DIRECTIVES),
        c_line_in_traceback=False,
        quiet=True,
    )
    res = cython_compile(str(src_path), options=opts, full_module_name=mod_name)
    if res.num_errors:
        raise RuntimeError(f"Cython 转译失败 ({rel_py}): {res.num_errors} errors")
    return out_c


def _compile_c_to_ext(
    rel_py: Path,
    c_file: Path,
    *,
    compiler: str,
    ext_suffix: str,
    include_dir: str,
    link_libs: Sequence[Path],
) -> Tuple[Path, float]:
    t0 = time.perf_counter()
    final_ext = (ROOT / rel_py).with_name(f"{rel_py.stem}{ext_suffix}")
    tmp_ext = BUILD_DIR / rel_py.with_name(f"{rel_py.stem}.tmp{ext_suffix}")
    tmp_ext.parent.mkdir(parents=True, exist_ok=True)
    if tmp_ext.exists():
        tmp_ext.unlink()

    if compiler == "zig":
        if sys.platform != "win32":
            cmd = [
                sys.executable,
                "-m",
                "ziglang",
                "cc",
                "-O3",
                "-fno-strict-aliasing",
                "-shared",
                "-fPIC",
                "-Wno-unused-function",
                "-Wno-deprecated-declarations",
                f"-I{include_dir}",
                str(c_file),
            ]
            if sys.platform == "darwin":
                cmd.extend(["-undefined", "dynamic_lookup"])
            cmd.extend(["-o", str(tmp_ext)])
            proc = subprocess.run(cmd, capture_output=True, text=True)
            if proc.returncode != 0:
                raise RuntimeError(f"zig cc 编译 {rel_py} 失败:\n{proc.stderr or proc.stdout}")
        else:
            if not link_libs:
                raise RuntimeError("Windows 下未找到 python312.lib / python312.dll 链接库")
            last_err = ""
            ok = False
            for lib_path in link_libs:
                cmd = [
                    sys.executable,
                    "-m",
                    "ziglang",
                    "cc",
                    "-target",
                    "x86_64-windows-gnu",
                    "-O3",
                    "-fno-strict-aliasing",
                    "-shared",
                    "-DMS_WIN64",
                    "-Wno-unused-function",
                    "-Wno-deprecated-declarations",
                    f"-I{include_dir}",
                    str(c_file),
                    str(lib_path),
                    "-o",
                    str(tmp_ext),
                ]
                proc = subprocess.run(cmd, capture_output=True, text=True)
                if proc.returncode == 0 and tmp_ext.is_file():
                    ok = True
                    break
                last_err = proc.stderr or proc.stdout
            if not ok:
                raise RuntimeError(f"zig cc 编译 {rel_py} 失败:\n{last_err}")
    elif compiler == "msvc":
        obj_file = tmp_ext.with_suffix(".obj")
        lib_dir = str(link_libs[0].parent) if link_libs else str(Path(sys.base_prefix) / "libs")
        cmd = [
            "cl",
            "/nologo",
            "/O2",
            "/MD",
            "/LD",
            "/W2",
            f"/I{include_dir}",
            str(c_file),
            f"/Fo{obj_file}",
            f"/Fe{tmp_ext}",
            "/link",
            f"/LIBPATH:{lib_dir}",
        ]
        proc = subprocess.run(cmd, capture_output=True, text=True)
        if proc.returncode != 0 or not tmp_ext.is_file():
            raise RuntimeError(f"MSVC 编译 {rel_py} 失败:\n{proc.stderr or proc.stdout}")
    elif compiler in ("gcc", "clang"):
        cmd = [
            compiler,
            "-O3",
            "-fno-strict-aliasing",
            "-shared",
            f"-I{include_dir}",
            str(c_file),
        ]
        if sys.platform == "win32":
            cmd.append("-DMS_WIN64")
            if link_libs:
                cmd.append(str(link_libs[0]))
        else:
            cmd.append("-fPIC")
            if sys.platform == "darwin":
                cmd.extend(["-undefined", "dynamic_lookup"])
        cmd.extend(["-o", str(tmp_ext)])
        proc = subprocess.run(cmd, capture_output=True, text=True)
        if proc.returncode != 0 or not tmp_ext.is_file():
            raise RuntimeError(f"{compiler} 编译 {rel_py} 失败:\n{proc.stderr or proc.stdout}")
    else:
        raise ValueError(f"不支持的编译器后端: {compiler}")

    try:
        if tmp_ext.drive.lower() == final_ext.drive.lower():
            os.replace(tmp_ext, final_ext)
        else:
            local_tmp = final_ext.with_suffix(".tmp_ext")
            shutil.copy2(tmp_ext, local_tmp)
            os.replace(local_tmp, final_ext)
            tmp_ext.unlink(missing_ok=True)
    except PermissionError as exc:
        raise RuntimeError(
            f"写入扩展文件被占用拒绝 ({final_ext})：可能有后端/Python 进程正在加载该 .pyd，请先停止后重试。"
        ) from exc

    return final_ext, time.perf_counter() - t0


def _clean(modules: Sequence[Path], ext_suffix: str) -> int:
    removed = 0
    for rel_py in modules:
        src_dir = (ROOT / rel_py).parent
        patterns = {f"{rel_py.stem}{ext_suffix}", f"{rel_py.stem}.pyd", f"{rel_py.stem}.so"}
        for pat in patterns:
            target = src_dir / pat
            if target.exists():
                target.unlink()
                print(f"[clean] removed {target.relative_to(ROOT)}")
                removed += 1
        for p in src_dir.glob(f"{rel_py.stem}.cp*-*.pyd"):
            p.unlink()
            print(f"[clean] removed {p.relative_to(ROOT)}")
            removed += 1
        for p in src_dir.glob(f"{rel_py.stem}.cpython-*.so"):
            p.unlink()
            print(f"[clean] removed {p.relative_to(ROOT)}")
            removed += 1
    if BUILD_DIR.exists():
        shutil.rmtree(BUILD_DIR, ignore_errors=True)
        print(f"[clean] removed {BUILD_DIR.relative_to(ROOT)}/")
    return removed


def _print_status(modules: Sequence[Path]) -> int:
    mod_names = [_module_dotted_name(m) for m in modules]
    probe_code = (
        "import importlib, json, sys; "
        f"sys.path.insert(0, {str(ROOT)!r}); "
        f"mods = {mod_names!r}; "
        "out = []; "
        "\nfor name in mods:\n"
        "    m = importlib.import_module(name)\n"
        "    f = getattr(m, '__file__', '')\n"
        "    out.append((name, f, f.endswith(('.pyd', '.so'))))\n"
        "print(json.dumps(out))"
    )
    proc = subprocess.run([sys.executable, "-c", probe_code], capture_output=True, text=True)
    if proc.returncode != 0:
        print(proc.stderr or proc.stdout, file=sys.stderr)
        return proc.returncode
    rows = json.loads(proc.stdout)
    compiled_cnt = 0
    for name, fpath, is_ext in rows:
        tag = "COMPILED" if is_ext else "PURE-PY "
        if is_ext:
            compiled_cnt += 1
        try:
            rel = str(Path(fpath).resolve().relative_to(ROOT))
        except Exception:
            rel = fpath
        print(f"  [{tag}] {name:<32s} -> {rel}")
    print(f"Summary: {compiled_cnt}/{len(rows)} modules loaded as native extensions")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description="Compile StarRail Combat Simulator hot modules via Cython")
    parser.add_argument("--compiler", default="auto", choices=["auto", "zig", "msvc", "gcc", "clang"])
    parser.add_argument("--modules", default=None, help="Comma-separated module names or stems to build/clean/check")
    parser.add_argument("--jobs", type=int, default=min(8, os.cpu_count() or 4))
    parser.add_argument("--clean", action="store_true", help="Remove compiled extensions and intermediate C files")
    parser.add_argument("--status", action="store_true", help="Check whether selected hot modules load as .pyd/.so")
    args = parser.parse_args()

    modules = _select_modules(args.modules)
    ext_suffix = str(sysconfig.get_config_var("EXT_SUFFIX") or (".pyd" if sys.platform == "win32" else ".so"))

    if args.clean:
        _clean(modules, ext_suffix)
        return 0
    if args.status:
        return _print_status(modules)

    compiler = _resolve_compiler(args.compiler)
    include_dir = str(sysconfig.get_path("include"))
    link_libs = _find_python_link_libs()
    BUILD_DIR.mkdir(parents=True, exist_ok=True)

    print(
        f"Cython build: {len(modules)} module(s), compiler={compiler}, "
        f"ext_suffix={ext_suffix}, jobs={max(1, args.jobs)}"
    )
    t_total = time.perf_counter()

    # Step 1: 顺序执行 Cython (.py -> .c)，避免 Cython 内部全局状态并发竞争
    c_jobs: List[Tuple[Path, Path]] = []
    t_cy0 = time.perf_counter()
    for rel_py in modules:
        c_path = _cythonize_one(rel_py)
        c_jobs.append((rel_py, c_path))
    print(f"  [cythonize] {len(c_jobs)} modules -> .c in {time.perf_counter() - t_cy0:.2f}s")

    # Step 2: 并行执行 C -> .pyd/.so 原生编译与链接
    workers = max(1, min(int(args.jobs), len(c_jobs)))
    results: List[Tuple[Path, Path, float]] = []
    with ThreadPoolExecutor(max_workers=workers) as pool:
        futs = {
            pool.submit(
                _compile_c_to_ext,
                rel_py,
                c_file,
                compiler=compiler,
                ext_suffix=ext_suffix,
                include_dir=include_dir,
                link_libs=link_libs,
            ): rel_py
            for rel_py, c_file in c_jobs
        }
        for fut in as_completed(futs):
            rel_py = futs[fut]
            out_ext, dt = fut.result()
            results.append((rel_py, out_ext, dt))
            print(f"  [compile] {rel_py.as_posix():<34s} -> {out_ext.name} ({dt:.2f}s)")

    print(f"Done: built {len(results)} extension(s) in {time.perf_counter() - t_total:.2f}s")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
