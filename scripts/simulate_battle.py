# coding: utf-8
"""无日志自由战斗仿真与配装对比 CLI 工具。

用法示例:
  # 1) 查看当前从 battle_logs/ 自动收录的 V2 角色战前面板库
  python scripts/simulate_battle.py --list-roster

  # 2) 使用 V2 面板（期望暴击模式）自由跑图并输出伤害拆解
  python scripts/simulate_battle.py --stage 30126122 --team 长夜月,风堇,缇宝,知更鸟•晴歌 --av-budget 150 --timeline

  # 3) 运行 Monte-Carlo 采样分布（例如 10 次随机暴击/受击）
  python scripts/simulate_battle.py --stage 30126122 --team 长夜月,风堇,缇宝,知更鸟•晴歌 --crit-mode sample --runs 10 --av-budget 200

  # 4) 指定角色副词条边际收益分析
  python scripts/simulate_battle.py --stage 30126122 --team 长夜月,风堇,缇宝,知更鸟•晴歌 --av-budget 150 --marginal 长夜月

  # 5) 通过 JSON 配置文件运行（支持 variants CRN A/B 对比）
  python scripts/simulate_battle.py --config scenario.json
"""
from __future__ import annotations

import argparse
import json
import pathlib
import sys
from typing import Any, Dict, List

ROOT = pathlib.Path(__file__).resolve().parent.parent
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from simulator.freerun import (  # noqa: E402
    CritMode,
    FreeRunConfig,
    MemberSpec,
    V2LogRoster,
    compare_variants,
    marginal_substat_analysis,
    run_battle,
    run_interactive_battle,
    run_monte_carlo,
)


def _print_roster(logs_dir: str) -> int:
    roster = V2LogRoster.from_directory(logs_dir)
    entries = roster.list_entries()
    if not entries:
        print(f"目录 {logs_dir!r} 下未找到任何包含完整 V2 战前面板的角色条目。")
        return 0
    print(f"=== V2 日志战前面板角色库 ({len(entries)} 名, 目录={logs_dir}) ===")
    for e in entries:
        ps = e.pre_battle_panel.get("panel_stats") or e.pre_battle_panel
        hp = float(ps.get("MaxHP", e.pre_battle_panel.get("max_hp", 0.0)) or 0.0)
        atk = float(ps.get("Attack", e.pre_battle_panel.get("attack", 0.0)) or 0.0)
        defn = float(ps.get("Defence", e.pre_battle_panel.get("defence", 0.0)) or 0.0)
        spd = float(ps.get("Speed", e.pre_battle_panel.get("speed", 0.0)) or 0.0)
        cr = float(ps.get("CriticalChance", e.pre_battle_panel.get("crit_rate", 0.0)) or 0.0) * 100.0
        cd = float(ps.get("CriticalDamage", e.pre_battle_panel.get("crit_dmg", 0.0)) or 0.0) * 100.0
        lc_str = f"LC={e.light_cone_id}(S{e.light_cone_rank})" if e.light_cone_id else "LC=-"
        enh_str = " [增强]" if e.enhanced else ""
        print(
            f"  - [{e.uid}] {e.name}{enh_str} E{e.eidolon} {lc_str:<16s} | "
            f"HP={hp:,.0f} ATK={atk:,.0f} DEF={defn:,.0f} SPD={spd:.1f} CR={cr:.1f}% CD={cd:.1f}% | src={e.source}"
        )
    return 0


def _build_config_from_args(args: argparse.Namespace) -> FreeRunConfig:
    raw_members = [m.strip() for m in str(args.team or "").split(",") if m.strip()]
    if not raw_members:
        raise ValueError("必须指定 --team 或 --config")
    raw_policies = [p.strip() for p in str(args.policy or "").split(",") if p.strip()] if args.policy else []
    members: List[MemberSpec] = []
    for i, m_name in enumerate(raw_members):
        pol = raw_policies[i] if i < len(raw_policies) else None
        members.append(MemberSpec(member=m_name, policy=pol))
    buffs = tuple(int(x.strip()) for x in str(args.buffs or "").split(",") if x.strip())
    return FreeRunConfig(
        stage_id=int(args.stage),
        members=tuple(members),
        extra_maze_buff_ids=buffs,
        crit_mode=CritMode(args.crit_mode),
        seed=int(args.seed),
        av_budget=float(args.av_budget),
        max_steps=int(args.max_steps),
        max_cycles=args.max_cycles,
        use_v2_roster=not bool(args.no_v2_roster),
        logs_dir=str(args.logs_dir),
    )


