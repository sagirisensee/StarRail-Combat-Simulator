# coding: utf-8
"""线程安全的引擎资产单例缓存与内存 Roster 构造辅助。"""
from __future__ import annotations

from copy import deepcopy
from dataclasses import dataclass
from pathlib import Path
import threading
from typing import Any, Dict, List, Mapping, Optional, Sequence

from simulator.db.character_db import CharacterDB
from simulator.freerun.roster import RosterEntry, V2LogRoster
from simulator.vm.factory import DEFAULT_CHAR_DB_PATH, has_complete_pre_battle_panel
from simulator.vm.loader import GameDataLoader
from simulator.vm.stage_factory import StageFactory


@dataclass
class EngineAssets:
    loader: GameDataLoader
    stage_factory: StageFactory
    char_db: CharacterDB
    battle_logs_dir: Path
    root_dir: Path


_ASSETS_LOCK = threading.RLock()
_ENGINE_ASSETS: Optional[EngineAssets] = None
_RUN_LOCK = threading.RLock()


def get_engine_assets() -> EngineAssets:
    """惰性加载并缓存共享 `GameDataLoader`、`StageFactory` 与 `CharacterDB`。"""
    global _ENGINE_ASSETS
    with _ASSETS_LOCK:
        if _ENGINE_ASSETS is not None:
            return _ENGINE_ASSETS
        root_dir = Path(__file__).resolve().parent.parent
        loader = GameDataLoader()
        loader.ensure_ability_index()
        stage_factory = StageFactory(game_loader=loader)
        char_db = CharacterDB()
        if Path(DEFAULT_CHAR_DB_PATH).exists():
            char_db.load(DEFAULT_CHAR_DB_PATH)
        _ENGINE_ASSETS = EngineAssets(
            loader=loader,
            stage_factory=stage_factory,
            char_db=char_db,
            battle_logs_dir=root_dir / "battle_logs",
            root_dir=root_dir,
        )
        return _ENGINE_ASSETS


def get_simulation_lock() -> threading.RLock:
    """返回序列化访问共享 `GameDataLoader`/`StageFactory` 的全局锁（避免并发请求间态污染）。"""
    return _RUN_LOCK


def build_roster_from_pre_battle(
    pre_battle_team: Sequence[Mapping[str, Any]],
    *,
    source: str = "upload",
) -> V2LogRoster:
    """直接从前端传入或日志提取的 `team_pre_battle` 数组构建内存版 `V2LogRoster`。"""
    entries: List[RosterEntry] = []
    for raw in pre_battle_team or ():
        if not isinstance(raw, Mapping):
            continue
        pb = deepcopy(dict(raw))
        if not has_complete_pre_battle_panel(pb):
            continue
        uid = int(pb.get("uid") or pb.get("avatar_id") or 0)
        if uid <= 0:
            continue
        name = str(pb.get("name") or f"UID_{uid}").strip()
        lc_raw = pb.get("light_cone_id")
        lc_id = int(lc_raw) if lc_raw is not None and int(lc_raw) > 0 else None
        lc_rank = int(pb.get("light_cone_rank") or 1)
        enh = bool(int(pb.get("enhanced_id") or 0) > 0)
        eid = int(pb.get("rank") or 0)
        entries.append(
            RosterEntry(
                uid=uid,
                name=name,
                pre_battle_panel=pb,
                enhanced=enh,
                light_cone_id=lc_id,
                light_cone_rank=lc_rank,
                eidolon=eid,
                source=source,
            )
        )
    return V2LogRoster(entries)
