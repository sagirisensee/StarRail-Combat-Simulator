# 崩坏：星穹铁道 排轴模拟器 (Star Rail Combat Simulator)

基于官方战斗数据的《崩坏：星穹铁道》回合制战斗模拟与自动排轴工具，支持导入实机战斗日志、查看行动轴、手动逐动排轴以及多核自动优化排轴。

## 快速开始

### 1. 构建前端与本地服务

```bash
# 构建前端页面
cd web && npm install && npm run build && cd ..

# 编译纯 Rust 引擎与本地服务
cargo build --release -p hsr_cli
```

### 2. 启动界面

```bash
./target/release/hsr serve --port 8765
```

浏览器打开 `http://127.0.0.1:8765`，拖入 `.jsonl` 实机战斗日志即可查看角色面板、行动轴、手动排轴或一键自动优化排轴。

### 3. 录制实机日志（Windows）

双击根目录 `start_recorder.bat`（或运行 `python record_battle.py`），完成一场战斗后即可生成 `.jsonl` 日志文件用于导入。

### 4. 命令行排轴（可选）

```bash
# 单场自动优化排轴并输出时间线
./target/release/hsr freerun --from-log <path/to/battle.jsonl> --search --beam --beam-width 6 --av 150 --timeline
```

## 目录说明

- `crates/`：战斗引擎、自动排轴与本地服务源码（Rust）
- `web/`：前端可视化界面（React + Vite + TypeScript）
- `data/TurnBasedGameData/`：游戏战斗配置数据（Git Submodule）
- `record_battle.py` / `start_recorder.bat` / `veritas.dll`：Windows 实机战斗录包工具
