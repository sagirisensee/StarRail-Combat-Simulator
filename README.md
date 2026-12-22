# StarRail-Combat-Simulator

A pure-Rust, data-driven Honkai: Star Rail **offline combat simulator**, **archetype-aware auto-axis solver**, and **local Web sandbox**.

> Reads static game configuration data directly from `data/TurnBasedGameData` (git submodule, not bundled). Contains **no** client hooks, **no** DLLs, **no** live memory/packet recorders, and **no** captured battle logs.

## Architecture

```text
Cargo.toml                  # Rust workspace (4 crates)
├── crates/hsr_data         # Game data loader, AbilityIndex binary cache, Excel/ConfigAbility parser
├── crates/hsr_kernel       # Pure data-driven combat micro-kernel & ConfigAbility VM
├── crates/hsr_wasm         # WebAssembly bindings for browser-side simulation
├── crates/hsr_cli          # CLI & offline HTTP server (freerun, goal, bench, query, audit-coverage, serve, pack-web-data)
│   └── src/solver/         # Mechanics-driven ArchetypeProfile system (Break / Elation / Remembrance / DoT)
├── examples/               # Anonymized pure-JSON BattleSetupSpec team presets
└── web/                    # React + Vite sandbox / timeline / manual rotation workbench
```

## Current Status

- **Core-Combat VM Coverage** (`./target/release/hsr audit-coverage`, 15,572 symbols excluding Activity / SU / GridFight / Story / Trial):
  - **Tasks**: **`99.56%`** (`100,492 / 100,935`)
  - **Predicates**: **`99.96%`** (17 single-instance tail predicates remaining, **0** obfuscated)
  - **TargetTypes**: **`100.00%`** (**0** missing)
  - **By domain**: `LightCone` **`100.0%` / `100.0%` / `100.0%`**, `Monster` `99.7%` / **`100.0%`** / **`100.0%`**, `Avatar & Servant` `99.5%` / `99.9%` / **`100.0%`**, `BattleEvent & Level` `99.5%` / `99.95%` / **`100.0%`**, `GlobalMod & Template` `99.4%` / `99.94%` / **`100.0%`**
- **Kernel Performance (Waves 1–15)**: `OwnerId(u16)` dense slot interning in `ModifierEngine`, O(1) `ModifierDefId` lookup, `view_stat_epoch` filtering, compiled single-modifier events, and zero-alloc `TargetAlias` fast paths.
- **Modular VM Layout**: `vm/world.rs`, `vm/executor.rs`, `vm/executor_tests.rs`, `vm/coverage.rs`, and `vm/ops/{combat,dynamic,modifier,stage,turn}.rs`.

## Quick Start

### 1. Build
```bash
cargo build --release -p hsr_cli
cargo test --workspace
```

### 2. Free-Run Simulation & Auto-Axis Solver
Run with any JSON `BattleSetupSpec` config (see `examples/`):

```bash
# Single baseline simulation
./target/release/hsr freerun --config examples/break_moc12.json --av 400 --timeline

# Archetype-aware auto-solver (Grid + Joint Ally/Enemy Target Sweep + Beam + 2-Move/Ult-Delay Refine)
./target/release/hsr freerun --config examples/break_moc12.json --auto --av 400
./target/release/hsr freerun --config examples/elation_aa.json --auto --av 200
./target/release/hsr freerun --config examples/remembrance_moc12.json --auto --av 220
./target/release/hsr freerun --config examples/dot_boss.json --auto --av 360

# Optional opening / stage-buff optimization (with multi-candidate shortlist verification)
./target/release/hsr freerun --config examples/break_moc12.json --auto --optimize-opening --optimize-buffs --av 400

# Goal-driven planning (target cycle / AV)
./target/release/hsr goal --config examples/break_moc12.json --target-cycle 0

# Throughput benchmark across examples/*.json
./target/release/hsr bench --iters 16 --av 200
```

### 3. Official Data Lookup & Coverage Audit (`hsr query` / `hsr audit-coverage`)
```bash
./target/release/hsr query <SymbolOrSubstr> [--list] [--limit 20]
./target/release/hsr query --hash <int> [<int> ...]
./target/release/hsr query --buff <id>
./target/release/hsr query --equip <id>
./target/release/hsr query --monster <id>
./target/release/hsr query --battle-event <id>
./target/release/hsr audit-coverage [--all] [--top 20]
```

### 4. Local Web Sandbox (`hsr serve`)
```bash
cd web && npm install && npm run build && cd ..
./target/release/hsr serve --port 8000
```

## License

MIT — see `Cargo.toml`. This project is an independent offline simulation tool and is not affiliated with HoYoverse / miHoYo.
