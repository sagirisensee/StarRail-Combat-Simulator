# Battle Log Alignment Progress (`battle_20261128_032529.jsonl`, `031017` & Full 19/19 Sweep)

- **Updated**: 2026-12-01 17:47 (Asia/Tokyo)
- **Scope**: Full alignment & regression sweep across all **19/19** slow battle-log alignment suites (`test_vm_*_alignment.py`) and all **96/96** fast unit tests on top of uncommitted `30511021` (`032529` & `031017`) / `30511012` (`033442`) changes.
- **Verification Commands**:
  ```bash
  # 1) 全量快速单测（96 passed, 24 deselected in 6.60s）
  /usr/local/bin/python3 -m pytest -p no:cacheprovider -v

  # 2) 30511021 双向对账回归（2 passed in 30.56s：含 032529 与 031017）
  /usr/local/bin/python3 -m pytest -p no:cacheprovider -v -m "" simulator/vm/test_vm_30511021_alignment.py

  # 3) 其余 8 份慢速实机对齐测试（17 passed in 163.32s）
  /usr/local/bin/python3 -m pytest -p no:cacheprovider -v -m "" \
    simulator/vm/test_vm_1052096_alignment.py \
    simulator/vm/test_vm_30126121_alignment.py \
    simulator/vm/test_vm_30126122_alignment.py \
    simulator/vm/test_vm_30126123_alignment.py \
    simulator/vm/test_vm_30325041_43_alignment.py \
    simulator/vm/test_vm_30510021_alignment.py \
    simulator/vm/test_vm_30511012_alignment.py \
    simulator/vm/test_vm_420564_84_alignment.py
  ```

---

## 1. Final Verified Test Matrix

- **Fast Unit Tests**: **96 passed, 24 deselected in 6.60s** (including newly added `test_has_pending_ahead_of_staging_ult` and `test_hold_turn_skill_skips_target_provider_consumption`).
- **Slow Battle-Log Alignment Tests**: **19 / 19 PASSED** (`2 passed in 30.56s` + `17 passed in 163.32s`):

| Suite File | Cases Verified | Status | Notes |
| --- | --- | --- | --- |
| `simulator/vm/test_vm_1052096_alignment.py` | `test_vm_log_20261126_060855_alignment` | **PASSED** | Fixed `MOD_CHANCE`/DoT solver & AoE `Shake` false positives |
| `simulator/vm/test_vm_30126121_alignment.py` | `test_vm_20261122_023506` | **PASSED** | `summon_servant` `max_energy=0.0` eliminated `ult_e` |
| `simulator/vm/test_vm_30126122_alignment.py` | `test_vm_20261114_155925`, `test_vm_20261115_041608` | **PASSED** | Countdown Wait restricted to player-owned countdowns |
| `simulator/vm/test_vm_30126123_alignment.py` | `test_vm_20261122_023749`, `test_vm_20261122_193501` | **PASSED** | `OnAfterAttack` distinguishes damage vs debuff `Ability2*` |
| `simulator/vm/test_vm_30325041_43_alignment.py` | `test_vm_20261122_232910`, `test_vm_20261122_233304`, `test_vm_20261122_233727` | **PASSED** | `EnterBattle_<Elem>` binds matching-element caster + overkill break |
| `simulator/vm/test_vm_30510021_alignment.py` | `131019`, `062503`, `012050`, `171232` | **PASSED** | 100% AA preserves target order; `max_energy=0.0` on memosprites |
| `simulator/vm/test_vm_30511012_alignment.py` | `test_30511012_dahlia_fugue_firefly_lingsha` (`033442`) | **PASSED** | Restored ascending `OnAfterAttack` (`SkillTree03` before Super Break) |
| `simulator/vm/test_vm_30511021_alignment.py` | `test_30511021_dahlia_fugue_firefly_lingsha` (`032529`) | **PASSED** | `turn=54/54`, `ult=20/20`, `sp=0`, `ult_e=0.0` (`turn_limit=2e-5`) |
| `simulator/vm/test_vm_30511021_alignment.py` | `test_30511021_nihilux_sparxie_sw999_pearl` (`031017`) | **PASSED** | `135/135` turns, `8/8` ults, `sp=0`, `ult_e=0.0`, `total_err=0.000003%`, `max_turn_err=0.000027%` |
| `simulator/vm/test_vm_420564_84_alignment.py` | `420564_085116`, `420574_085908`, `420584_090259` | **PASSED** | Overkill white-bar break + memosprite `max_energy=0.0` |

---

## 2. Regression & Alignment Fixes Applied (10 Fixes)

1. **Overkill White-Bar Weakness Break (`simulator/effects.py`)**:
   - In `ReduceToughnessEffect`, allowed `_brk_iter == 0` white-bar break even when same-hit damage reduced `target.current_hp <= 0.0`, while keeping the `current_hp <= 0.0` guard for `_brk_iter > 0` and Red Stance breaks (`420584_090259`).