def main(argv: List[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="StarRail Milestone 3 自由战斗仿真与配装对比工具")
    parser.add_argument("--list-roster", action="store_true", help="列出从 V2 日志提取的可用角色面板库")
    parser.add_argument("--logs-dir", default="battle_logs", help="V2 日志目录 (默认 battle_logs)")
    parser.add_argument("--config", help="JSON 场景配置文件路径（支持 baseline + variants）")
    parser.add_argument("--stage", type=int, help="关卡 StageID (如 30126122)")
    parser.add_argument("--team", help="逗号分隔的队伍角色列表 (名称或 UID)")
    parser.add_argument("--buffs", default="", help="逗号分隔的额外 MazeBuff ID 列表")
    parser.add_argument("--policy", default="", help="逗号分隔的角色动作循环 (如 E,E,EA,EAA)")
    parser.add_argument(
        "--crit-mode",
        default="expected",
        choices=("expected", "sample", "always", "never"),
        help="双暴模式 (默认 expected)",
    )
    parser.add_argument("--av-budget", type=float, default=450.0, help="AV 预算上限 (默认 450)")
    parser.add_argument("--max-steps", type=int, default=200, help="最大步数上限 (默认 200)")
    parser.add_argument("--max-cycles", type=int, default=None, help="最大轮次上限 (默认不限)")
    parser.add_argument("--runs", type=int, default=1, help="Monte-Carlo 运行次数 (>1 走分布统计)")
    parser.add_argument("--seed", type=int, default=42, help="起始随机种子 (默认 42)")
    parser.add_argument("--timeline", action="store_true", help="打印前 30 动行动轴")
    parser.add_argument("-i", "--interactive", action="store_true", help="进入逐步交互式手操模式")
    parser.add_argument("--marginal", default=None, help="对指定角色执行 1 词条边际收益对照")
    parser.add_argument("--no-v2-roster", action="store_true", help="禁用 V2 日志面板，纯用 CharacterDB")
    args = parser.parse_args(argv)

    if args.list_roster:
        return _print_roster(args.logs_dir)

    if args.config:
        payload: Dict[str, Any] = json.loads(pathlib.Path(args.config).read_text(encoding="utf-8"))
        base_dict = payload.get("baseline", payload)
        cfg = FreeRunConfig.from_dict(base_dict)
        raw_variants = payload.get("variants") or {}
        if raw_variants:
            variants = {}
            for vname, vpatch in raw_variants.items():
                merged = dict(base_dict)
                merged.update(vpatch)
                variants[str(vname)] = FreeRunConfig.from_dict(merged)
            report = compare_variants(
                cfg,
                variants,
                n_runs=max(1, int(args.runs)),
                base_seed=cfg.seed,
            )
            print(report.summary_text())
            return 0
    else:
        if args.stage is None or not args.team:
            parser.error("未提供 --config 时必须同时指定 --stage 和 --team（或使用 --list-roster）")
        cfg = _build_config_from_args(args)

    if args.marginal:
        report = marginal_substat_analysis(
            cfg,
            args.marginal,
            n_runs=max(1, int(args.runs)),
            base_seed=cfg.seed,
        )
        print(report.summary_text())
        return 0

    if int(args.runs) > 1:
        mc = run_monte_carlo(
            cfg,
            n_runs=int(args.runs),
            base_seed=cfg.seed,
            crit_mode=cfg.crit_mode,
        )
        print(mc.summary_text())
        return 0

    if args.interactive:
        res, _decisions = run_interactive_battle(cfg)
        print(res.summary_text(include_timeline=bool(args.timeline)))
        return 0

    res = run_battle(cfg)
    print(res.summary_text(include_timeline=bool(args.timeline)))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
