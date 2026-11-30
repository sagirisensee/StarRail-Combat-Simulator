# Battle Log Alignment Progress (`battle_20261128_033442.jsonl`)

- **Updated**: 2026-11-30 08:56 (Asia/Tokyo)
- **Target Log**: `battle_logs/battle_20261128_033442.jsonl`
- **Stage / Setup**: `stage=30511012` (异相仲裁 / Anomaly Arbitration), team `['大丽花', '忘归人', '流萤', '灵砂']`, `--extra-maze-buffs 3034013`, 2 waves, 58 player turns, 16 ultimates, `gt_total=33,741,825.11`.
- **Verification Command**:
  ```powershell
  cmd /c "python scripts/diff_log_turn.py battle_logs\battle_20261128_033442.jsonl --extra-maze-buffs 3034013 --av-budget <AV> --summary > .tmp_out.txt 2>&1"
  ```

---

## 1. Current Alignment Status

- **Full battle runs to completion without crashes** (`turn=57/58`, `ult=16/16`, `sp=0`, `enemy_hit_mismatches=[]`).
- **Turns `av=0.00` ~ `av=365.12` (32 turns, Wave 1 + Wave 2 Phase 1 + early Phase 2)**:
  - Virtually all turns match GT to **`0.000000% ~ 0.037%`**, except two isolated ~3.5–3.8% points (`av=162.59` and `av=302.43` Dahlia FUA).
- **Turns `av=372.10` ~ `av=438.68`**:
  - `av=372.10` phantom Lingsha Fuyuan fixed (summon order & naming aligned).
  - `av=377.06` (`2.96%`), `av=378.42` (`0.52%`), `av=395.43` (`0.28%`), `av=422.74` (`0.000001%`), `av=436.85` (`0.000010%`), `av=438.68` (`0.001179%`).
- **Turn `av=442.15` -> `av=450.71` AV shift (`+8.56 AV`)**:
  - Fix just applied in `simulator/golden/replay.py` (`_on_drain_boundary` deferral to `_pre_turn_end_hook`), **pending verification run**.

---

## 2. Completed & Verified Code Fixes (Uncommitted)

| File | Fix Summary | Verified Impact |
| --- | --- | --- |
| `simulator/vm/ops/predicates.py`, `simulator/vm/ops/dynamic_ops.py` | Wave 0 `StageInvasion` lookup fix | `av=77.36` -> `0.000052%` |
| `simulator/vm/reconcile/metadata_post.py`, `simulator/vm/reconcile/metadata_trackers.py` | Added `hit_dmgs_min` fallback for Blast primary target inference when adjacent target crits | `av=114.29` resolves `惊梦剧团的十七分熟` primary target properly |
| `simulator/vm/ops/combat_ops.py` | Break/Super Break enemy death cleanup (`enqueue_or_process_dying` / `finalize_dead_enemy`) + `_vm_limbo_pending` skip & `OnLimboWaitHeal` dispatch | `av=114.29` -> `0.000033%`; `av=302.43` skips 3rd Super Break on 1 HP Limbo Boss |
| `simulator/effects.py` | Emit `HPLostEvent(cause="attack_damage")` on Weakness Break damage so `MCommon_Gluttony_LV4` triggers | Wave 1 `吞神子嗣` HP & Wave 2 transition aligned |
| `simulator/golden/replay.py` | (1) Defer queued Ultimates across cleared waves in `_dispatch_ult_item` & `_on_drain_boundary`; (2) Defer `_on_drain_boundary` Ultimates to `_pre_turn_end_hook` when active player's `distance_remaining <= 1e-6` and `not sim.scheduler.has_pending()` | (1) `av=186.43`–`197.82` -> `0.000000%`–`0.001%`; (2) Fixes Fugue E2 `-24%` AA on Firefly at `av=414.75` (`450.71` -> `442.15`, pending verify) |
| `simulator/vm/reconcile/runner.py` | Layer-4 CHANCE solver: `ch_err_floor = max(threshold, 1e-4)`, selective `tried_bad_avs` clearing, unlock non-converged multi-key patches | `av=219.32`–`294.53` all `<= 0.037%` |
| `simulator/lifecycle.py` | Defer `trigger_or_defer_limbo` during `in_after_attack` and flush post-Stage-6 | Super Break phase transition triggers cleanly |
| `simulator/vm/enemy_kit.py` | Initialize `PhaseInsertCheck` and `ChangePhaseCheck` to `1.0` for multi-phase bosses when defined in `DynamicValues.Floats` without `CustomValues` | `Monster_W5_Painter_00` (`始作画者，无量塔绘世`) transitions to Phase 2 at `av=302.43` |
| `simulator/vm/target_alias.py` | Added `.Shuffle` suffix modifier support | Unblocked Phase 2 boss skills |
| `simulator/vm/stage_director.py` | Dispatch global `OnListenMonsterPhaseChanged` alongside `OnMonsterPhaseChanged` | Resets `Modifier_ChallengePeakBattle_BaseAbility_0021_02` (20 stacks = 40% `AllDamageReduce`) on Phase 2; `av=302.43` Ult + `av=319.19`–`365.12` -> `0.000001%`–`0.001%` |
| `simulator/vm/loader.py` | Added `RPG.GameCore.SaveModelWhenDead` and `RPG.GameCore.HideSkillDisplayInfo` to `_CORE_PRUNABLE_PRESENTATION_TYPES` | Unblocked full 58-turn run |
| `simulator/vm/reconcile/metadata_post.py` | Use separate `summon_seq_by_name` counter for `summon_monster_names - later_wave_monster_names` so summons sharing a name with Wave 0 (`吞神子嗣`) are named `_1, _2` matching `stage_runner.py` | Eliminated `[RTSKIP] missing=吞神子嗣_3` at `av=377.06` |
| `simulator/vm/ops/predicates.py` | Fixed `ByIsTeamLocationIndexType` `Left` (`idx == 0`) / `Right` (`idx == len(pool) - 1`) | Fixed `Monster_W5_Painter_00` `Skill05_Phase02` summon order (`吞神子嗣_1` gets `dist=0`, `吞神子嗣_2` gets `dist=5000`), removing phantom Lingsha Fuyuan at `av=372.10` |