2. **`OnAfterAttack` Ascending Priority with Non-Damage `Ability2*` Deferred (`simulator/vm/modifier_engine.py`)**:
   - Restored ascending `Priority` (`-100 -> 0 -> +100`) on `OnAfterAttack`, using cached task-tree inspection (`_cb_has_attack_damage`) so only non-damage `Ability2*` debuff callbacks sort after `Priority=100` Super Break while damage-dealing `Ability2*` callbacks stay in Priority bucket `0` (`30511012`, `30511021`, `30126123`).
3. **Full vs Partial Action Advance Ready-Queue Ordering (`simulator/vm/ops/modifier_ops.py`)**:
   - Recorded `batch_prev_av[tid] = old_av` only for partial advances (`-1.0 + 1e-6 < val < 0.0`), preserving target resolution order on 100% full advances (`val <= -1.0`, `30510021`).
4. **Countdown Wait Scoped to Player-Owned Countdowns (`simulator/golden/replay.py`)**:
   - Restricted `环境/插队` countdown wait in `_ult_blocked` to non-enemy countdowns whose `master_name` is in `_sim_player_actors(sim)` (`30126122_041608`).
5. **`MOD_CHANCE` vs DoT `CHANCE` Separation & Solver Ordering (`simulator/vm/ops/modifier_ops.py`, `simulator/vm/reconcile/dot_rng.py`, `simulator/vm/reconcile/runner.py`)**:
   - Emitted `"MOD_CHANCE"` when `AddModifier` has no `SuccessTaskList`/`FailTaskList`, kept `resolve_dot_rng` scoped to DoT `CHANCE`, and ran `_run_resolve_dots()` before `resolve_chances` (re-running if needed), resolving the hang and DoT convergence on `1052096`.
6. **Zero Max Energy on Summoned/Resummoned Memosprites (`simulator/vm/runtime.py`)**:
   - Set `max_energy=0.0` in `Entity(...)` creation and reset `max_energy = 0.0; energy = 0.0` on resummon inside `VMRuntime.summon_servant`, fixing `SPHitRatio` / `ModifySP` energy routing (`30126121_023506`, `420564_085116`, `30510021_131019`).
7. **`EnterBattle_<Elem>` Caster Element Matching (`simulator/vm/stage_director.py`)**:
   - Required an ally matching `entry_elem` before enabling `use_vm_enter_battle_stance`, and bound `StageAbility_MazeCommon_EnterBattle_<Elem>` to the matching-element ally (`eb_caster`) while keeping `StageAbility_MazeCommon_EnterBattle_MarkTeamLeader` on `leader_ent` (`30325041_232910`, `30325043_233727`).
8. **AoE `Shake` (`MazeBuff 700030`) Extraction Tightening (`simulator/vm/reconcile/metadata.py`)**:
   - Required `_flush_zero_ad_streak` to observe `>= 2` distinct `Player CurrentHP` changes within `<= 100ms` with `active_bomb_uid == 0` and `next_ev != "OnTurnBegin"`, eliminating false `Shake` / queue reversals during `av=119.05` phase transitions in `1052096` while keeping `30511021_032529` aligned.
9. **Skip `target_provider` Consumption on `_hold_turn_skills` (`simulator/vm/runtime.py`)**:
   - In `ConfigAbilityKitAdapter.execute`, skipped calling `sim.target_provider` for skills in `self._hold_turn_skills` (`FakeSkillConfig` hold-turn slots such as Sparxie `Skill02`/`Skill21`), preventing non-damaging preparation casts from advancing `player_enemy_cursor` past the real Blast `Skill11` target at `av=48.07` (`031017`).
10. **Same-Wave Staging Check for `环境/插队` Ultimates (`simulator/scheduler.py`, `simulator/golden/replay.py`)**:
   - Added `ActionScheduler.has_pending_ahead_of_staging_ult()` and switched `_on_drain_boundary` to check it instead of `has_pending()`, allowing `真珠` Ultimate (`150303`) to join `_staging_intents` and sort ahead of `银狼LV.999` `RESERVED_EXTRA_TURN` (`SilverWolf999_Rank02`) while still deferring behind committed queues or higher/equal-tier staging intents (`032529` `av=286.41`).
11. **Unit Tests Added (`simulator/test_scheduler_mechanics.py`, `simulator/vm/test_vm_opcode_semantics.py`)**:
   - Added 7 synthetic unit tests covering fixes 1, 2, 3, 6, 7, 9, and 10 (`96 passed, 24 deselected in 6.60s`).

---

## 3. Workspace Status

- Workspace check (`git status -s`): clean of stray temp files; all fixes, tests, and this progress doc remain uncommitted awaiting review/commit confirmation.
