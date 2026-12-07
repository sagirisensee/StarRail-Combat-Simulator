# coding: utf-8
"""Free-Run 隔离随机数控制器（独立种子、期望暴击与官方 Aggro 受击权重）。

设计约束：
- 零导入 `simulator.golden`、`simulator.plugins` 与 `simulator.vm.reconcile`；
- 独立 `random.Random(seed)` 实例挂载到 `sim.rng`，绝不污染或依赖全局 `random` 状态；
- `target_provider` 严格只接管敌方攻击者的随机选靶（按公式 `(base_aggro + delta) * (1 + ratio)` 加权），
  我方 `EnemySelect` 直接返回 ``None`` 交由 `PolicyController` 指定的目标或首领优先策略决定。
"""
from __future__ import annotations

from dataclasses import dataclass
from enum import Enum
import random
from typing import Any, Dict, List, Mapping, Optional, Sequence, Tuple, Union

from simulator.status import StatType


class CritMode(str, Enum):
    """自由仿真双暴计算口径。"""

    EXPECTED = "expected"  # 期望暴击: 1 + clamp(CR, 0, 1) * CD（零噪声 A/B 对比推荐）
    SAMPLE = "sample"      # 按独立 sim.rng 采样暴击（Monte-Carlo 使用）
    ALWAYS = "always"      # 强制暴击（上限基准）
    NEVER = "never"        # 强制不暴击（下限基准）


@dataclass(frozen=True)
class EnemyTargetEvent:
    """敌方单次随机选靶事件记录（用于受击目标敏感度分析与复现）。"""

    hit_index: int
    av: float
    cycle: int
    wave: int
    attacker_name: str
    chosen_name: str
    candidates: Tuple[str, ...]
    weights: Tuple[float, ...]
    overridden: bool = False


class FreeRunRNG:
    """为单个 `TurnSimulator` 实例注入独立可复现 RNG 与期望暴击配置。"""

    def __init__(
        self,
        *,
        seed: int = 42,
        crit_mode: Union[CritMode, str] = CritMode.EXPECTED,
        deterministic_targets: bool = False,
        enemy_retarget_overrides: Optional[Mapping[int, str]] = None,
        record_enemy_targets: bool = False,
    ) -> None:
        self.seed = int(seed)
        self.crit_mode = crit_mode if isinstance(crit_mode, CritMode) else CritMode(str(crit_mode).lower())
        self.deterministic_targets = bool(deterministic_targets)
        self.enemy_retarget_overrides: Dict[int, str] = {
            int(k): str(v) for k, v in (enemy_retarget_overrides or {}).items()
        }
        self.record_enemy_targets = bool(record_enemy_targets)
        self.enemy_target_events: List[EnemyTargetEvent] = []
        self._enemy_hit_counter: int = 0
        self.rng = random.Random(self.seed)

    def _pick_entity(self, candidates: Sequence[Any]) -> Any:
        cands = list(candidates)
        if not cands:
            return None
        if self.deterministic_targets or len(cands) == 1:
            return cands[0]
        return self.rng.choice(cands)

    def attach(self, sim: Any) -> None:
        """将隔离 RNG 与随机决策提供器挂载至 `TurnSimulator` 实例。"""
        sim.rng = self.rng
        sim.crit_mode = self.crit_mode.value

        def _target_provider(attacker: Any, candidates: Sequence[Any], _slot: int = 0) -> Optional[Any]:
            # 仅介入敌方攻击挑我方目标；我方 EnemySelect 由策略控制器的 target_ids 决定
            if not getattr(attacker, "is_enemy", False):
                return None
            cand_list = list(candidates or ())
            if not cand_list:
                return None
            hit_idx = self._enemy_hit_counter
            self._enemy_hit_counter += 1
            weights: List[float] = []
            for ally in cand_list:
                base_ag = float(getattr(ally, "base_aggro", 100.0) or 100.0)
                eff_ag = float(sim.status_mgr.calculate_stat(ally.name, base_ag, StatType.AGGRO))
                weights.append(max(0.0, eff_ag))

            if len(cand_list) == 1:
                chosen = cand_list[0]
            elif self.deterministic_targets:
                best_idx = max(range(len(cand_list)), key=lambda i: (weights[i], -i))
                chosen = cand_list[best_idx]
            elif sum(weights) > 0.0:
                chosen = self.rng.choices(cand_list, weights=weights, k=1)[0]
            else:
                chosen = self.rng.choice(cand_list)

            overridden = False
            override_name = self.enemy_retarget_overrides.get(hit_idx)
            if override_name is not None:
                for ally in cand_list:
                    if str(getattr(ally, "name", "")) == override_name:
                        chosen = ally
                        overridden = True
                        break

            if self.record_enemy_targets:
                self.enemy_target_events.append(
                    EnemyTargetEvent(
                        hit_index=hit_idx,
                        av=float(getattr(sim, "current_av", 0.0) or 0.0),
                        cycle=int(getattr(sim, "current_cycle", 0) or 0),
                        wave=int(getattr(sim, "current_wave", 1) or 1),
                        attacker_name=str(getattr(attacker, "name", "")),
                        chosen_name=str(getattr(chosen, "name", "")),
                        candidates=tuple(str(getattr(a, "name", "")) for a in cand_list),
                        weights=tuple(weights),
                        overridden=overridden,
                    )
                )
            return chosen

        def _enemy_or_ally_retarget(_caster: Any, candidates: Sequence[Any]) -> Optional[Any]:
            return self._pick_entity(candidates)

        def _retarget_shuffle(_caster_id: str, ids: Sequence[str]) -> List[str]:
            out = list(ids)
            if not self.deterministic_targets and len(out) >= 2:
                self.rng.shuffle(out)
            return out

        def _random_config(
            _caster_id: str,
            _ability_name: str,
            tlist: Sequence[Any],
            weights: Sequence[float],
        ) -> Optional[int]:
            n = len(tlist)
            if n <= 0:
                return None
            if n == 1:
                return 0
            pos_weights = [max(0.0, float(w)) for w in weights[:n]] if weights else []
            if self.deterministic_targets:
                if pos_weights and any(w > 0.0 for w in pos_weights):
                    return max(range(n), key=lambda i: (pos_weights[i], -i))
                return 0
            if len(pos_weights) == n and sum(pos_weights) > 0.0:
                return self.rng.choices(range(n), weights=pos_weights, k=1)[0]
            return self.rng.randrange(n)

        def _random_chance(_caster_id: str, _ability_name: str, chance: float) -> bool:
            p = float(chance)
            if p <= 1e-9:
                return False
            if p >= 1.0 - 1e-9:
                return True
            if self.deterministic_targets:
                return p >= 0.5
            return self.rng.random() < p

        def _summon_id(_av: float, default_mid: int, candidate_ids: Sequence[int]) -> Optional[int]:
            cands = [int(m) for m in (candidate_ids or ()) if int(m) > 0]
            if not cands:
                return default_mid
            if self.deterministic_targets:
                return default_mid if default_mid in cands else cands[0]
            return self.rng.choice(cands)

        sim.target_provider = _target_provider
        sim.enemy_retarget_provider = _enemy_or_ally_retarget
        sim.ally_retarget_provider = _enemy_or_ally_retarget
        sim.retarget_shuffle_provider = _retarget_shuffle
        sim.random_config_provider = _random_config
        sim.random_chance_provider = _random_chance
        sim.summon_id_provider = _summon_id