---

## 3. Remaining Issues & Next Steps (Priority Order)

1. **Verify `replay.py` `_on_drain_boundary` fix across full battle (`av=414.75` ~ `av=560.26`)**:
   - Run `diff_log_turn.py --summary` (or `--av-budget 460 --summary` first) to confirm Firefly's turn moves from `450.71` back to `442.15` and check how `av=481.81` ~ `av=560.26` align.
2. **Fix `av=377.06` -> `av=414.75` minion survival & `MEquip_23043_Sub2` CHANCE**:
   - At `av=377.06`, `始作画者，无量塔绘世` had `MEquip_23043_Sub2` (`-8% DEF`) mismatch (`0.9333x`), and `吞神子嗣_1` / `吞神子嗣_2` had `~55k` extra HP at `av=414.75` (in GT both died on Firefly's 3rd Super Break with `3.3k` / `42.5k` overkill, so Lingsha Ult + Fugue Ult only hit Boss instead of 3 targets).
   - Check `av=377.06` and `av=412.16` (`25.9%`) timelines to see why `吞神子嗣_1/2` took ~55k less damage in SIM.
3. **Investigate `av=302.43` Dahlia FUA (`sim/gt = 0.600000x`, `err=3.50%`)**:
   - In GT at `av=302.43`: Dahlia FUA (`L2408-L2442`) had **`bar=1.0000` (no 40% `AllDamageReduce`)**, yet Dahlia Ult (`L2456`, right after Firefly's turn ended at `L2443`) had **`bar=0.6200` (19 stacks = 38% `AllDamageReduce`)**.
   - Check why `Modifier_ChallengePeakBattle_BaseAbility_0021_02`'s `AllDamageReduce` was `0` during Dahlia FUA and `0.38` (19 stacks) during Dahlia Ult.
4. **Investigate `av=162.59` Dahlia Weakness Break (`err=3.803%`)**:
   - GT `L1437` = `88,290.81`, SIM = `95,838.48` (`ratio = 0.921246`, exact match to `def(0.60)/def(0.70)` — missing 10% Iron Cavalry `MRelic_119_Sub` on Weakness Break when Forge 2pc refreshes BE in `OnBeforeHitAll`).
5. **Cleanup & Regression Tests**:
   - Remove temporary `.tmp_*` files in repo root.
   - Run existing unit tests (`pytest` / `unittest`) and full-battle `--summary` verification.
