# coding: utf-8
"""一键启动星穹排轴工坊 FastAPI 本地引擎服务（默认 http://127.0.0.1:8765）。"""
from __future__ import annotations

import argparse
import os
from pathlib import Path
import sys

import uvicorn

ROOT_DIR = Path(__file__).resolve().parent.parent
if str(ROOT_DIR) not in sys.path:
    sys.path.insert(0, str(ROOT_DIR))


def main() -> None:
    parser = argparse.ArgumentParser(description="启动 Astral Axis FastAPI VM 引擎服务")
    parser.add_argument("--host", default="127.0.0.1", help="监听地址，默认 127.0.0.1")
    parser.add_argument("--port", type=int, default=8765, help="监听端口，默认 8765")
    parser.add_argument("--reload", action="store_true", help="开发期启用热重载")
    args = parser.parse_args()

    existing_py_path = os.environ.get("PYTHONPATH", "")
    if str(ROOT_DIR) not in existing_py_path.split(os.pathsep):
        os.environ["PYTHONPATH"] = (
            f"{ROOT_DIR}{os.pathsep}{existing_py_path}" if existing_py_path else str(ROOT_DIR)
        )

    uvicorn.run(
        "server.app:app",
        host=args.host,
        port=args.port,
        reload=args.reload,
        app_dir=str(ROOT_DIR),
        log_level="info",
    )


if __name__ == "__main__":
    main()
