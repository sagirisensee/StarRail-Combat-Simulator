# 崩坏：星穹铁道 排轴模拟器 (Star Rail Combat Simulator)

基于官方战斗数据的《崩坏：星穹铁道》回合制战斗模拟与自动排轴工具，支持战斗模拟、手动逐动排轴以及多核自动优化排轴。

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

浏览器打开 `http://127.0.0.1:8765` 使用模拟、排轴与手动战斗界面。

### 3. 命令行排轴

```bash
# 使用 BattleSetupSpec JSON 配置进行自动优化排轴并输出时间线
./target/release/hsr freerun --config <path/to/team.json> --search --beam --beam-width 6 --av 150 --timeline

# 基准测试
./target/release/hsr bench --config <path/to/team.json> --iters 32 --av 150
```

## 目录说明

- `crates/`：战斗引擎、自动排轴与本地服务源码（Rust）
- `web/`：前端可视化界面（React + Vite + TypeScript）
- `data/TurnBasedGameData/`：游戏战斗配置数据（Git Submodule）
